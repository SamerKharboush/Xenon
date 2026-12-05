use async_channel::{bounded, Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};
use tokio::sync::RwLock;

use crate::agent::Agent;
use crate::config::XenonConfig;
use crate::events::{AgentAction, AudioEvent, PetState};
use crate::provider::{FallbackProvider, OpenAICompatProvider, Provider};
use crate::tools;
use crate::tts::Tts;

/// Build the agent used by both the pet runtime and the headless task runner.
/// Each role gets its assigned profile first, then the remaining profiles as
/// fallbacks (fallback order is preserved, ADR-0003).
#[allow(dead_code)]
pub fn build_agent(
    cfg: &XenonConfig,
    app: Option<AppHandle>,
    abort: Arc<AtomicBool>,
) -> Agent {
    build_agent_inner(cfg, app, abort, Vec::new())
}

/// Like [`build_agent`], but also connects enabled MCP servers and bridges
/// their tools. Used by the pet runtime and the headless runner; tests use the
/// sync `build_agent` (no MCP) or construct `Agent` directly.
pub async fn build_agent_async(
    cfg: &XenonConfig,
    app: Option<AppHandle>,
    abort: Arc<AtomicBool>,
) -> Agent {
    let mut extra: Vec<Box<dyn crate::tools::Tool>> = Vec::new();
    if cfg.mcp_servers.iter().any(|s| s.enabled) {
        let manager = crate::mcp::build_manager(cfg.mcp_servers.clone(), cfg.max_mcp_tools);
        let descs = manager.discover().await;
        if !descs.is_empty() {
            extra = crate::mcp::build_tools(manager, descs);
        }
    }
    build_agent_inner(cfg, app, abort, extra)
}

fn build_agent_inner(
    cfg: &XenonConfig,
    app: Option<AppHandle>,
    abort: Arc<AtomicBool>,
    extra_tools: Vec<Box<dyn crate::tools::Tool>>,
) -> Agent {
    let chain = |role: crate::config::Role| -> Arc<dyn Provider> {
        let profiles = cfg.role_profiles(role);
        let providers: Vec<Arc<dyn Provider>> = profiles
            .iter()
            .map(|p| {
                Arc::new(
                    OpenAICompatProvider::new(p.base_url.clone(), p.api_key.clone())
                        .with_temperature_override(p.temperature),
                ) as Arc<dyn Provider>
            })
            .collect();
        Arc::new(FallbackProvider::new(
            providers,
            profiles.iter().map(|p| p.name.clone()).collect(),
            app.clone(),
        ))
    };

    let agent_provider = chain(crate::config::Role::Agent);
    let chat_provider = chain(crate::config::Role::Chat);
    // Escalation "thinker" chain (reflex tier T2). Resolved here so the
    // thinker role's fallback to `agent` is applied; the reflex tier consumes
    // it once implemented.
    let _thinker_provider = chain(crate::config::Role::Thinker);
    // Grounding (click / type / drag targets) uses the vision role.
    let vision = cfg.role_profile(crate::config::Role::Vision);
    let vision_provider: Arc<dyn Provider> = Arc::new(
        OpenAICompatProvider::new(vision.base_url.clone(), vision.api_key.clone())
            .with_temperature_override(vision.temperature),
    );

    let notes: tools::Notes = Arc::new(Mutex::new(Vec::new()));
    let web = if cfg.web_tools_enabled {
        Some(crate::webtools::WebConfig {
            enabled: true,
            searxng_url: cfg.searxng_url.clone(),
            brave_key: crate::hub::secret_get("search:brave"),
            tavily_key: crate::hub::secret_get("search:tavily"),
            serper_key: crate::hub::secret_get("search:serper"),
        })
    } else {
        None
    };
    let ctx = tools::ToolContext {
        app,
        provider: Some(vision_provider),
        vision_model: vision.effective_vision_model().to_string(),
        vision_temperature: vision.resolve_temperature(0.0),
        vision: cfg.role_profile(crate::config::Role::Agent).supports_vision,
        notes: notes.clone(),
        allow_scripts: cfg.allow_scripts,
        browser_eval: cfg.browser_eval_enabled,
        web,
    };
    let mut all_tools = tools::create_default_tools(ctx);
    all_tools.extend(extra_tools);
    Agent::with_roles(
        agent_provider,
        chat_provider,
        all_tools,
        cfg.clone(),
        abort,
        notes,
    )
}

/// How a turn was handled: by the LLM agent, a Tier 0 quick action, or abort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflexOutcome {
    Agent,
    Quick,
    Aborted,
}

/// One utterance: try the Tier 0 intent rules first (spec §4.1), fall back to
/// the LLM agent on a miss or tool error. Shared by the pet runtime and the
/// headless runner so both are testable the same way.
pub async fn run_turn(
    agent: &Agent,
    text: &str,
    emit: &Sender<AgentAction>,
    reflex_rules: bool,
    abort: &Arc<AtomicBool>,
) -> anyhow::Result<ReflexOutcome> {
    if reflex_rules {
        if let Some(hit) = crate::intent::match_intent(text) {
            if hit.tool == crate::intent::ABORT_TOOL {
                abort.store(true, Ordering::SeqCst);
                let _ = emit.send(AgentAction::Speak(hit.ack)).await;
                let _ = emit.send(AgentAction::TurnFinished).await;
                return Ok(ReflexOutcome::Aborted);
            }
            let call = crate::events::ToolCall {
                name: hit.tool.clone(),
                args: hit.args.clone(),
                call_id: uuid::Uuid::new_v4().to_string(),
            };
            let _ = emit
                .send(AgentAction::SetPetState(PetState::Thinking))
                .await;
            match agent.run_quick(&call, emit).await {
                Ok(result) => {
                    let ack = quick_ack(&hit, &result);
                    let _ = emit.send(AgentAction::Speak(ack)).await;
                    let _ = emit.send(AgentAction::TurnFinished).await;
                    return Ok(ReflexOutcome::Quick);
                }
                Err(err) => {
                    log::info!(
                        "quick action {} failed ({err}); falling back to the agent",
                        call.name
                    );
                    let text = format!(
                        "Quick action {} failed: {err}\n\nUser utterance: {text}",
                        call.name
                    );
                    agent.run_utterance(&text, emit.clone()).await?;
                    return Ok(ReflexOutcome::Agent);
                }
            }
        }
    }
    agent.run_utterance(text, emit.clone()).await?;
    Ok(ReflexOutcome::Agent)
}

/// Templated ack, specialised for `frontmost_app` (the answer is in the
/// tool result).
fn quick_ack(hit: &crate::intent::IntentHit, result: &crate::events::ToolResult) -> String {
    if hit.tool == "frontmost_app" {
        if let Some(name) = result.result.get("frontmost_app").and_then(|v| v.as_str()) {
            return format!("You're in {name}.");
        }
    }
    hit.ack.clone()
}

pub struct Runtime {
    audio_tx: Sender<AudioEvent>,
    audio_rx: Receiver<AudioEvent>,
    action_tx: Sender<AgentAction>,
    action_rx: Receiver<AgentAction>,
    state: Arc<RwLock<PetState>>,
    config: Arc<RwLock<XenonConfig>>,
    /// `None` in tests (no Tauri app), `Some` in production.
    app: Option<AppHandle>,
    tts: Arc<Tts>,
    /// Set by Cmd+Shift+Escape to abort a running agent turn.
    abort: Arc<AtomicBool>,
    /// Shared with the audio worker: true while the pet is Speaking, used as
    /// an echo guard so it cannot wake itself on its own TTS.
    speaking: Arc<AtomicBool>,
}

impl Runtime {
    pub fn new(config: Arc<RwLock<XenonConfig>>) -> Self {
        let (audio_tx, audio_rx) = bounded(32);
        let (action_tx, action_rx) = bounded(32);
        let tts = Arc::new(Tts::new(config.clone()));

        Self {
            audio_tx,
            audio_rx,
            action_tx,
            action_rx,
            state: Arc::new(RwLock::new(PetState::Idle)),
            config,
            app: None,
            tts,
            abort: Arc::new(AtomicBool::new(false)),
            speaking: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Shared Speaking flag for the audio worker's wake echo guard.
    pub fn speaking_flag(&self) -> Arc<AtomicBool> {
        self.speaking.clone()
    }

    /// Attach the Tauri AppHandle so the presentation loop can emit
    /// `pet-state` / `pet-speech` events to the frontend.
    pub fn attach_app(&mut self, app: AppHandle) {
        self.tts.attach_app(app.clone());
        self.app = Some(app);
    }

    /// Abort the currently running agent turn (Cmd+Shift+Escape).
    /// Also stops TTS playback so the user gets immediate silence.
    pub fn abort(&self) {
        self.abort.store(true, Ordering::SeqCst);
        self.tts.stop();
        log::info!("runtime: abort requested");
    }

    /// Spawn the presentation and audio loops. Call once after
    /// `attach_app`.
    pub fn start(&self) {
        let action_rx = self.action_rx.clone();
        let state = self.state.clone();
        let app = self.app.clone();
        let tts = self.tts.clone();
        let speaking = self.speaking.clone();
        tauri::async_runtime::spawn(async move {
            Self::presentation_loop(action_rx, state, app, tts, speaking).await;
        });

        let audio_rx = self.audio_rx.clone();
        let action_tx = self.action_tx.clone();
        let config = self.config.clone();
        let state = self.state.clone();
        let abort = self.abort.clone();
        let app = self.app.clone();
        tauri::async_runtime::spawn(async move {
            Self::audio_loop(audio_rx, action_tx, config, state, abort, app).await;
        });
    }

    /// Consume `AgentAction`s, update shared pet state, emit `pet-state` /
    /// `pet-speech` to the frontend, and drive the TTS seam.
    async fn presentation_loop(
        action_rx: Receiver<AgentAction>,
        state: Arc<RwLock<PetState>>,
        app: Option<AppHandle>,
        tts: Arc<Tts>,
        speaking: Arc<AtomicBool>,
    ) {
        while let Ok(action) = action_rx.recv().await {
            let next = match &action {
                AgentAction::Speak(_) => Some(PetState::Speaking),
                AgentAction::SetPetState(s) => Some(s.clone()),
                AgentAction::ExecuteTool(_) => Some(PetState::Agentic),
                AgentAction::ToolResult(_) => Some(PetState::Thinking),
                // Idle only once the speech queue has drained; the drain
                // watcher below emits Idle later when audio is still playing.
                AgentAction::TurnFinished => turn_finished_next_state(tts.is_busy()),
            };

            match next {
                Some(new_state) => {
                    // Keep the echo guard in sync with the pet state.
                    match new_state {
                        PetState::Speaking => speaking.store(true, Ordering::Relaxed),
                        _ => speaking.store(false, Ordering::Relaxed),
                    }
                    let mut guard = state.write().await;
                    if *guard != new_state {
                        // Barge-in: leaving Speaking toward Listening means the
                        // user wants to cut the pet off — stop TTS playback now.
                        if *guard == PetState::Speaking && new_state == PetState::Listening {
                            drop(guard);
                            tts.stop();
                            let mut g = state.write().await;
                            *g = new_state.clone();
                            drop(g);
                        } else {
                            *guard = new_state.clone();
                            drop(guard);
                        }
                        if let Some(app) = &app {
                            let _ = app.emit("pet-state", &new_state);
                        }
                    }
                }
                None => Self::watch_tts_drain(
                    tts.clone(),
                    state.clone(),
                    app.clone(),
                    speaking.clone(),
                ),
            }

            if let AgentAction::Speak(text) = &action {
                // TTS seam: enqueue the sentence; the dedicated worker
                // synthesizes it while the previous sentence keeps playing.
                let _ = tts.speak(text);
                if let Some(app) = &app {
                    let _ = app.emit("pet-speech", text.as_str());
                }
            }
        }
    }

    /// TurnFinished arrived while audio is still playing: poll (async, never
    /// blocking a tokio worker) until the TTS queue drains, then emit Idle.
    fn watch_tts_drain(
        tts: Arc<Tts>,
        state: Arc<RwLock<PetState>>,
        app: Option<AppHandle>,
        speaking: Arc<AtomicBool>,
    ) {
        tauri::async_runtime::spawn(async move {
            for _ in 0..1200 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                if !tts.is_busy() {
                    break;
                }
            }
            let mut guard = state.write().await;
            if *guard == PetState::Speaking {
                *guard = PetState::Idle;
                drop(guard);
                speaking.store(false, Ordering::Relaxed);
                if let Some(app) = &app {
                    let _ = app.emit("pet-state", &PetState::Idle);
                }
            }
        });
    }

    /// Stop any current playback (Tauri command + barge-in share this).
    pub fn stop_speaking(&self) {
        self.tts.stop();
    }

    /// Consume `AudioEvent`s, run the agent for each utterance / greeting,
    /// and forward resulting `AgentAction`s to the presentation loop.
    async fn audio_loop(
        audio_rx: Receiver<AudioEvent>,
        action_tx: Sender<AgentAction>,
        config: Arc<RwLock<XenonConfig>>,
        state: Arc<RwLock<PetState>>,
        abort: Arc<AtomicBool>,
        app: Option<AppHandle>,
    ) {
        while let Ok(event) = audio_rx.recv().await {
            match event {
                AudioEvent::Speech(utterance) => {
                    // Half-duplex echo guard: in "always" listen mode the mic
                    // hears the pet's own TTS while it is Speaking. Drop
                    // VAD-triggered events then. The hotkey barge-in flips to
                    // Listening before user speech arrives, so real speech
                    // after a barge-in is never suppressed.
                    let echoing = Self::echo_guard(&config, &state).await;
                    if echoing {
                        log::debug!(
                            "tts echo guard: dropping transcribed speech while Speaking"
                        );
                        continue;
                    }
                    abort.store(false, Ordering::SeqCst);
                    Self::run_agent(&utterance.text, &action_tx, &config, &abort, &app).await;
                }
                AudioEvent::Wake { text } => {
                    // Wake fires before any command transcript; play the short
                    // "noticed you" beat, then hand the same-breath command
                    // straight to the agent (no second listen window).
                    if let Some(app) = &app {
                        let _ = app.emit("pet-wake", ());
                    }
                    let _ = action_tx
                        .send(AgentAction::SetPetState(PetState::Listening))
                        .await;
                    if let Some(command) = text.filter(|s| !s.trim().is_empty()) {
                        abort.store(false, Ordering::SeqCst);
                        Self::run_agent(command.trim(), &action_tx, &config, &abort, &app).await;
                    }
                }
                AudioEvent::Greet => {
                    let cfg = config.read().await;
                    let greeting = format!(
                        "The user just tapped you. Greet them warmly in one short sentence and mention you are {} ready to help.",
                        cfg.pet_name
                    );
                    drop(cfg);
                    abort.store(false, Ordering::SeqCst);
                    Self::run_agent(&greeting, &action_tx, &config, &abort, &app).await;
                }
                // Hotkey always wins; VAD onset is suppressed by the echo
                // guard so the pet cannot barge itself out of Speaking.
                AudioEvent::ForceListen => {
                    let _ = action_tx
                        .send(AgentAction::SetPetState(PetState::Listening))
                        .await;
                }
                AudioEvent::Listening => {
                    if Self::echo_guard(&config, &state).await {
                        log::debug!("tts echo guard: dropping VAD onset while Speaking");
                        continue;
                    }
                    let _ = action_tx
                        .send(AgentAction::SetPetState(PetState::Listening))
                        .await;
                }
                // A listen window closed with nothing to transcribe: back to Idle.
                AudioEvent::Silence => {
                    let _ = action_tx
                        .send(AgentAction::SetPetState(PetState::Idle))
                        .await;
                }
            }
        }
    }

    /// Half-duplex echo guard: true while the pet is Speaking in "always"
    /// listen mode, where the mic would otherwise hear the pet's own TTS.
    /// Documented behaviour: VAD onset and transcribed Speech are dropped
    /// then; the Cmd+Shift+Space hotkey still works because it emits
    /// ForceListen, which is never guarded.
    async fn echo_guard(
        config: &Arc<RwLock<XenonConfig>>,
        state: &Arc<RwLock<PetState>>,
    ) -> bool {
        let guarded = {
            let cfg = config.read().await;
            matches!(cfg.listen_mode.as_str(), "always" | "wake_word")
        };
        guarded && matches!(*state.read().await, PetState::Speaking)
    }

    async fn run_agent(
        text: &str,
        action_tx: &Sender<AgentAction>,
        config: &Arc<RwLock<XenonConfig>>,
        abort: &Arc<AtomicBool>,
        app: &Option<AppHandle>,
    ) {
        let cfg = config.read().await.clone();
        let agent = build_agent_async(&cfg, app.clone(), abort.clone()).await;

        if let Err(e) = run_turn(
            &agent,
            text,
            action_tx,
            cfg.reflex_rules_enabled,
            abort,
        )
        .await
        {
            log::error!("Agent error: {}", e);
            let _ = action_tx
                .send(AgentAction::Speak(
                    "I encountered an error processing that request.".to_string(),
                ))
                .await;
            let _ = action_tx.send(AgentAction::TurnFinished).await;
        }
    }

    /// Clone of the audio channel, so Tauri commands can inject utterances
    /// (pet taps, text input, wake word) without owning the Runtime.
    pub fn audio_sender(&self) -> Sender<AudioEvent> {
        self.audio_tx.clone()
    }

    /// Voice picker Preview: one-off neural speaker/speed.
    pub fn preview_neural(
        &self,
        text: &str,
        speaker: Option<u32>,
        speed: Option<f32>,
    ) -> anyhow::Result<()> {
        self.tts.preview_neural(text, speaker, speed)
    }

    /// Voice picker Preview: a macOS system voice.
    pub fn preview_system(&self, voice: &str, text: &str) -> anyhow::Result<()> {
        self.tts.preview_system(voice, text)
    }

    /// Performance toggle off: load the TTS model at startup.
    pub fn preload_tts(&self) {
        self.tts.preload();
    }
}

/// TurnFinished must become Idle only when nothing is left to play; while the
/// speech queue is non-empty or audio is playing the drain watcher defers it.
fn turn_finished_next_state(tts_busy: bool) -> Option<PetState> {
    if tts_busy {
        None
    } else {
        Some(PetState::Idle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{AudioEvent, Utterance};

    /// TurnFinished defers Idle only while audio is still playing.
    #[test]
    fn turn_finished_defers_idle_while_busy() {
        assert_eq!(turn_finished_next_state(true), None);
    }

    #[test]
    fn turn_finished_is_idle_once_drained() {
        assert_eq!(turn_finished_next_state(false), Some(PetState::Idle));
    }

    fn test_runtime() -> Runtime {
        Runtime::new(Arc::new(RwLock::new(XenonConfig::default())))
    }

    // ---- Tier 0 reflex (headless path) -------------------------------------

    use crate::agent::Agent;
    use crate::events::ToolCall as EventToolCall;
    use crate::provider::{ChatRequest, ChatStream, Provider};
    use crate::events::ToolResult as ExecResult;
    use crate::tools::Tool;
    use async_trait::async_trait;

    /// Provider that panics if any completion is requested: proves the quick
    /// path never reaches the LLM.
    struct PanickingProvider;

    #[async_trait]
    impl Provider for PanickingProvider {
        async fn chat_stream(&self, _req: ChatRequest) -> anyhow::Result<ChatStream> {
            panic!("LLM provider must not be called on a Tier 0 hit");
        }
        async fn chat(&self, _req: ChatRequest) -> anyhow::Result<String> {
            panic!("LLM provider must not be called on a Tier 0 hit");
        }
    }

    /// Provider that answers in plain text and counts calls / captures the
    /// last request (for the fall-back context assertion).
    struct CountingProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        last_req: Arc<Mutex<Option<ChatRequest>>>,
    }

    #[async_trait]
    impl Provider for CountingProvider {
        async fn chat_stream(&self, req: ChatRequest) -> anyhow::Result<ChatStream> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            *self.last_req.lock().unwrap() = Some(req);
            Ok(Box::pin(futures::stream::iter(vec![Ok(
                crate::provider::ChatChunk {
                    content: "done".to_string(),
                    tool_calls: vec![],
                    finish_reason: Some("stop".to_string()),
                    logprobs: vec![],
                },
            )])))
        }
        async fn chat(&self, _req: ChatRequest) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok("done".to_string())
        }
    }

    /// Mock `open` tool: records args, can be made to fail.
    struct MockOpenTool {
        seen: Arc<Mutex<Vec<serde_json::Value>>>,
        fail: bool,
    }

    #[async_trait]
    impl Tool for MockOpenTool {
        fn name(&self) -> &str {
            "open"
        }
        fn description(&self) -> &str {
            "Mock open"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ExecResult> {
            self.seen.lock().unwrap().push(args);
            if self.fail {
                anyhow::bail!("mock open failed");
            }
            Ok(ExecResult {
                call_id: "t".to_string(),
                result: serde_json::json!({"opened": "x"}),
                is_error: false,
                error_message: None,
                image: None,
            })
        }
    }

    fn test_agent(
        provider: Arc<dyn Provider>,
        tools: Vec<Box<dyn Tool>>,
    ) -> Agent {
        Agent::with_roles(
            provider.clone(),
            provider,
            tools,
            XenonConfig::default(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(Vec::new())),
        )
    }

    async fn collect(rx: &Receiver<AgentAction>) -> Vec<AgentAction> {
        let mut out = Vec::new();
        while let Ok(a) = rx.try_recv() {
            out.push(a);
        }
        out
    }

    /// Headless-path integration: a Tier 0 hit executes the mock tool and the
    /// panicking provider is never called.
    #[tokio::test]
    async fn quick_hit_skips_the_llm() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let agent = test_agent(
            Arc::new(PanickingProvider),
            vec![Box::new(MockOpenTool {
                seen: seen.clone(),
                fail: false,
            })],
        );
        let (tx, rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn(&agent, "open Safari", &tx, true, &abort).await.unwrap();

        assert_eq!(outcome, ReflexOutcome::Quick);
        let expected = vec![serde_json::json!({ "app_or_file_or_url": "Safari" })];
        assert_eq!(seen.lock().unwrap().as_slice(), expected.as_slice());
        let actions = collect(&rx).await;
        assert!(actions
            .iter()
            .any(|a| matches!(a, AgentAction::ExecuteTool(EventToolCall { name, .. }) if name == "open")));
        assert!(actions
            .iter()
            .any(|a| matches!(a, AgentAction::Speak(s) if s == "Opening Safari.")));
        assert!(actions
            .iter()
            .any(|a| matches!(a, AgentAction::SetPetState(PetState::Thinking))));
        assert!(actions.iter().any(|a| matches!(a, AgentAction::TurnFinished)));
    }

    /// A near-miss must reach the LLM (mock provider IS called).
    #[tokio::test]
    async fn quick_miss_calls_the_llm() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let last_req = Arc::new(Mutex::new(None));
        let provider = Arc::new(CountingProvider {
            calls: calls.clone(),
            last_req: last_req.clone(),
        });
        let agent = test_agent(provider, vec![]);
        let (tx, rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn(
            &agent,
            "open the email from Bob and reply",
            &tx,
            true,
            &abort,
        )
        .await
        .unwrap();

        assert_eq!(outcome, ReflexOutcome::Agent);
        assert_eq!(calls.load(Ordering::Relaxed), 2); // plan + turn
        let _ = collect(&rx).await;
    }

    /// A failing quick tool falls back to the LLM with error context.
    #[tokio::test]
    async fn quick_tool_error_falls_back_to_the_llm() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let last_req = Arc::new(Mutex::new(None));
        let provider = Arc::new(CountingProvider {
            calls: calls.clone(),
            last_req: last_req.clone(),
        });
        let agent = test_agent(
            provider,
            vec![Box::new(MockOpenTool {
                seen: Arc::new(Mutex::new(Vec::new())),
                fail: true,
            })],
        );
        let (tx, rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn(&agent, "open Safari", &tx, true, &abort).await.unwrap();

        assert_eq!(outcome, ReflexOutcome::Agent);
        assert_eq!(calls.load(Ordering::Relaxed), 2); // plan + turn
        let req = last_req.lock().unwrap().clone().unwrap();
        let user = req
            .messages
            .iter()
            .find(|m| matches!(m.role, crate::provider::ChatRole::User))
            .map(|m| match &m.content {
                crate::provider::MessageContent::Text(t) => t.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        assert!(user.contains("Quick action open failed: mock open failed"), "got: {user}");
        let _ = collect(&rx).await;
    }

    /// "stop" aborts without touching the provider or the tool registry.
    #[tokio::test]
    async fn abort_hit_stops_the_turn() {
        let agent = test_agent(Arc::new(PanickingProvider), vec![]);
        let (tx, rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn(&agent, "stop", &tx, true, &abort).await.unwrap();

        assert_eq!(outcome, ReflexOutcome::Aborted);
        assert!(abort.load(Ordering::SeqCst));
        let actions = collect(&rx).await;
        assert!(actions
            .iter()
            .any(|a| matches!(a, AgentAction::Speak(s) if s == "Okay, stopping.")));
        assert!(actions.iter().any(|a| matches!(a, AgentAction::TurnFinished)));
    }

    /// With the toggle off, even "open Safari" goes to the LLM.
    #[tokio::test]
    async fn disabled_toggle_skips_the_rules() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = Arc::new(CountingProvider {
            calls: calls.clone(),
            last_req: Arc::new(Mutex::new(None)),
        });
        let agent = test_agent(provider, vec![]);
        let (tx, rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn(&agent, "open Safari", &tx, false, &abort).await.unwrap();

        assert_eq!(outcome, ReflexOutcome::Agent);
        assert_eq!(calls.load(Ordering::Relaxed), 2); // plan + turn
        let _ = collect(&rx).await;
    }

    #[tokio::test]
    async fn test_runtime_creation() {
        let runtime = test_runtime();
        // state starts at Idle
        let s = runtime.state.read().await.clone();
        assert!(matches!(s, PetState::Idle));
    }

    #[tokio::test]
    async fn test_runtime_start() {
        let runtime = test_runtime();
        runtime.start();
        // No panic = success.
    }

    /// A Greet event must reach the agent loop and come back as pet state
    /// changes, proving the audio channel is wired to the agent (ticket 10).
    ///
    /// Uses a black-hole provider URL so the Thinking state stays observable
    /// while the HTTP connection times out.
    #[tokio::test]
    async fn test_greet_event_reaches_agent_loop() {
        // tts disabled: keep tests silent (no fallback `say`); TEST-NET-1
        // provider URL keeps Thinking observable while HTTP times out.
        let mut cfg = XenonConfig {
            tts_enabled: false,
            provider: crate::config::ProviderConfig {
                provider_url: "http://192.0.2.1:9".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.migrate();
        let config = Arc::new(RwLock::new(cfg));
        let runtime = Runtime::new(config);
        runtime.start();

        let state = runtime.state.clone();
        runtime
            .audio_sender()
            .send(AudioEvent::Greet)
            .await
            .unwrap();

        let mut saw_thinking = false;
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let s = state.read().await.clone();
            if matches!(s, PetState::Thinking) {
                saw_thinking = true;
                break;
            }
        }
        assert!(saw_thinking, "Greet should push the pet into Thinking");
    }

    /// A Speech event must also drive the state machine through Thinking.
    #[tokio::test]
    async fn test_speech_event_reaches_agent_loop() {
        let mut cfg = XenonConfig {
            tts_enabled: false, // keep tests silent (no fallback `say`)
            provider: crate::config::ProviderConfig {
                provider_url: "http://192.0.2.1:9".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.migrate();
        let config = Arc::new(RwLock::new(cfg));
        let runtime = Runtime::new(config);
        runtime.start();

        let state = runtime.state.clone();
        runtime
            .audio_sender()
            .send(AudioEvent::Speech(Utterance {
                text: "Hello".to_string(),
                confidence: 1.0,
            }))
            .await
            .unwrap();

        let mut saw_thinking = false;
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let s = state.read().await.clone();
            if matches!(s, PetState::Thinking) {
                saw_thinking = true;
                break;
            }
        }
        assert!(saw_thinking, "Speech should push the pet into Thinking");
    }
}