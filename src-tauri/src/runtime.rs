use async_channel::{bounded, Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::{AppHandle, Emitter};
use tokio::sync::RwLock;

use crate::agent::Agent;
use crate::config::XenonConfig;
use crate::engine::{self, EngineManager};
use crate::events::{AgentAction, AudioEvent, PetState};
use crate::provider::{FallbackProvider, OpenAICompatProvider, Provider};
use crate::tools;
use crate::tts::Tts;
use crate::ui::ArcRwLockConfig;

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
    // Escalation "thinker" chain (reflex tier T2): thinker runs the agent's
    // model chain, built here so its fallback to `agent` is applied.
    let thinker_provider = chain(crate::config::Role::Thinker);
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
        app: app.clone(),
        provider: Some(vision_provider),
        vision_model: vision.effective_vision_model().to_string(),
        vision_temperature: vision.resolve_temperature(0.0),
        vision: cfg.role_profile(crate::config::Role::Agent).supports_vision,
        notes: notes.clone(),
        allow_scripts: cfg.allow_scripts,
        browser_eval: cfg.browser_eval_enabled,
        web,
        mail: cfg.mail_tools_enabled,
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
    .with_thinker_provider(thinker_provider)
    .with_app(app)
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
    run_turn_full(agent, None, None, text, emit, reflex_rules, abort, None).await
}

/// Like [`run_turn`], but also runs the Tier 1 reflex model (spec §4.4) when
/// *engine* is `Some` and Running and `reflex_enabled` is on. On escalation the
/// turn continues on *thinker* (the thinker role chain; falls back to *agent*).
/// *shared* is the live config (daily escalation budget + badge); `None` in
/// tests, where the budget is not persisted.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn_full(
    agent: &Agent,
    thinker: Option<&Agent>,
    engine: Option<&crate::engine::EngineManager>,
    text: &str,
    emit: &Sender<AgentAction>,
    reflex_rules: bool,
    abort: &Arc<AtomicBool>,
    shared: Option<&ArcRwLockConfig>,
) -> anyhow::Result<ReflexOutcome> {
    // Opt-in local routing log (spec §4.6): the guard records exactly one turn
    // on drop, off the hot path, so every return below is logged once.
    let log = crate::reflex_log::TurnGuard::new(agent.config(), text);
    if reflex_rules {
        if let Some(hit) = crate::intent::match_intent(text) {
            if hit.tool == crate::intent::ABORT_TOOL {
                log.tier(crate::reflex_log::Tier::T0);
                log.tool(&hit.tool);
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
            // Overlap: the ack text is already fixed for every intent except
            // frontmost_app (whose answer comes from the tool result), so
            // start TTS before the tool runs. Barge-in/stop clears the queue
            // exactly as for any other Speak.
            let fixed_ack = (hit.tool != "frontmost_app").then(|| hit.ack.clone());
            if let Some(ack) = &fixed_ack {
                let _ = emit.send(AgentAction::Speak(ack.clone())).await;
            }
            match agent.run_quick(&call, emit).await {
                Ok(result) => {
                    let ack = quick_ack(&hit, &result);
                    log.tier(crate::reflex_log::Tier::T0);
                    log.tool(&hit.tool);
                    if fixed_ack.is_none() {
                        let _ = emit.send(AgentAction::Speak(ack)).await;
                    }
                    let _ = emit.send(AgentAction::TurnFinished).await;
                    return Ok(ReflexOutcome::Quick);
                }
                Err(err) => {
                    log.tier(crate::reflex_log::Tier::T2);
                    log.tool(&call.name);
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

    // --- Tier 1: reflex model (spec §4.4) -----------------------------------
    if let Some(mgr) = engine {
        let cfg = agent.config();
        if cfg.reflex_enabled && matches!(mgr.status(), crate::engine::Status::Running { .. }) {
            // A reflex turn resets the idle-stop timer (spec §9).
            mgr.note_turn();
            // Cheap lexical precheck (issue #7 perf): escalate before the T1
            // call when E5/E6 already trip on the text alone.
            if let Some(reason) = crate::reflex::precheck(text, cfg) {
                let r = reason.as_str();
                log.tier(crate::reflex_log::Tier::T1);
                log.reason(r);
                let esc = Escalation {
                    reason: r.to_string(),
                    handoff: format!("escalated: {r}"),
                };
                return escalate(agent, thinker, esc, text, emit, shared).await;
            }
            match reflex_turn(agent, mgr, text, emit, abort).await {
                Ok(ReflexResult::Accepted(ack, tool, pmin)) => {
                    log.tier(crate::reflex_log::Tier::T1);
                    log.tool(&tool);
                    if let Some(p) = pmin {
                        log.p_min(p);
                    }
                    let _ = emit.send(AgentAction::Speak(ack)).await;
                    let _ = emit.send(AgentAction::TurnFinished).await;
                    return Ok(ReflexOutcome::Quick);
                }
                Ok(ReflexResult::Escalated(esc, tool, pmin)) => {
                    log.tier(crate::reflex_log::Tier::T1);
                    log.reason(&esc.reason);
                    if let Some(t) = tool {
                        log.tool(&t);
                    }
                    if let Some(p) = pmin {
                        log.p_min(p);
                    }
                    return escalate(agent, thinker, esc, text, emit, shared).await;
                }
                Err(e) => {
                    log.tier(crate::reflex_log::Tier::T2);
                    log::info!("reflex tier failed ({e}); going straight to the agent");
                }
            }
        }
    }

    log.tier(crate::reflex_log::Tier::T2);
    agent.run_utterance(text, emit.clone()).await?;
    Ok(ReflexOutcome::Agent)
}

/// Hand-off from a reflex escalation: the reason plus the context the thinker
/// needs so it does not redo the reflex attempt.
#[derive(Default)]
struct Escalation {
    reason: String,
    handoff: String,
}

/// Outcome of one reflex turn.
enum ReflexResult {
    /// Accepted and executed; carries the templated ack, the tool name and p_min.
    Accepted(String, String, Option<f32>),
    /// Escalated; carries the hand-off, the attempted tool and p_min.
    Escalated(Escalation, Option<String>, Option<f32>),
}

/// Continue an escalated turn on the thinker chain (falls back to the agent).
///
/// The daily cap (spec §4.5) is checked first: when it is reached the turn does
/// NOT escalate — Xenon says so and stays on T1/T0.
#[allow(clippy::too_many_arguments)]
async fn escalate(
    agent: &Agent,
    thinker: Option<&Agent>,
    esc: Escalation,
    text: &str,
    emit: &Sender<AgentAction>,
    shared: Option<&ArcRwLockConfig>,
) -> anyhow::Result<ReflexOutcome> {
    let today = XenonConfig::local_day();
    if let Some(cfg) = shared {
        let (count, cap) = {
            let mut w = cfg.write().await;
            if w.cap_reached(&today) {
                drop(w);
                let _ = emit.send(AgentAction::Speak(crate::reflex::CAP_MESSAGE.to_string())).await;
                let _ = emit.send(AgentAction::TurnFinished).await;
                return Ok(ReflexOutcome::Quick);
            }
            w.record_escalation(&today);
            let pair = (w.reflex_escalation_count, w.reflex_daily_cap);
            let _ = w.save();
            pair
        };
        crate::ui::update_escalation_badge(agent.app(), count, cap);
    }
    let _ = emit
        .send(AgentAction::Escalated { reason: esc.reason.clone() })
        .await;
    let ctx = format!("{}\n\nUser utterance: {text}", esc.handoff);
    match (thinker, agent.thinker_provider()) {
        (Some(t), _) => t.run_utterance(&ctx, emit.clone()).await?,
        (None, Some(p)) => agent.run_utterance_with(p, &ctx, emit.clone()).await?,
        (None, None) => agent.run_utterance(&ctx, emit.clone()).await?,
    }
    Ok(ReflexOutcome::Agent)
}

/// Run the reflex model for one turn. `Accepted` = executed; `Escalated` =
/// hand-off for the thinker.
async fn reflex_turn(
    agent: &Agent,
    mgr: &crate::engine::EngineManager,
    text: &str,
    emit: &Sender<AgentAction>,
    abort: &Arc<AtomicBool>,
) -> anyhow::Result<ReflexResult> {
    let Some(profile) = mgr.profile().await else {
        anyhow::bail!("engine not running");
    };
    let model_id = crate::engine::selected_model(Some(agent.config())).id;
    let provider = crate::reflex::provider(&profile);
    let req = crate::reflex::request(&profile.model, &model_id, agent.tools(), text);

    let _ = emit.send(AgentAction::SetPetState(PetState::Thinking)).await;
    let (resp, index) = crate::reflex::attempt(&*provider, req)
        .await
        .ok_or_else(|| anyhow::anyhow!("no reflex response"))?;
    let pmin = crate::reflex::p_min(&resp);

    let mut tool_result = None;
    let mut verify = None;
    let mut decision = crate::reflex::decide(&crate::reflex::Step {
        utterance: text,
        response: &resp,
        index,
        tool_result: None,
        verify: None,
        cfg: agent.config(),
    });

    // Accept → execute through the same registry (confirmation gates apply),
    // then re-decide with the result so E4 can still escalate.
    if let crate::reflex::Decision::Accept(call) = decision.clone() {
        if abort.load(Ordering::SeqCst) {
            return Ok(ReflexResult::Escalated(
                Escalation {
                    reason: "unsure".to_string(),
                    handoff: "escalated: unsure".to_string(),
                },
                call.name.clone().into(),
                pmin,
            ));
        }
        match agent.run_quick(&call, emit).await {
            Ok(result) => {
                tool_result = Some(result.clone());
                // E4 cheap verification: frontmost_app must match after
                // open / switch_app.
                if matches!(call.name.as_str(), "open" | "switch_app") {
                    let probe = crate::events::ToolCall {
                        name: "frontmost_app".to_string(),
                        args: serde_json::json!({}),
                        call_id: uuid::Uuid::new_v4().to_string(),
                    };
                    if let Ok(v) = agent.run_quick(&probe, emit).await {
                        verify = v
                            .result
                            .get("frontmost_app")
                            .and_then(|x| x.as_str())
                            .map(str::to_string);
                    }
                }
                decision = crate::reflex::decide(&crate::reflex::Step {
                    utterance: text,
                    response: &resp,
                    index,
                    tool_result: tool_result.as_ref(),
                    verify: verify.as_deref(),
                    cfg: agent.config(),
                });
                if matches!(decision, crate::reflex::Decision::Accept(_)) {
                    return Ok(ReflexResult::Accepted(
                        reflex_ack(&call, &result),
                        call.name.clone(),
                        pmin,
                    ));
                }
            }
            Err(e) => {
                log::info!("reflex tool {} failed: {e}", call.name);
            }
        }
    }

    // Escalate.
    let reason = match decision {
        crate::reflex::Decision::Escalate(r) => r,
        crate::reflex::Decision::Accept(_) => crate::reflex::Reason::Unsure,
    };
    let call = resp.tool_calls.first().cloned();
    Ok(ReflexResult::Escalated(
        Escalation {
            reason: reason.as_str().to_string(),
            handoff: crate::reflex::handoff(call.as_ref(), tool_result.as_ref(), reason),
        },
        call.map(|c| c.name),
        pmin,
    ))
}

/// Templated ack for an accepted reflex tool (never model prose).
fn reflex_ack(call: &crate::events::ToolCall, result: &crate::events::ToolResult) -> String {
    if call.name == "frontmost_app" {
        if let Some(name) = result.result.get("frontmost_app").and_then(|v| v.as_str()) {
            return format!("You're in {name}.");
        }
    }
    if let Some(s) = result.result.get("summary").and_then(|v| v.as_str()) {
        return s.to_string();
    }
    format!("Done: {}.", call.name)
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
    /// Reflex engine manager (spec §4.2), attached at setup.
    engine: std::sync::OnceLock<Arc<crate::engine::EngineManager>>,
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
            engine: std::sync::OnceLock::new(),
        }
    }

    /// Attach the reflex engine manager so the runtime can run tier T1.
    pub fn attach_engine(&self, engine: Arc<crate::engine::EngineManager>) {
        let _ = self.engine.set(engine);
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
        let engine = self.engine.get().cloned();
        let tts = self.tts.clone();
        tauri::async_runtime::spawn(async move {
            Self::audio_loop(audio_rx, action_tx, config, state, abort, app, engine, tts).await;
        });

        // Reflex warm-up: on each engine-ready, send ONE request with the real
        // tool schemas so the prefix cache is warm before the first T1 call.
        if let Some(engine) = self.engine.get() {
            let engine = engine.clone();
            let config = self.config.clone();
            let app = self.app.clone();
            let abort = self.abort.clone();
            tauri::async_runtime::spawn(async move {
                Self::warmup_loop(engine, config, app, abort).await;
            });
        }

        // Reflex idle-stop (spec §9): stop the sidecar after `reflex_idle_minutes`
        // without a reflex turn; the next turn restarts it (warm-up reruns).
        if let Some(engine) = self.engine.get() {
            let engine = engine.clone();
            let config = self.config.clone();
            tauri::async_runtime::spawn(async move {
                Self::idle_stop_loop(engine, config).await;
            });
        }
    }

    /// Check once a minute whether the reflex sidecar has been idle past
    /// `reflex_idle_minutes` (0 = never) and stop it.
    async fn idle_stop_loop(engine: Arc<EngineManager>, config: Arc<RwLock<XenonConfig>>) {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let minutes = config.read().await.reflex_idle_minutes;
            if crate::duplex::idle_stop_due(engine.last_turn(), Instant::now(), minutes)
                && matches!(engine.status(), crate::engine::Status::Running { .. })
            {
                log::info!("reflex: idle > {minutes} min without a turn; stopping sidecar");
                engine.stop().await;
            }
        }
    }

    /// Subscribe to engine-ready and send the reflex warm-up each time.
    async fn warmup_loop(
        engine: Arc<EngineManager>,
        config: Arc<RwLock<XenonConfig>>,
        app: Option<AppHandle>,
        abort: Arc<AtomicBool>,
    ) {
        let mut ready = engine.ready_rx();
        loop {
            if ready.changed().await.is_err() {
                break;
            }
            let Some(profile) = engine.profile().await else {
                continue;
            };
            let cfg = config.read().await.clone();
            if !cfg.reflex_enabled {
                continue;
            }
            let agent = build_agent_async(&cfg, app.clone(), abort.clone()).await;
            let model_id = engine::selected_model(Some(&cfg)).id;
            let provider = crate::reflex::provider(&profile);
            crate::reflex::warmup(&*provider, &profile.model, &model_id, agent.tools()).await;

            // Latency gate (spec §7): 5 warm calls, p50; slow LFM3 on a gated
            // profile switches to Qwen3-0.6B when installed, else offers it.
            if let Some((action, p)) =
                crate::gate::run(&engine, &cfg, agent.tools()).await
            {
                let profile_name = crate::engine::detect().name().to_string();
                let mut w = config.write().await;
                w.reflex_gate_results.insert(profile_name, p);
                match action {
                    crate::gate::Action::Keep => {}
                    crate::gate::Action::Switch(id) => {
                        w.reflex_model = id.clone();
                        let _ = w.save();
                        drop(w);
                        log::info!("reflex gate: switching to {id} (p50 {p:.2}s)");
                        engine.stop().await;
                        if let Err(e) = engine.start().await {
                            log::warn!("reflex gate restart failed: {e}");
                        }
                        continue;
                    }
                    crate::gate::Action::Offer(id) => {
                        let _ = w.save();
                        drop(w);
                        log::info!("reflex gate: offering {id} (p50 {p:.2}s)");
                        if let Some(app) = &app {
                            let _ = app.emit(
                                "reflex://gate",
                                serde_json::json!({ "model": id, "p50": p }),
                            );
                        }
                    }
                }
            }
        }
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
                // Badge only (issue #7): no pet-state change.
                AgentAction::Escalated { .. } => None,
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

            // Escalation badge (issue #7): tell the pet bubble to show "↑ thinker".
            if let AgentAction::Escalated { reason } = &action {
                if let Some(app) = &app {
                    let _ = app.emit("pet-escalated", reason.as_str());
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
    #[allow(clippy::too_many_arguments)]
    async fn audio_loop(
        audio_rx: Receiver<AudioEvent>,
        action_tx: Sender<AgentAction>,
        config: Arc<RwLock<XenonConfig>>,
        state: Arc<RwLock<PetState>>,
        abort: Arc<AtomicBool>,
        app: Option<AppHandle>,
        engine: Option<Arc<EngineManager>>,
        tts: Arc<Tts>,
    ) {
        while let Ok(event) = audio_rx.recv().await {
            // Rebuild per turn so config changes (rules, tools, thinker chain)
            // take effect, and read the live Tier 0 flag.
            let cfg = config.read().await.clone();
            let agent = build_agent(&cfg, app.clone(), abort.clone());
            let reflex_rules = cfg.reflex_rules_enabled;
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
                    // Restart the reflex sidecar if the idle-stop (spec §9)
                    // stopped it; warm-up reruns on the engine-ready event.
                    if cfg.reflex_enabled {
                        if let Some(engine) = &engine {
                            let stopped =
                                matches!(engine.status(), crate::engine::Status::Stopped);
                            if stopped && crate::engine::installed_engine().is_some() {
                                let engine = engine.clone();
                                tauri::async_runtime::spawn(async move {
                                    if let Err(e) = engine.start().await {
                                        log::warn!("reflex: restart after idle failed: {e}");
                                    }
                                });
                            }
                        }
                    }
                    // Backchannel filler (spec §6): one short cached filler if
                    // the turn produces no audio 1.2 s after end of speech.
                    // Disarmed when the turn ends (T0/reflex turns finish fast).
                    let (backchannel, turn_tx) =
                        Backchannel::arm(tts.clone(), cfg.voice_backchannel && cfg.tts_enabled, action_tx.clone());
                    let _ = run_turn_full(&agent, None, engine.as_deref(), &utterance.text, &turn_tx, reflex_rules, &abort, Some(&config))
                        .await;
                    backchannel.disarm();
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
                        let _ = run_turn_full(
                            &agent,
                            None,
                            engine.as_deref(),
                            command.trim(),
                            &action_tx,
                            reflex_rules,
                            &abort,
                            Some(&config),
                        )
                        .await;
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
                    let _ = run_turn_full(&agent, None, engine.as_deref(), &greeting, &action_tx, reflex_rules, &abort, Some(&config)).await;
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

    /// Shared TTS handle (audio worker wires the VPIO AEC sink through it).
    pub fn tts_handle(&self) -> Arc<Tts> {
        self.tts.clone()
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

/// Backchannel filler (spec §6): a slow thinker turn gets one short cached
/// filler. `arm` spawns the 1.2 s timer and returns a forwarding sender that
/// records whether the turn produced audio; `disarm` cancels. Turns that
/// finish quickly (T0/reflex) are disarmed before the timer fires. No new
/// Pet State.
struct Backchannel {
    cancel: Arc<AtomicBool>,
}

impl Backchannel {
    fn arm(
        tts: Arc<Tts>,
        enabled: bool,
        out: Sender<AgentAction>,
    ) -> (Backchannel, Sender<AgentAction>) {
        let cancel = Arc::new(AtomicBool::new(!enabled));
        let got_audio = Arc::new(AtomicBool::new(false));
        if enabled {
            let cancel = cancel.clone();
            let got_audio = got_audio.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(crate::duplex::BACKCHANNEL_DELAY).await;
                if !cancel.load(Ordering::Relaxed) && !got_audio.load(Ordering::Relaxed) {
                    log::info!("backchannel: speaking filler");
                    tts.speak_filler();
                }
            });
        }
        // Forwarding channel: every turn action passes through, `Speak` sets
        // got_audio so the filler never talks over the reply.
        let (turn_tx, turn_rx) = async_channel::bounded::<AgentAction>(32);
        {
            let got_audio = got_audio.clone();
            tauri::async_runtime::spawn(async move {
                while let Ok(action) = turn_rx.recv().await {
                    if matches!(action, AgentAction::Speak(_)) {
                        got_audio.store(true, Ordering::Relaxed);
                    }
                    if out.send(action).await.is_err() {
                        break;
                    }
                }
            });
        }
        (Backchannel { cancel }, turn_tx)
    }

    fn disarm(&self) {
        self.cancel.store(true, Ordering::Relaxed);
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
            Ok("done".to_string())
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

    /// Serve a fixed non-stream OpenAI body on a local port; returns the port.
    async fn serve_openai(body: &'static str, n: usize) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for _ in 0..n {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        port
    }

    fn tool_call_json(name: &str, args: serde_json::Value, lp: &[(&str, f32)]) -> String {
        let content: Vec<serde_json::Value> = lp
            .iter()
            .map(|(t, p)| serde_json::json!({"token": t, "logprob": p, "top_logprobs": []}))
            .collect();
        let body = serde_json::json!({
            "choices": [{
                "message": {
                    "content": "",
                    "tool_calls": [{"id": "c", "function": {"name": name, "arguments": args.to_string()}}]
                },
                "logprobs": {"content": content}
            }]
        });
        body.to_string()
    }

    /// Mock `frontmost_app` tool: reports a fixed app for E4 verification.
    struct MockFrontmost;
    #[async_trait]
    impl Tool for MockFrontmost {
        fn name(&self) -> &str {
            "frontmost_app"
        }
        fn description(&self) -> &str {
            "Mock frontmost"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ExecResult> {
            Ok(ExecResult {
                call_id: "t".to_string(),
                result: serde_json::json!({ "frontmost_app": "Safari" }),
                is_error: false,
                error_message: None,
                image: None,
            })
        }
    }

    fn reflex_agent(
        provider: Arc<dyn Provider>,
        thinker: Arc<dyn Provider>,
        tools: Vec<Box<dyn Tool>>,
    ) -> Agent {
        let cfg = XenonConfig { reflex_enabled: true, ..Default::default() };
        Agent::with_roles(
            provider,
            thinker.clone(),
            tools,
            cfg,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(Vec::new())),
        )
        .with_thinker_provider(thinker)
    }

    /// Accept: high-logprob `open` executes; the thinker is never called.
    #[tokio::test]
    async fn reflex_accept_executes_and_skips_thinker() {
        let body = tool_call_json("open", serde_json::json!({"app_or_file_or_url":"Safari"}), &[("open", -0.05), ("Safari", -0.2)]);
        let port = serve_openai(Box::leak(body.into_boxed_str()), 4).await;
        let engine = crate::engine::EngineManager::test_running(port, "Qwen3-0.6B-Q8_0.gguf").await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let agent = reflex_agent(
            Arc::new(PanickingProvider),
            Arc::new(CountingProvider { calls: calls.clone(), last_req: Arc::new(Mutex::new(None)) }),
            vec![
                Box::new(MockOpenTool { seen: seen.clone(), fail: false }),
                Box::new(MockFrontmost),
            ],
        );
        let (tx, rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn_full(&agent, None, Some(&engine), "open Safari", &tx, false, &abort, None)
            .await
            .unwrap();

        assert_eq!(outcome, ReflexOutcome::Quick);
        assert_eq!(calls.load(Ordering::Relaxed), 0, "thinker must not run on accept");
        assert_eq!(seen.lock().unwrap().len(), 1, "open executed once");
        let actions = collect(&rx).await;
        assert!(actions.iter().any(|a| matches!(a, AgentAction::Speak(_))));
    }

    /// Escalate (tool): thinker runs and receives the hand-off context. Uses a
    /// multi-thread runtime so the old thread_local hand-off would be lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn reflex_escalate_tool_calls_thinker_with_handoff() {
        let body = tool_call_json("escalate", serde_json::json!({"reason":"knowledge"}), &[]);
        let port = serve_openai(Box::leak(body.into_boxed_str()), 4).await;
        let engine = crate::engine::EngineManager::test_running(port, "m.gguf").await;
        let last = Arc::new(Mutex::new(None));
        let agent = reflex_agent(
            Arc::new(PanickingProvider),
            Arc::new(CountingProvider { calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)), last_req: last.clone() }),
            vec![Box::new(MockFrontmost)],
        );
        let (tx, rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn_full(&agent, None, Some(&engine), "explain rust", &tx, false, &abort, None)
            .await
            .unwrap();

        assert_eq!(outcome, ReflexOutcome::Agent);
        let actions = collect(&rx).await;
        assert!(actions
            .iter()
            .any(|a| matches!(a, AgentAction::Escalated { reason } if reason == "knowledge")));
        let req = last.lock().unwrap().clone().expect("thinker called");
        let text = format!("{:?}", req.messages);
        assert!(text.contains("escalated: knowledge"), "hand-off context: {text}");
    }

    /// Escalate (prose): no tool call → thinker with hand-off.
    #[tokio::test]
    async fn reflex_prose_escalates() {
        let body = r#"{"choices":[{"message":{"content":"I think..."},"logprobs":{"content":[]}}]}"#;
        let port = serve_openai(Box::leak(body.to_string().into_boxed_str()), 4).await;
        let engine = crate::engine::EngineManager::test_running(port, "m.gguf").await;
        let last = Arc::new(Mutex::new(None));
        let agent = reflex_agent(
            Arc::new(PanickingProvider),
            Arc::new(CountingProvider { calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)), last_req: last.clone() }),
            vec![Box::new(MockFrontmost)],
        );
        let (tx, _rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn_full(&agent, None, Some(&engine), "open Safari", &tx, false, &abort, None)
            .await
            .unwrap();
        assert_eq!(outcome, ReflexOutcome::Agent);
        assert!(last.lock().unwrap().is_some(), "thinker called on prose");
    }

    /// Escalate (low logprob): E3 → thinker.
    #[tokio::test]
    async fn reflex_low_logprob_escalates() {
        let body = tool_call_json("open", serde_json::json!({"app_or_file_or_url":"Safari"}), &[("open", -0.05), ("Safari", -1.3)]);
        let port = serve_openai(Box::leak(body.into_boxed_str()), 4).await;
        let engine = crate::engine::EngineManager::test_running(port, "m.gguf").await;
        let last = Arc::new(Mutex::new(None));
        let agent = reflex_agent(
            Arc::new(PanickingProvider),
            Arc::new(CountingProvider { calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)), last_req: last.clone() }),
            vec![Box::new(MockOpenTool { seen: Arc::new(Mutex::new(Vec::new())), fail: false }), Box::new(MockFrontmost)],
        );
        let (tx, _rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn_full(&agent, None, Some(&engine), "open Safari", &tx, false, &abort, None)
            .await
            .unwrap();
        assert_eq!(outcome, ReflexOutcome::Agent);
        assert!(last.lock().unwrap().is_some(), "thinker called on low logprob");
    }

    /// Escalate (tool error): E4 → thinker with failed hand-off.
    #[tokio::test]
    async fn reflex_tool_error_escalates() {
        let body = tool_call_json("open", serde_json::json!({"app_or_file_or_url":"Safari"}), &[("open", -0.05), ("Safari", -0.2)]);
        let port = serve_openai(Box::leak(body.into_boxed_str()), 4).await;
        let engine = crate::engine::EngineManager::test_running(port, "m.gguf").await;
        let last = Arc::new(Mutex::new(None));
        let agent = reflex_agent(
            Arc::new(PanickingProvider),
            Arc::new(CountingProvider { calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)), last_req: last.clone() }),
            vec![Box::new(MockOpenTool { seen: Arc::new(Mutex::new(Vec::new())), fail: true }), Box::new(MockFrontmost)],
        );
        let (tx, _rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn_full(&agent, None, Some(&engine), "open Safari", &tx, false, &abort, None)
            .await
            .unwrap();
        assert_eq!(outcome, ReflexOutcome::Agent);
        let req = last.lock().unwrap().clone().expect("thinker called on tool error");
        let text = format!("{:?}", req.messages);
        assert!(text.contains("escalated:"), "hand-off context present: {text}");
    }

    /// Daily cap reached: speak the cap message, do NOT call the thinker, stay
    /// on the quick tier (issue #7).
    #[tokio::test]
    async fn reflex_daily_cap_blocks_escalation() {
        let body = r#"{"choices":[{"message":{"content":"I think..."},"logprobs":{"content":[]}}]}"#;
        let port = serve_openai(Box::leak(body.to_string().into_boxed_str()), 4).await;
        let engine = crate::engine::EngineManager::test_running(port, "m.gguf").await;
        let last = Arc::new(Mutex::new(None));
        let agent = reflex_agent(
            Arc::new(PanickingProvider),
            Arc::new(CountingProvider { calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)), last_req: last.clone() }),
            vec![Box::new(MockFrontmost)],
        );
        // Shared config already at the cap for today.
        let mut cfg = XenonConfig { reflex_daily_cap: 1, ..Default::default() };
        let today = XenonConfig::local_day();
        cfg.record_escalation(&today);
        let shared = Arc::new(RwLock::new(cfg));
        let (tx, rx) = async_channel::bounded(64);
        let abort = Arc::new(AtomicBool::new(false));

        let outcome = run_turn_full(&agent, None, Some(&engine), "open Safari", &tx, false, &abort, Some(&shared))
            .await
            .unwrap();
        // Stays quick (cap message spoken), thinker never called.
        assert_eq!(outcome, ReflexOutcome::Quick);
        assert!(last.lock().unwrap().is_none(), "thinker not called at cap");
        let actions = collect(&rx).await;
        assert!(
            actions.iter().any(|a| matches!(a, AgentAction::Speak(t) if t == crate::reflex::CAP_MESSAGE)),
            "cap message spoken"
        );
        assert!(!actions.iter().any(|a| matches!(a, AgentAction::Escalated { .. })), "no escalation at cap");
    }
}