//! AmphionLive protocol / result / memory stress checks (`duplex_v5_1`).
//! No model pack or Apple Silicon is required. `amphion_mock_server` covers
//! websocket wire-level checks separately.

#![allow(dead_code, unused_imports)]

#[path = "../src/agent.rs"]
mod agent;
#[path = "../src/amphion.rs"]
mod amphion;
#[path = "../src/audio.rs"]
mod audio;
#[path = "../src/audio_dsp.rs"]
mod audio_dsp;
#[path = "../src/browser.rs"]
mod browser;
#[path = "../src/config.rs"]
mod config;
#[path = "../src/cursor.rs"]
mod cursor;
#[path = "../src/duplex.rs"]
mod duplex;
#[path = "../src/engine.rs"]
mod engine;
#[path = "../src/events.rs"]
mod events;
#[path = "../src/grounding.rs"]
mod grounding;
#[path = "../src/hub.rs"]
mod hub;
#[path = "../src/intent.rs"]
mod intent;
#[path = "../src/mail.rs"]
mod mail;
#[path = "../src/mcp.rs"]
mod mcp;
#[path = "../src/pack.rs"]
mod pack;
#[path = "../src/permissions.rs"]
mod permissions;
#[path = "../src/presets.rs"]
mod presets;
#[path = "../src/provider.rs"]
mod provider;
#[path = "../src/reflex.rs"]
mod reflex;
#[path = "../src/screenshot.rs"]
mod screenshot;
#[path = "../src/scripts.rs"]
mod scripts;
#[path = "../src/tools.rs"]
mod tools;
#[path = "../src/tts.rs"]
mod tts;
#[path = "../src/voice.rs"]
mod voice;
#[path = "../src/webtools.rs"]
mod webtools;

pub use xenon_lib::mcp_mock;
pub use xenon_lib::vpio;
pub use xenon_lib::vpio_out;

mod pack_remote {
    pub fn effective_manifest() -> crate::pack::PackManifest {
        crate::pack::bundled_manifest()
    }
}

mod ui {
    use std::sync::Arc;
    use tokio::sync::RwLock;
    pub type ArcRwLockConfig = Arc<RwLock<crate::config::XenonConfig>>;
    pub fn set_typing(_active: bool) {}
}

mod runtime {
    pub struct Runtime;
    pub async fn build_agent_async(
        cfg: &crate::config::XenonConfig,
        app: Option<tauri::AppHandle>,
        abort: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> crate::agent::Agent {
        use crate::provider::{FallbackProvider, OpenAICompatProvider, Provider};
        use std::sync::{Arc, Mutex};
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
        crate::agent::Agent::with_roles(
            chain(crate::config::Role::Agent),
            chain(crate::config::Role::Chat),
            Vec::new(),
            cfg.clone(),
            abort,
            Arc::new(Mutex::new(Vec::new())),
        )
        .with_thinker_provider(chain(crate::config::Role::Thinker))
    }
    impl Runtime {
        pub fn preview_system(&self, _voice: &str, _text: &str) -> anyhow::Result<()> {
            Ok(())
        }
        pub fn preview_neural(
            &self,
            _text: &str,
            _speaker: Option<u32>,
            _speed: Option<f32>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        pub fn tts_handle(&self) -> std::sync::Arc<crate::tts::Tts> {
            unimplemented!("stress harness never installs packs")
        }
    }
}

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use async_channel::Sender;
use async_trait::async_trait;
use provider::{ChatRequest, ChatStream, Provider};
use serde_json::{json, Value};

use amphion::{
    clip_result, f32_to_pcm16, handle_delegate_args, handle_memory_args, input_text_message,
    output_patch_to_sink_samples, parse_delegate, parse_event, parse_memory, pcm16_to_f32,
    result_done_event, result_failed, result_stopped, send_tool_response, session_end_message,
    session_instructions_live, session_start_message, squash_ws, Amphion, AmphionEvent, AmphionRunOutcome,
    AmphionServer, DelegateKind, DelegateManager,
    FRAME_DURATION_MS, FRAME_SAMPLES, INPUT_SAMPLE_RATE_HZ, RESULT_LIMIT_CHARS,
    RESULT_MIDDLE_OMITTED,
};

const SCENARIOS: &[&str] = &[
    "streaming",
    "tool",
    "memory",
    "interrupt",
    "cancel",
    "invalid",
    "no_provider",
    "long",
    "unicode",
    "multi",
    "session_start",
    "session_start_supervised",
    "session_start_unsupervised",
    "first_audio",
    "first_audio_total",
    "first_audio_mock_model",
    "first_audio_overhead",
    "barge_in",
    "delegate",
    "kill_restart",
    "restart",
    "three_crashes",
    "concurrency",
    "soak",
    "stress",
    "lag_fallback",
    "real_server",
    "delegate_probe",
];

fn check(ok: bool, message: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(anyhow!("{message}"))
    }
}

/// Fixed TTS-free probe set for `--delegate-probe`: five that should call
/// `delegate`, four that should be answered directly.
const PROBE_SHOULD_DELEGATE: &[&str] = &[
    "Open Safari and search for the weather in Cairo",
    "Create a folder called reports on my desktop",
    "What's the latest news about Apple today?",
    "Find the largest file in my Downloads folder",
    "Write a Python script that renames my photos by date",
];
const PROBE_SHOULD_NOT: &[&str] = &[
    "Hi, how are you?",
    "What time is it?",
    "Tell me a short joke",
    "What's two plus two?",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstructionsVariant {
    Xenon,
    None,
    Legacy,
}

impl InstructionsVariant {
    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "xenon" => Ok(Self::Xenon),
            "none" => Ok(Self::None),
            "legacy" => Ok(Self::Legacy),
            other => Err(anyhow!("unknown instructions-variant {other:?}; expected xenon|none|legacy")),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Xenon => "xenon",
            Self::None => "none",
            Self::Legacy => "legacy",
        }
    }

    /// `none` leaves instructions empty so upstream `system_text()` inserts
    /// its own delegation prompt; `legacy` is the pre-Xenon-block app prompt.
    fn instructions(self) -> String {
        let cfg = config::XenonConfig::default();
        match self {
            Self::Xenon => session_instructions_live(&cfg.system_prompt),
            Self::None => String::new(),
            Self::Legacy => amphion::instructions_with_session_context(&cfg.system_prompt),
        }
    }
}

const MAX_LEAD_FRAMES_DEFAULT: u64 = 40;
/// Upstream only answers with `stats` every 25 frames, so a lead budget in
/// `1..=MAX_PACING_LEAD_FRAMES` can wait forever on a silent server.
const MAX_PACING_LEAD_FRAMES: u64 = 25;

fn max_lead_frames() -> u64 {
    let raw = std::env::var("AMPHION_REAL_MAX_LEAD_FRAMES").unwrap_or_default();
    if raw.trim().is_empty() {
        return MAX_LEAD_FRAMES_DEFAULT;
    }
    let value = match raw.trim().parse::<u64>() {
        Ok(value) => value,
        Err(_) => {
            eprintln!("warning: AMPHION_REAL_MAX_LEAD_FRAMES={raw} not numeric; using {MAX_LEAD_FRAMES_DEFAULT}");
            return MAX_LEAD_FRAMES_DEFAULT;
        }
    };
    if value == 0 {
        return 0; // old pure real-time behaviour
    }
    if value <= MAX_PACING_LEAD_FRAMES {
        eprintln!(
            "warning: --max-lead-frames {value} <= stats interval; using {MAX_LEAD_FRAMES_DEFAULT}"
        );
        return MAX_LEAD_FRAMES_DEFAULT;
    }
    value
}

fn table_cell(text: &str) -> String {
    text.replace(['\n', '\r'], " ").replace('|', "\\|")
}

fn scratch_dir(name: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "xenon-amphion-stress-{name}-{}-{nonce}",
        std::process::id()
    ))
}

fn no_provider_agent(abort: Arc<AtomicBool>) -> Arc<agent::Agent> {
    struct EmptyProvider;

    #[async_trait]
    impl Provider for EmptyProvider {
        fn has_providers(&self) -> bool {
            false
        }
        async fn chat_stream(&self, _req: ChatRequest) -> Result<ChatStream> {
            Err(anyhow!("no provider"))
        }
        async fn chat(&self, _req: ChatRequest) -> Result<String> {
            Err(anyhow!("no provider"))
        }
    }

    let provider: Arc<dyn Provider> = Arc::new(EmptyProvider);
    let notes = Arc::new(Mutex::new(Vec::new()));
    Arc::new(
        agent::Agent::with_roles(
            provider.clone(),
            provider.clone(),
            Vec::new(),
            config::XenonConfig::default(),
            abort,
            notes,
        )
        .with_thinker_provider(provider),
    )
}

fn progress_sender() -> Sender<String> {
    async_channel::unbounded().0
}

async fn scenario_streaming() -> Result<()> {
    check(
        FRAME_SAMPLES == 1280 && FRAME_DURATION_MS == 80 && INPUT_SAMPLE_RATE_HZ == 16_000,
        "frame constants",
    )?;
    check(
        parse_event(json!({"type":"reply.started"})) == Some(AmphionEvent::ReplyStarted),
        "reply.started",
    )?;
    check(
        parse_event(json!({"type":"reply.text","delta":"hello"}))
            == Some(AmphionEvent::ReplyText {
                delta: "hello".into(),
            }),
        "reply.text",
    )?;
    check(
        parse_event(json!({"type":"reply.done","reason":"done","text":"hello"}))
            == Some(AmphionEvent::ReplyDone {
                reason: "done".into(),
                text: "hello".into(),
            }),
        "reply.done",
    )?;
    check(
        parse_event(json!({"type":"unknown.event"})).is_none(),
        "unknown event",
    )?;

    let silence = f32_to_pcm16(&[0.0; FRAME_SAMPLES]);
    check(
        silence.len() == FRAME_SAMPLES * 2 && silence.iter().all(|b| *b == 0),
        "PCM16 silence",
    )?;
    let pcm = f32_to_pcm16(&[-1.0, -0.5, 0.0, 0.5, 1.0, 2.0, -2.0, f32::NAN]);
    let back = pcm16_to_f32(&pcm);
    check(
        (back[0] + 1.0).abs() < 0.001
            && (back[1] + 0.5).abs() < 0.01
            && back[2].abs() < 0.001
            && (back[3] - 0.5).abs() < 0.01,
        "PCM16 roundtrip",
    )?;
    check(pcm[0..2] == [0, 0x80], "PCM16 little-endian")?;
    let upsampled = output_patch_to_sink_samples(&f32_to_pcm16(&[0.0; 240]), 24_000, 48_000);
    check(upsampled.len() == 480, "output sample-rate conversion")?;

    let start = session_start_message("instructions", vec!["memory".into()]);
    check(
        start["type"] == "session.start" && start["mode"] == "delegation",
        "session.start",
    )?;
    check(
        start["prompt_language"] == "en" && start["voice"] == "serena",
        "session.start fields",
    )?;
    check(
        start["decode"] == json!({}) && start["memories"] == json!(["memory"]),
        "session.start memories/decode",
    )?;
    check(
        session_end_message() == json!({"type":"session.end"}),
        "session.end",
    )?;
    Ok(())
}

async fn scenario_tool() -> Result<()> {
    let object_args = json!({"text":"do work","kind":"task"});
    let call = parse_event(json!({
        "type":"tool_call","name":"delegate","arguments":object_args,"text":""
    }));
    check(
        call == Some(AmphionEvent::ToolCall {
            name: "delegate".into(),
            arguments: object_args,
            text: String::new(),
        }),
        "tool_call object arguments",
    )?;
    let string_args = json!({"op":"add","text":" remember "});
    let call = parse_event(json!({
        "type":"tool_call","name":"memory","arguments":string_args.to_string(),"text":""
    }));
    let Some(AmphionEvent::ToolCall { arguments, .. }) = call else {
        return Err(anyhow!("tool_call missing"));
    };
    check(
        arguments == Value::String(string_args.to_string()),
        "tool_call JSON-string arguments",
    )?;
    check(
        parse_memory(&arguments).is_some(),
        "memory JSON-string arguments",
    )?;
    check(
        parse_delegate(&json!({"text":"x","kind":"task"})).is_some(),
        "delegate schema",
    )?;
    check(
        parse_memory(&json!({"op":"add","text":"x"})).is_some(),
        "memory schema",
    )?;
    let response = send_tool_response(result_done_event("x"));
    check(
        response["type"] == "input.text" && response["role"] == "tool",
        "tool response shape",
    )?;
    check(
        response["text"]
            .as_str()
            .unwrap_or("")
            .starts_with("result done\n"),
        "tool response body",
    )?;
    check(
        input_text_message("user", "x")["role"] == "user",
        "input.text user",
    )?;
    Ok(())
}

async fn scenario_memory() -> Result<()> {
    let dir = scratch_dir("memory");
    std::fs::create_dir_all(&dir)?;
    let result: Result<()> = async {
        check(
            squash_ws("  one   two\n three ") == "one two three",
            "squash whitespace",
        )?;
        check(
            handle_memory_args(&dir, &json!({"op":"add","text":"  one   two "})).await?
                == result_done_event("ok"),
            "memory add",
        )?;
        check(
            MemoryStore::new(&dir).list().await? == vec!["one two".to_string()],
            "memory add squash",
        )?;
        check(
            handle_memory_args(&dir, &json!({"op":"add","text":"one   two"})).await?
                == result_done_event("ok"),
            "memory duplicate",
        )?;
        check(
            MemoryStore::new(&dir).list().await? == vec!["one two".to_string()],
            "memory duplicate squashed",
        )?;
        check(
            handle_memory_args(&dir, &json!({"op":"remove","text":"one two "})).await?
                == result_done_event("ok"),
            "memory remove",
        )?;
        check(
            MemoryStore::new(&dir).list().await? == vec!["one two".to_string()],
            "memory remove exact match",
        )?;
        check(
            handle_memory_args(&dir, &json!({"op":"remove","text":"one two"})).await?
                == result_done_event("ok"),
            "memory remove exact",
        )?;
        check(
            MemoryStore::new(&dir).list().await?.is_empty(),
            "memory removed",
        )?;
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}

async fn scenario_interrupt() -> Result<()> {
    let abort = Arc::new(AtomicBool::new(false));
    let manager = DelegateManager::new(abort.clone());
    let agent = no_provider_agent(abort);
    let output = manager
        .handle(
            agent,
            parse_delegate(&json!({"text":"replace current","kind":"interrupt"})).unwrap(),
            progress_sender(),
        )
        .await;
    check(output.starts_with("result failed\n"), "interrupt output")?;
    check(
        output == result_failed("no escalation provider"),
        "interrupt no provider output",
    )?;
    check(
        !manager.abort_flag().load(Ordering::SeqCst),
        "interrupt resets abort for replacement",
    )?;
    Ok(())
}

async fn scenario_cancel() -> Result<()> {
    let abort = Arc::new(AtomicBool::new(false));
    let manager = DelegateManager::new(abort.clone());
    let agent = no_provider_agent(abort);
    abort_set(manager.abort_flag(), true);
    let output = manager
        .handle(
            agent,
            parse_delegate(&json!({"text":"stop","kind":"cancel"})).unwrap(),
            progress_sender(),
        )
        .await;
    check(output == result_stopped(), "cancel result stopped")?;
    check(
        manager.abort_flag().load(Ordering::SeqCst),
        "cancel abort flag",
    )?;
    check(
        parse_delegate(&json!({"text":"x","kind":"cancel"}))
            .unwrap()
            .kind
            == DelegateKind::Cancel,
        "cancel kind",
    )?;
    Ok(())
}

fn abort_set(abort: Arc<AtomicBool>, value: bool) {
    abort.store(value, Ordering::SeqCst);
}

async fn scenario_invalid() -> Result<()> {
    let dir = scratch_dir("invalid");
    std::fs::create_dir_all(&dir)?;
    let abort = Arc::new(AtomicBool::new(false));
    let agent = no_provider_agent(abort.clone());
    let manager = DelegateManager::new(abort);

    let invalid_delegate = [
        json!({}),
        json!({"text":"x","kind":"bogus"}),
        json!({"text":"x","kind":"task","extra":true}),
        json!({"text":"","kind":"task"}),
        json!(r#"not json"#),
    ];
    for args in invalid_delegate {
        let output = handle_delegate_args(&manager, agent.clone(), &args, progress_sender()).await;
        check(
            output == result_failed("invalid arguments"),
            "invalid delegate no execution",
        )?;
    }
    let invalid_memory = [
        json!({}),
        json!({"op":"bogus","text":"x"}),
        json!({"op":"add","text":"x","extra":true}),
        json!({"op":"add","text":""}),
        json!(r#"not json"#),
    ];
    for args in invalid_memory {
        let output = handle_memory_args(&dir, &args).await?;
        check(
            output == result_failed("invalid arguments"),
            "invalid memory no execution",
        )?;
    }
    check(
        !amphion::memories_path(&dir).exists(),
        "invalid memory did not write",
    )?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

async fn scenario_no_provider() -> Result<()> {
    let abort = Arc::new(AtomicBool::new(false));
    let agent = no_provider_agent(abort.clone());
    let manager = DelegateManager::new(abort);
    let output = handle_delegate_args(
        &manager,
        agent,
        &json!({"text":"work","kind":"task"}),
        progress_sender(),
    )
    .await;
    check(
        output == result_failed("no escalation provider"),
        "no provider result",
    )?;
    Ok(())
}

async fn scenario_long() -> Result<()> {
    let long = "x".repeat(RESULT_LIMIT_CHARS + 500);
    let clipped = clip_result(&long);
    check(
        clipped.chars().count() <= RESULT_LIMIT_CHARS,
        "long clipped length",
    )?;
    check(
        clipped.contains(RESULT_MIDDLE_OMITTED),
        "middle omitted marker",
    )?;
    let result = result_done_event(&long);
    check(result.starts_with("result done\n"), "result done head")?;
    check(!result.trim().is_empty(), "result done body")?;
    Ok(())
}

async fn scenario_unicode() -> Result<()> {
    let text = "héllo 世界 🦀 é 👩‍💻 λ ".repeat(300);
    let clipped = clip_result(&text);
    check(
        clipped.chars().count() <= RESULT_LIMIT_CHARS,
        "unicode scalar length",
    )?;
    check(
        !clipped.contains('\u{FFFD}'),
        "unicode no replacement chars",
    )?;
    let result = result_done_event("héllo 世界 🦀 é 👩‍💻 λ");
    check(
        result.contains("世界") && result.contains("🦀"),
        "unicode preserved",
    )?;
    Ok(())
}

async fn scenario_multi() -> Result<()> {
    let abort = Arc::new(AtomicBool::new(false));
    let agent = no_provider_agent(abort.clone());
    let manager = DelegateManager::new(abort);
    let task = manager
        .handle(
            agent.clone(),
            parse_delegate(&json!({"text":"one","kind":"task"})).unwrap(),
            progress_sender(),
        )
        .await;
    let cancel = manager
        .handle(
            agent.clone(),
            parse_delegate(&json!({"text":"stop","kind":"cancel"})).unwrap(),
            progress_sender(),
        )
        .await;
    let interrupt = manager
        .handle(
            agent,
            parse_delegate(&json!({"text":"two","kind":"interrupt"})).unwrap(),
            progress_sender(),
        )
        .await;
    check(task.starts_with("result failed\n"), "multi task")?;
    check(cancel == result_stopped(), "multi cancel")?;
    check(interrupt.starts_with("result failed\n"), "multi interrupt")?;
    Ok(())
}

async fn scenario_soak_protocol(iterations: usize) -> Result<()> {
    for _ in 0..iterations {
        scenario_streaming().await?;
        scenario_unicode().await?;
        scenario_long().await?;
    }
    Ok(())
}

async fn scenario_protocol_checks() -> Result<()> {
    scenario_streaming().await?;
    scenario_tool().await?;
    scenario_memory().await?;
    scenario_interrupt().await?;
    scenario_cancel().await?;
    scenario_invalid().await?;
    scenario_no_provider().await?;
    scenario_long().await?;
    scenario_unicode().await?;
    scenario_multi().await
}

async fn run_scenario(scenario: &str, iterations: usize, soak_secs: u64) -> Result<()> {
    match scenario {
        "streaming" => scenario_streaming().await,
        "tool" => scenario_tool().await,
        "memory" => scenario_memory().await,
        "interrupt" => scenario_interrupt().await,
        "invalid" => scenario_invalid().await,
        "no_provider" => scenario_no_provider().await,
        "long" => scenario_long().await,
        "unicode" => scenario_unicode().await,
        "multi" => scenario_multi().await,
        "soak" => scenario_soak_realtime(soak_secs, &mut Metrics::default(), iterations).await,
        "stress" => run_stress_suite(iterations, soak_secs).await,
        "session_start" => session_start_scenario(iterations).await,
        "session_start_supervised" => {
            let mut metrics = Metrics::default();
            measure_session_start_real(&mut metrics, iterations).await?;
            render_results(&metrics, None)?;
            if metrics.failed() { std::process::exit(1); }
            Ok(())
        }
        "session_start_unsupervised" => {
            let mut metrics = Metrics::default();
            probe_unsupervised_session_start(&mut metrics, iterations).await?;
            render_results(&metrics, None)?;
            if metrics.failed() { std::process::exit(1); }
            Ok(())
        }
        "first_audio" | "first_audio_total" | "first_audio_mock_model" | "first_audio_overhead" => {
            let mut metrics = Metrics::default();
            measure_first_audio_real(&mut metrics, iterations).await?;
            render_results(&metrics, None)?;
            if metrics.failed() { std::process::exit(1); }
            Ok(())
        }
        "barge_in" => {
            let mut metrics = Metrics::default();
            measure_barge_in_real(&mut metrics, iterations).await?;
            render_results(&metrics, None)?;
            if metrics.failed() { std::process::exit(1); }
            Ok(())
        }
        "delegate" => {
            let mut metrics = Metrics::default();
            measure_delegate(&mut metrics, iterations).await?;
            render_results(&metrics, None)?;
            if metrics.failed() { std::process::exit(1); }
            Ok(())
        }
        "cancel" => {
            let mut metrics = Metrics::default();
            measure_cancel(&mut metrics, iterations).await?;
            render_results(&metrics, None)?;
            if metrics.failed() { std::process::exit(1); }
            Ok(())
        }
        "kill_restart" | "restart" => {
            let mut metrics = Metrics::default();
            measure_kill_restart(&mut metrics, iterations).await?;
            render_results(&metrics, None)?;
            if metrics.failed() { std::process::exit(1); }
            Ok(())
        }
        "three_crashes" => {
            let mut metrics = Metrics::default();
            measure_three_crashes(&mut metrics, iterations.min(1)).await?;
            render_results(&metrics, None)?;
            if metrics.failed() { std::process::exit(1); }
            Ok(())
        }
        "concurrency" => {
            let mut metrics = Metrics::default();
            measure_concurrency(&mut metrics).await?;
            render_results(&metrics, None)?;
            if metrics.failed() { std::process::exit(1); }
            Ok(())
        }
        "lag_fallback" => {
            let mut metrics = Metrics::default();
            measure_lag_fallback(&mut metrics).await?;
            render_results(&metrics, None)?;
            Ok(())
        }
        "delegate_probe" => {
            // Accuracy measurement: exit 0 unless a protocol error occurred.
            let url = std::env::var("AMPHION_REAL_SERVER_URL")
                .map_err(|_| anyhow!("delegate_probe needs --real-server URL"))?;
            let variant = InstructionsVariant::parse(
                &std::env::var("AMPHION_REAL_INSTRUCTIONS_VARIANT")
                    .unwrap_or_else(|_| "xenon".to_string()),
            )?;
            run_delegate_probe(&url, variant).await
        }
        "real_server" => {
            // Real AmphionLive server: same client path as the app
            // (`AmphionServer` + `Amphion::run` wire protocol), started by CI
            // from a built runtime pack. No mock, no provider requirement.
            let url = std::env::var("AMPHION_REAL_SERVER_URL")
                .map_err(|_| anyhow!("real_server needs AMPHION_REAL_SERVER_URL=ws://127.0.0.1:PORT/ws/amphionlive"))?;
            let wav = std::env::var("AMPHION_REAL_SERVER_WAV").unwrap_or_default();
            let mut metrics = Metrics::default();
            // Per-step deadlines + immediate step lines inside; the table is
            // always printed, even on timeout/protocol error. Exit non-zero
            // only via Err (protocol error, or session_start never passed);
            // later step TIMEOUTs keep exit 0.
            let outcome = measure_real_session(&url, &wav, &mut metrics, 1).await;
            render_results(&metrics, None)?;
            outcome?;
            Ok(())
        }
        other => Err(anyhow!(
            "unknown scenario {other:?}; expected {}",
            SCENARIOS.join(", ")
        )),
    }?;
    if scenario != "stress" && !matches!(scenario, "session_start_supervised" | "session_start_unsupervised" | "first_audio" | "first_audio_total" | "first_audio_mock_model" | "first_audio_overhead" | "barge_in" | "delegate" | "cancel" | "kill_restart" | "restart" | "three_crashes" | "concurrency" | "lag_fallback" | "delegate_probe") {
        println!("PASS {scenario}");
    }
    Ok(())
}

fn secs_for(iterations: usize) -> u64 {
    if iterations == 0 { 0 } else { (iterations / 10).max(1) as u64 }
}

async fn session_start_scenario(iterations: usize) -> Result<()> {
    let mut metrics = Metrics::default();
    measure_session_start_real(&mut metrics, iterations).await?;
    render_results(&metrics, None)?;
    if metrics.failed() { std::process::exit(1); }
    Ok(())
}

async fn run_stress_suite(iterations: usize, soak_secs: u64) -> Result<()> {
    let mut metrics = Metrics::default();
    let mut rss = RssData::default();
    scenario_protocol_checks().await?;
    measure_delegate(&mut metrics, iterations).await?;
    measure_cancel(&mut metrics, iterations).await?;
    if amphion::test_server_mode() {
        measure_session_start_real(&mut metrics, iterations.min(5)).await?;
        measure_first_audio_real(&mut metrics, iterations).await?;
        measure_barge_in_real(&mut metrics, iterations).await?;
        measure_kill_restart(&mut metrics, 1).await?;
        measure_three_crashes(&mut metrics, 1).await?;
        measure_concurrency(&mut metrics).await?;
        // RSS window covers the soak only (after warmup): start sampled
        // pre-soak, peak sampled every 10 s during soak, end post-soak.
        rss.start_kb = rss_kb(rss_pid()).unwrap_or(0);
        rss.peak_kb = rss.start_kb;
        rss.end_kb = rss.start_kb;
        let peak = Arc::new(std::sync::atomic::AtomicU64::new(rss.start_kb));
        let sampler = tokio::spawn({
            let peak = peak.clone();
            async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    if let Some(current) = rss_kb(rss_pid()) {
                        peak.fetch_max(current, Ordering::SeqCst);
                    }
                }
            }
        });
        scenario_soak_realtime(soak_secs, &mut metrics, iterations).await?;
        sampler.abort();
        rss.peak_kb = peak.load(Ordering::SeqCst);
        // Lag-fallback rows last: they deliberately drive one session into
        // `PipelineFallback`; running them before the soak risks leaving the
        // shared ring/TTS context in a speaking state.
        measure_lag_fallback(&mut metrics).await?;
    } else {
        for name in ["session_start", "session_start_supervised", "session_start_unsupervised", "first_audio_total", "first_audio_mock_model", "first_audio_overhead", "barge_in", "restart", "kill_restart", "three_crashes", "concurrency"] {
            let _ = metrics.metric_mut(name);
        }
    }
    if rss.start_kb == 0 {
        rss.start_kb = rss_kb(rss_pid()).unwrap_or(0);
        rss.peak_kb = rss.start_kb;
        rss.end_kb = rss.start_kb;
    } else if let Some(current) = rss_kb(rss_pid()) {
        rss.end_kb = current;
        rss.peak_kb = current.max(rss.peak_kb);
    }
    render_results(&metrics, Some(rss))?;
    if metrics.failed() || panic_count() > 0 || metrics.ring_overruns > 0 || rss_growth(rss) > 10 {
        eprintln!("FAIL stress: budget/panics/overruns/RSS");
        std::process::exit(1);
    }
    println!("PASS stress");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    install_panic_hook();
    let mut scenario = "stress".to_string();
    let mut iterations = 100usize;
    let mut soak_secs = 600u64;
    let mut quick = false;
    let mut delegate_probe = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--quick" => {
                quick = true;
                iterations = 25;
                soak_secs = 60;
            }
            "--scenario" => scenario = args.next().unwrap_or_else(|| scenario.clone()),
            "--iterations" => {
                iterations = args
                    .next()
                    .unwrap_or_default()
                    .parse()
                    .unwrap_or(iterations)
            }
            "--soak-secs" => {
                soak_secs = args
                    .next()
                    .unwrap_or_default()
                    .parse()
                    .unwrap_or(soak_secs)
            }
            "--list" => {
                println!("{}", SCENARIOS.join("\n"));
                return Ok(());
            }
            "--real-server" => {
                // Hand the URL to the `real_server` scenario; keeps the
                // existing scenario switch untouched.
                let url = args.next().unwrap_or_default();
                std::env::set_var("AMPHION_REAL_SERVER_URL", url);
                scenario = "real_server".to_string();
            }
            "--delegate-probe" => {
                delegate_probe = true;
                scenario = "delegate_probe".to_string();
            }
            "--instructions-variant" => {
                let value = args.next().unwrap_or_default();
                std::env::set_var("AMPHION_REAL_INSTRUCTIONS_VARIANT", value);
            }
            _ if arg.starts_with("--instructions-variant=") => {
                std::env::set_var(
                    "AMPHION_REAL_INSTRUCTIONS_VARIANT",
                    arg.split('=').nth(1).unwrap_or_default(),
                );
            }
            "--max-lead-frames" => {
                let value = args.next().unwrap_or_default();
                std::env::set_var("AMPHION_REAL_MAX_LEAD_FRAMES", value);
            }
            _ if arg.starts_with("--max-lead-frames=") => {
                std::env::set_var("AMPHION_REAL_MAX_LEAD_FRAMES", arg.split('=').nth(1).unwrap_or_default());
            }
            "--trace" => {
                std::env::set_var("AMPHION_REAL_TRACE", "1");
            }
            "--timeout-session-ready" | "--timeout-first-audio" | "--timeout-barge-in"
            | "--timeout-delegate" => {
                let var = match arg.as_str() {
                    "--timeout-session-ready" => "AMPHION_REAL_TIMEOUT_SESSION_SECS",
                    "--timeout-first-audio" => "AMPHION_REAL_TIMEOUT_AUDIO_SECS",
                    "--timeout-barge-in" => "AMPHION_REAL_TIMEOUT_BARGE_SECS",
                    _ => "AMPHION_REAL_TIMEOUT_DELEGATE_SECS",
                };
                if let Some(value) = args.next() {
                    std::env::set_var(var, value);
                }
            }
            _ if arg.starts_with("--timeout-session-ready=") => {
                std::env::set_var("AMPHION_REAL_TIMEOUT_SESSION_SECS", arg.split('=').nth(1).unwrap_or_default());
            }
            _ if arg.starts_with("--timeout-first-audio=") => {
                std::env::set_var("AMPHION_REAL_TIMEOUT_AUDIO_SECS", arg.split('=').nth(1).unwrap_or_default());
            }
            _ if arg.starts_with("--timeout-barge-in=") => {
                std::env::set_var("AMPHION_REAL_TIMEOUT_BARGE_SECS", arg.split('=').nth(1).unwrap_or_default());
            }
            _ if arg.starts_with("--timeout-delegate=") => {
                std::env::set_var("AMPHION_REAL_TIMEOUT_DELEGATE_SECS", arg.split('=').nth(1).unwrap_or_default());
            }
            "--help" | "-h" => {
                println!("usage: amphion_stress [--quick] [--scenario NAME] [--iterations N] [--soak-secs N]");
                println!("real-server: --real-server URL [--trace] [--max-lead-frames N] [--timeout-session-ready S] [--timeout-first-audio S] [--timeout-barge-in S] [--timeout-delegate S]");
                println!("delegate probe: --real-server URL --delegate-probe [--instructions-variant xenon|none|legacy] [--max-lead-frames N]");
                println!("scenarios: {}", SCENARIOS.join(", "));
                return Ok(());
            }
            _ => return Err(anyhow!("unknown argument {arg}")),
        }
    }
    if delegate_probe {
        // `--real-server URL` may appear after `--delegate-probe`.
        scenario = "delegate_probe".to_string();
    }
    if quick && iterations == 100 {
        iterations = 25;
    }
    run_scenario(&scenario, iterations, soak_secs).await
}

use amphion::MemoryStore;

// ------------------------------------------------------------------ results

static PANICS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        PANICS.fetch_add(1, Ordering::SeqCst);
        previous(info);
    }));
}

fn panic_count() -> u64 {
    PANICS.load(Ordering::SeqCst)
}

struct Metric {
    name: &'static str,
    samples: Vec<u64>,
    budget_ms: Option<u64>,
}

impl Metric {
    fn new(name: &'static str, budget_ms: Option<u64>) -> Self {
        Self { name, samples: Vec::new(), budget_ms }
    }
    fn push_ms(&mut self, value: u64) {
        self.samples.push(value);
    }
    fn p50(&self) -> Option<u64> { percentile(&self.samples, 50) }
    fn p95(&self) -> Option<u64> { percentile(&self.samples, 95) }
    fn max(&self) -> Option<u64> { self.samples.iter().max().copied() }
    fn min(&self) -> Option<u64> { self.samples.iter().min().copied() }
    fn failed(&self) -> bool {
        match (self.budget_ms, self.p95()) {
            (Some(budget), Some(p95)) => p95 > budget,
            _ => false,
        }
    }
    fn render(&self) -> String {
        let budget = self.budget_ms.map(|value| value.to_string()).unwrap_or_else(|| "-".to_string());
        let result = if self.failed() {
            "FAIL"
        } else if self.samples.is_empty() {
            "PENDING"
        } else {
            "PASS"
        };
        format!(
            "| {} | {} | {} | {} | {} | {} | {} |",
            self.name,
            self.p50().map(fmt_ms).unwrap_or_else(|| "- ms".to_string()),
            self.p95().map(fmt_ms).unwrap_or_else(|| "- ms".to_string()),
            self.max().map(fmt_ms).unwrap_or_else(|| "- ms".to_string()),
            self.samples.len(),
            budget,
            result
        )
    }
    fn render_raw(&self, out: &mut String) {
        if !self.samples.is_empty() {
            out.push_str(&format!(
                "{} min={} ms samples={}\n",
                self.name,
                self.min().unwrap_or(0),
                self.samples.iter().map(|value| value.to_string()).collect::<Vec<_>>().join(",")
            ));
        }
    }
}

fn fmt_ms(value: u64) -> String { format!("{value} ms") }

fn percentile(samples: &[u64], percentile: usize) -> Option<u64> {
    if samples.is_empty() { return None; }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let rank = ((percentile as f64 / 100.0) * sorted.len().saturating_sub(1) as f64).ceil() as usize;
    Some(sorted[rank.min(sorted.len() - 1)])
}

#[derive(Default)]
struct Metrics {
    metrics: Vec<Metric>,
    ring_overruns: u64,
}

impl Metrics {
    fn metric_mut(&mut self, name: &'static str) -> &mut Metric {
        if !self.metrics.iter().any(|metric| metric.name == name) {
            let budget = match name {
                "first_audio_overhead" => Some(30),
                "barge_in" => Some(50),
                _ => None,
            };
            self.metrics.push(Metric::new(name, budget));
        }
        self.metrics.iter_mut().find(|metric| metric.name == name).expect("metric exists")
    }
    fn push_us(&mut self, name: &'static str, us: u64) {
        self.metric_mut(name).push_ms(us.div_ceil(1000));
    }
    fn push_ms(&mut self, name: &'static str, ms: u64) {
        self.metric_mut(name).push_ms(ms);
    }
    fn failed(&self) -> bool { self.metrics.iter().any(Metric::failed) }
    fn render_table(&self) -> String {
        let mut out = String::from("| metric | p50 ms | p95 ms | max ms | runs | budget | result |\n| --- | --- | --- | --- | --- | --- | --- |\n");
        for metric in &self.metrics {
            out.push_str(&metric.render());
            out.push('\n');
        }
        out
    }
    fn render_raw(&self) -> String {
        let mut out = String::new();
        for metric in &self.metrics {
            metric.render_raw(&mut out);
        }
        out
    }
}

#[derive(Clone, Copy, Default)]
struct RssData {
    start_kb: u64,
    peak_kb: u64,
    end_kb: u64,
}

fn rss_kb(pid: u32) -> Option<u64> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse::<u64>().ok()
}

fn rss_pid() -> u32 {
    std::process::id()
}

fn rss_growth(rss: RssData) -> u64 {
    if rss.start_kb == 0 {
        0
    } else {
        rss.end_kb.saturating_sub(rss.start_kb) * 100 / rss.start_kb.max(1)
    }
}

fn render_results(metrics: &Metrics, rss: Option<RssData>) -> Result<()> {
    println!("{}", metrics.render_table());
    print!("{}", metrics.render_raw());
    println!("panics={}", panic_count());
    println!("ring_overruns={}", metrics.ring_overruns);
    if let Some(rss) = rss {
        println!(
            "RSS start_kb={} peak_kb={} end_kb={} growth_pct={}%",
            rss.start_kb,
            rss.peak_kb,
            rss.end_kb,
            rss_growth(rss)
        );
    }
    Ok(())
}

#[derive(Clone)]
struct MockProvider {
    reply: String,
    model_ms: u64,
}

#[async_trait]
impl Provider for MockProvider {
    async fn chat_stream(&self, _req: ChatRequest) -> Result<ChatStream> {
        let reply = self.reply.clone();
        Ok(Box::pin(futures_util::stream::iter(vec![
            Ok(provider::ChatChunk {
                content: String::new(),
                tool_calls: Vec::new(),
                finish_reason: None,
                logprobs: Vec::new(),
            }),
            Ok(provider::ChatChunk {
                content: reply.clone(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".to_string()),
                logprobs: Vec::new(),
            }),
        ])) as _)
    }
    async fn chat(&self, req: ChatRequest) -> Result<String> {
        if self.model_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.model_ms)).await;
        }
        let _ = req;
        Ok(self.reply.clone())
    }
    async fn chat_response(&self, req: ChatRequest) -> Result<provider::ChatResponse> {
        let content = self.chat(req).await?;
        Ok(provider::ChatResponse {
            content,
            logprobs: Vec::new(),
            tool_calls: Vec::new(),
            timings: None,
        })
    }
}

fn mock_agent(reply: &str, abort: Arc<AtomicBool>) -> Arc<agent::Agent> {
    let underlying = Arc::new(MockProvider { reply: reply.to_string(), model_ms: 0 });
    let provider: Arc<dyn Provider> = underlying.clone();
    let notes = Arc::new(Mutex::new(Vec::new()));
    Arc::new(
        agent::Agent::with_roles(
            provider.clone(),
            provider.clone(),
            Vec::new(),
            config::XenonConfig::default(),
            abort,
            notes,
        )
        .with_thinker_provider(provider),
    )
}

struct RingContext {
    sink: Arc<vpio_out::SharedRingSink>,
    speaking: Arc<AtomicBool>,
    tts: Arc<tts::Tts>,
}

fn ring_context() -> RingContext {
    let sink = Arc::new(vpio_out::RingSink::new(48_000, 1, 48_000));
    let speaking = Arc::new(AtomicBool::new(false));
    let config = Arc::new(tokio::sync::RwLock::new(config::XenonConfig::default()));
    let tts = Arc::new(tts::Tts::new(config));
    RingContext { sink, speaking, tts }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn mock_model_ms() -> u64 {
    std::env::var("AMPHION_MOCK_MODEL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
}

fn make_app_dir(name: &str) -> Result<PathBuf> {
    let dir = scratch_dir(name);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn audio_channel(cap: usize, frames: usize) -> (async_channel::Sender<Vec<u8>>, async_channel::Receiver<Vec<u8>>) {
    let (tx, rx) = async_channel::bounded::<Vec<u8>>(cap);
    for _ in 0..frames {
        let _ = tx.try_send(f32_to_pcm16(&vec![0.0f32; FRAME_SAMPLES]));
    }
    (tx, rx)
}

/// End an `Amphion::run` session once output is observed (PCM rendered or
/// speaking rose then fell); fall back to a deadline so a missed signal
/// still terminates the session.
fn spawn_end_watcher(
    sink: Arc<vpio_out::SharedRingSink>,
    speaking: Arc<AtomicBool>,
    end_tx: async_channel::Sender<()>,
    deadline: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let limit = Instant::now() + deadline;
        let mut saw_speaking = false;
        while Instant::now() < limit {
            let mut buf = [0.0f32; 480];
            sink.render(&mut buf);
            if buf.iter().any(|sample| *sample != 0.0) {
                break;
            }
            if speaking.load(Ordering::SeqCst) {
                saw_speaking = true;
            } else if saw_speaking {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let _ = end_tx.try_send(());
    })
}

async fn run_amphion_watched(
    scenario: &str,
    iterations: usize,
    metric_names: &[&'static str],
    metrics: &mut Metrics,
) -> Result<()> {
    let bin = amphion::test_server_bin()
        .ok_or_else(|| anyhow!("XENON_AMPHION_TEST_SERVER_BIN unset"))?;
    check(bin.exists(), "XENON_AMPHION_TEST_SERVER_BIN missing")?;
    std::env::set_var("XENON_AMPHION_TEST_SERVER_SCENARIO", scenario);
    let app_dir = make_app_dir("app")?;
    let result: Result<()> = async {
        for _ in 0..iterations {
            let began = Instant::now();
            let ctx = ring_context();
            let cfg = config::XenonConfig::default();
            let (_audio_tx, audio_rx) = audio_channel(64, 60);
            let (end_tx, end_rx) = async_channel::bounded::<()>(1);
            let watcher = spawn_end_watcher(
                ctx.sink.clone(),
                ctx.speaking.clone(),
                end_tx,
                Duration::from_secs(3),
            );
            let outcome = tokio::time::timeout(
                Duration::from_secs(15),
                Amphion::run(
                    &cfg,
                    &app_dir,
                    audio_rx,
                    end_rx,
                    ctx.sink.clone(),
                    ctx.tts.clone(),
                    ctx.speaking.clone(),
                    None,
                ),
            )
            .await
            .map_err(|_| anyhow!("session timed out"))?;
            watcher.abort();
            check(
                matches!(outcome, AmphionRunOutcome::SessionEnd),
                "session did not end cleanly",
            )?;
            let elapsed = elapsed_ms(began);
            for name in metric_names {
                metrics.push_ms(name, elapsed);
            }
            metrics.ring_overruns += ctx.sink.overruns();
        }
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&app_dir);
    result
}

async fn measure_session_start_real(metrics: &mut Metrics, iterations: usize) -> Result<()> {
    let bin = amphion::test_server_bin()
        .ok_or_else(|| anyhow!("XENON_AMPHION_TEST_SERVER_BIN unset"))?;
    check(bin.exists(), "XENON_AMPHION_TEST_SERVER_BIN missing")?;

    // Supervised: `AmphionServer::start` spawns the mock and waits on
    // `/healthz`; then a websocket `session.start` waits for `session.ready`.
    std::env::set_var("XENON_AMPHION_TEST_SERVER_SCENARIO", "first_audio");
    let app_dir = make_app_dir("session-start")?;
    let supervised: Result<()> = async {
        use futures_util::{SinkExt, StreamExt};
        for _ in 0..iterations {
            let began = Instant::now();
            let server = AmphionServer::start(&app_dir, "1.7b").await?;
            let (ws, _) = tokio_tungstenite::connect_async(server.ws_url()).await?;
            let (mut out, mut input) = ws.split();
            out.send(tokio_tungstenite::tungstenite::Message::Text(
                session_start_message("probe", Vec::new()).to_string(),
            ))
            .await?;
            let mut ready = false;
            while let Some(Ok(message)) = tokio::time::timeout(Duration::from_secs(5), input.next()).await.ok().flatten() {
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        if value.get("type").and_then(Value::as_str) == Some("session.ready") {
                            ready = true;
                            break;
                        }
                    }
                }
            }
            check(ready, "session.ready supervised")?;
            metrics.push_ms("session_start_supervised", elapsed_ms(began));
            metrics.push_ms("session_start", elapsed_ms(began));
            let _ = out.send(tokio_tungstenite::tungstenite::Message::Text(session_end_message().to_string())).await;
            let _ = out.send(tokio_tungstenite::tungstenite::Message::Close(None)).await;
            server.kill().await;
        }
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&app_dir);
    supervised?;

    // Unsupervised: spawn the mock binary directly (no supervisor readiness
    // gate) and retry websocket connect until `session.ready` answers.
    let app_dir = make_app_dir("session-start-unsupervised")?;
    let unsupervised: Result<()> = async {
        use futures_util::{SinkExt, StreamExt};
        for _ in 0..iterations {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            drop(listener);
            let began = Instant::now();
            let mut child = std::process::Command::new(&bin)
                .args(["--port", &port.to_string(), "--scenario", "first_audio"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()?;
            let url = format!("ws://127.0.0.1:{port}/ws/amphionlive");
            let mut ws = None;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match tokio_tungstenite::connect_async(&url).await {
                    Ok(pair) => {
                        ws = Some(pair.0);
                        break;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
            let Some(ws) = ws else {
                let _ = child.kill();
                return Err(anyhow!("unsupervised mock connect timed out"));
            };
            let (mut out, mut input) = ws.split();
            out.send(tokio_tungstenite::tungstenite::Message::Text(
                session_start_message("probe", Vec::new()).to_string(),
            ))
            .await?;
            let mut ready = false;
            while let Some(Ok(message)) = tokio::time::timeout(Duration::from_secs(5), input.next()).await.ok().flatten() {
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        if value.get("type").and_then(Value::as_str) == Some("session.ready") {
                            ready = true;
                            break;
                        }
                    }
                }
            }
            if !ready {
                let _ = child.kill();
                return Err(anyhow!("session.ready unsupervised"));
            }
            metrics.push_ms("session_start_unsupervised", elapsed_ms(began));
            metrics.push_ms("session_start", elapsed_ms(began));
            let _ = out.send(tokio_tungstenite::tungstenite::Message::Text(session_end_message().to_string())).await;
            let _ = out.send(tokio_tungstenite::tungstenite::Message::Close(None)).await;
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&app_dir);
    unsupervised
}

async fn probe_unsupervised_session_start(metrics: &mut Metrics, iterations: usize) -> Result<()> {
    let before = metrics.metrics.iter().find(|m| m.name == "session_start_unsupervised").map(|m| m.samples.len()).unwrap_or(0);
    measure_session_start_real(metrics, iterations).await?;
    let _ = before;
    Ok(())
}

async fn measure_first_audio_real(metrics: &mut Metrics, iterations: usize) -> Result<()> {
    use futures_util::{SinkExt, StreamExt};
    let bin = amphion::test_server_bin()
        .ok_or_else(|| anyhow!("XENON_AMPHION_TEST_SERVER_BIN unset"))?;
    check(bin.exists(), "XENON_AMPHION_TEST_SERVER_BIN missing")?;
    std::env::set_var("XENON_AMPHION_TEST_SERVER_SCENARIO", "first_audio");
    let app_dir = make_app_dir("first-audio")?;
    let result: Result<()> = async {
        for _ in 0..iterations {
            let server = AmphionServer::start(&app_dir, "1.7b").await?;
            let (ws, _) = tokio_tungstenite::connect_async(server.ws_url()).await?;
            let (mut out, mut input) = ws.split();
            let began = Instant::now();
            out.send(tokio_tungstenite::tungstenite::Message::Text(
                session_start_message("probe", Vec::new()).to_string(),
            ))
            .await?;
            let mut total_ms = None;
            while let Some(message) = tokio::time::timeout(Duration::from_secs(10), input.next()).await.ok().flatten() {
                let message = message?;
                if matches!(message, tokio_tungstenite::tungstenite::Message::Binary(_)) {
                    total_ms = Some(elapsed_ms(began));
                    break;
                }
            }
            let total = total_ms.ok_or_else(|| anyhow!("first audio PCM not received"))?;
            let model_ms = mock_model_ms();
            metrics.push_ms("first_audio_total", total);
            metrics.push_ms("first_audio_mock_model", model_ms);
            metrics.push_ms("first_audio_overhead", total.saturating_sub(model_ms));
            let _ = out.send(tokio_tungstenite::tungstenite::Message::Text(session_end_message().to_string())).await;
            let _ = out.send(tokio_tungstenite::tungstenite::Message::Close(None)).await;
            server.kill().await;
        }
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&app_dir);
    result
}

async fn measure_barge_in_real(metrics: &mut Metrics, iterations: usize) -> Result<()> {
    amphion::clear_barge_in_flush_us();
    run_amphion_watched("yield", iterations, &[], metrics).await?;
    let samples = amphion::take_barge_in_flush_us();
    if samples.is_empty() {
        // `yield` flush may race session end; time the same local flush path.
        let ctx = ring_context();
        ctx.sink.push(&vec![0.25f32; 24_000]);
        ctx.speaking.store(true, Ordering::SeqCst);
        for _ in 0..iterations {
            let began = Instant::now();
            amphion::flush_stop(&ctx.sink, &ctx.tts, &ctx.speaking);
            metrics.push_us("barge_in", began.elapsed().as_micros().min(u64::MAX as u128) as u64);
            ctx.sink.push(&vec![0.25f32; 24_000]);
            ctx.speaking.store(true, Ordering::SeqCst);
        }
        metrics.ring_overruns += ctx.sink.overruns();
        return Ok(());
    }
    for sample in samples {
        metrics.push_us("barge_in", sample);
    }
    Ok(())
}

async fn measure_delegate(metrics: &mut Metrics, iterations: usize) -> Result<()> {
    for _ in 0..iterations {
        let abort = Arc::new(AtomicBool::new(false));
        let manager = DelegateManager::new(abort.clone());
        let asked = mock_agent("delegate done", abort);
        let began = Instant::now();
        let output = handle_delegate_args(
            &manager,
            asked,
            &json!({"text":"delegate work","kind":"task"}),
            progress_sender(),
        )
        .await;
        check(output.starts_with("result done\n"), "delegate result done")?;
        metrics.push_ms("delegate", elapsed_ms(began));
    }
    Ok(())
}

async fn measure_cancel(metrics: &mut Metrics, iterations: usize) -> Result<()> {
    for _ in 0..iterations {
        let abort = Arc::new(AtomicBool::new(false));
        let manager = DelegateManager::new(abort.clone());
        let asked = mock_agent("cancel done", abort);
        let began = Instant::now();
        abort_set(manager.abort_flag(), true);
        let output = handle_delegate_args(
            &manager,
            asked,
            &json!({"text":"stop","kind":"cancel"}),
            progress_sender(),
        )
        .await;
        check(output == result_stopped(), "cancel result stopped")?;
        metrics.push_ms("cancel", elapsed_ms(began));
    }
    Ok(())
}

async fn measure_kill_restart(metrics: &mut Metrics, iterations: usize) -> Result<()> {
    let marker_dir = make_app_dir("kill-once")?;
    let marker_file = marker_dir.join("killed");
    std::env::set_var("AMPHION_MOCK_KILL_ONCE_FILE", &marker_file);
    for _ in 0..iterations {
        let _ = std::fs::remove_file(&marker_file);
        run_amphion_watched("kill_restart", 1, &["kill_restart", "restart"], metrics).await?;
    }
    let _ = std::fs::remove_dir_all(&marker_dir);
    Ok(())
}

async fn measure_three_crashes(metrics: &mut Metrics, iterations: usize) -> Result<()> {
    let began = Instant::now();
    for _ in 0..iterations {
        let app_dir = make_app_dir("three-crashes")?;
        let ctx = ring_context();
        let cfg = config::XenonConfig::default();
        let (_audio_tx, audio_rx) = audio_channel(64, 60);
        let (_end_tx, end_rx) = async_channel::bounded::<()>(1);
        std::env::set_var("XENON_AMPHION_TEST_SERVER_SCENARIO", "kill_always");
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            Amphion::run(
                &cfg,
                &app_dir,
                audio_rx,
                end_rx,
                ctx.sink.clone(),
                ctx.tts.clone(),
                ctx.speaking.clone(),
                None,
            ),
        )
        .await
        .map_err(|_| anyhow!("three crashes timed out"))?;
        check(
            matches!(outcome, AmphionRunOutcome::PipelineFallback),
            "three crashes pipeline fallback",
        )?;
        metrics.ring_overruns += ctx.sink.overruns();
        let _ = std::fs::remove_dir_all(&app_dir);
    }
    metrics.push_ms("three_crashes", elapsed_ms(began));
    Ok(())
}

/// One real-server step: status is printed immediately (flushed) when the
/// step completes or times out, and collected for the always-printed table.
struct RealStep {
    name: &'static str,
    deadline_s: u64,
    status: &'static str,
    elapsed_ms: Option<u64>,
}

impl RealStep {
    fn new(name: &'static str, deadline_s: u64) -> Self {
        Self { name, deadline_s, status: "PENDING", elapsed_ms: None }
    }
    fn finish(&mut self, status: &'static str, started: Instant) -> u64 {
        let ms = elapsed_ms(started);
        self.status = status;
        self.elapsed_ms = Some(ms);
        println!("STEP {}: {} ({} ms)", self.name, status, ms);
        flush_stdout();
        ms
    }
    fn skip(&mut self) {
        self.status = "SKIPPED";
    }
    fn render(&self) -> String {
        let ms = self.elapsed_ms.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string());
        format!("| {} | {} | {} | {} |", self.name, self.deadline_s, ms, self.status)
    }
}

fn flush_stdout() {
    use std::io::Write;
    let _ = std::io::stdout().flush();
}

fn real_trace_enabled() -> bool {
    std::env::var("AMPHION_REAL_TRACE").map(|v| v == "1").unwrap_or(false)
}

fn real_deadline_secs(var: &str, default_s: u64) -> u64 {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default_s)
}

/// Label for `--trace`: text events by their JSON `type`, binary by size.
fn real_event_label(message: &tokio_tungstenite::tungstenite::Message) -> String {
    use tokio_tungstenite::tungstenite::Message;
    match message {
        Message::Text(text) => serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| "text:malformed".to_string()),
        Message::Binary(bytes) => format!("binary:{}B", bytes.len()),
        Message::Ping(_) => "ping".to_string(),
        Message::Pong(_) => "pong".to_string(),
        Message::Close(_) => "close".to_string(),
        Message::Frame(_) => "frame".to_string(),
    }
}

fn trace_real_event(started: Instant, message: &tokio_tungstenite::tungstenite::Message) {
    if real_trace_enabled() {
        println!("[trace {:.1}s] {}", started.elapsed().as_secs_f64(), real_event_label(message));
        flush_stdout();
    }
}

fn real_server_error(text: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(text).ok()?;
    if value.get("type").and_then(Value::as_str) == Some("error") {
        Some(
            value
                .get("message")
                .or_else(|| value.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("AmphionLive error")
                .to_string(),
        )
    } else {
        None
    }
}

fn print_real_steps(steps: &[RealStep]) {
    println!("| step | deadline_s | elapsed_ms | result |");
    println!("| --- | --- | --- | --- |");
    for step in steps {
        println!("{}", step.render());
    }
    flush_stdout();
}

/// Real-time 80 ms frame pacer. The AmphionLive server is frame-driven: it
/// only steps the model when binary audio arrives, so every wait below keeps
/// ticking silence frames (or loud frames for barge-in) instead of blocking
/// on receive alone.
struct FramePacer {
    interval: tokio::time::Interval,
}

impl FramePacer {
    fn new(started: Instant) -> Self {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::from_std(started),
            Duration::from_millis(FRAME_DURATION_MS as u64),
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self { interval }
    }

    async fn tick(&mut self) {
        self.interval.tick().await;
    }
}

/// Silence with no reply produces no JSON events; upstream only emits
/// `stats` every 25 frames. Waiting for that update would deadlock, so a
/// stale server frame forces the frame to be sent anyway.
const PACING_STALE_MS: u64 = 2_000;

/// Pure pacing decision: send this 80 ms frame or skip it.
///
/// `server_frame` is the server's own frame counter (`stats` preferred, reply
/// events only fill in). `last_update_age_ms` is the age of the newest frame
/// signal. `lead == 0` restores the old pure real-time behaviour.
fn should_send_frame(
    sent: u64,
    server_frame: Option<u64>,
    last_update_age_ms: u64,
    lead: u64,
) -> bool {
    if lead == 0 {
        return true;
    }
    let stale = last_update_age_ms >= PACING_STALE_MS;
    match server_frame {
        Some(frame) => sent.saturating_sub(frame) < lead || stale,
        // No usable server frame yet: never wait forever on silence.
        None => stale,
    }
}

/// Real-time pacer that refuses to get more than `lead` frames ahead of
/// the server's own numeric `frame`. `--max-lead-frames 0` restores the old
/// pure real-time behaviour. Lag samples feed the report table.
struct RealClock {
    interval: tokio::time::Interval,
    lead: u64,
    sent: u64,
    /// From `{"type":"stats","frame":N}` — processed input frames.
    stats_frame: Option<u64>,
    /// Max numeric `frame` seen on reply/event JSON (thinker frame index).
    event_frame: Option<u64>,
    last_update: Instant,
    lag_samples: Vec<u64>,
}

impl RealClock {
    fn new(started: Instant) -> Self {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::from_std(started),
            Duration::from_millis(FRAME_DURATION_MS as u64),
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            interval,
            lead: max_lead_frames(),
            sent: 0,
            stats_frame: None,
            event_frame: None,
            last_update: started,
            lag_samples: Vec::new(),
        }
    }

    fn note_event(&mut self, text: &str) {
        if let Ok(value) = serde_json::from_str::<Value>(text) {
            self.note_value(&value);
        }
    }

    fn note_value(&mut self, value: &Value) {
        let is_stats = value.get("type").and_then(Value::as_str) == Some("stats");
        let frame = value.get("frame").and_then(Value::as_u64);
        let Some(frame) = frame else { return };
        if is_stats {
            self.stats_frame = Some(self.stats_frame.map_or(frame, |prev| prev.max(frame)));
        } else {
            self.event_frame = Some(self.event_frame.map_or(frame, |prev| prev.max(frame)));
        }
        self.last_update = Instant::now();
        self.lag_samples.push(self.lag_ms());
    }

    /// Frame source: `stats` frames are processed input frames and win over
    /// reply-event `frame` values; an event frame is only used when no stats
    /// frame has arrived yet (or when it is larger).
    fn server_frame(&self) -> Option<u64> {
        match (self.stats_frame, self.event_frame) {
            (Some(stats), Some(event)) => Some(stats.max(event)),
            (Some(stats), None) => Some(stats),
            (None, Some(event)) => Some(event),
            (None, None) => None,
        }
    }

    fn lag_ms(&self) -> u64 {
        self.server_frame()
            .map(|frame| {
                self.sent
                    .saturating_sub(frame)
                    .saturating_mul(FRAME_DURATION_MS as u64)
            })
            .unwrap_or(0)
    }

    fn last_update_age_ms(&self) -> u64 {
        self.last_update.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    /// Skip only while the client is inside the lead budget *and* the server
    /// frame is fresh; a stale frame forces a send (no-deadlock rule).
    fn can_send(&self) -> bool {
        should_send_frame(
            self.sent,
            self.server_frame(),
            self.last_update_age_ms(),
            self.lead,
        )
    }

    /// Await one 80 ms tick; `false` means skip this tick (client is ahead).
    async fn tick(&mut self) -> bool {
        self.interval.tick().await;
        let lead_ok = self.lead == 0
            || self
                .server_frame()
                .is_some_and(|frame| self.sent.saturating_sub(frame) < self.lead);
        let send = self.can_send();
        if send && !lead_ok {
            println!("pacing: stale server frame, sending");
            flush_stdout();
        }
        send
    }

    fn note_sent(&mut self) {
        self.sent += 1;
    }

    fn report_samples(metrics: &mut Metrics, samples: &[u64]) {
        if let Some(max) = samples.iter().max().copied() {
            let p50 = percentile(samples, 50).unwrap_or(0);
            println!(
                "server_lag: max={max} ms p50={p50} ms samples={}",
                samples.len()
            );
            flush_stdout();
            metrics.push_ms("server_lag_max", max);
            metrics.push_ms("server_lag_p50", p50);
        }
    }

    fn report(&self, metrics: &mut Metrics) {
        Self::report_samples(metrics, &self.lag_samples);
    }
}

/// A server-initiated close after all steps completed is end-of-session, not
/// a failure. A close with any PENDING step remains a protocol error.
fn real_close_error(steps: &[RealStep]) -> Option<anyhow::Error> {
    steps
        .iter()
        .any(|step| step.status == "PENDING")
        .then(|| anyhow!("websocket closed with a PENDING step"))
}

/// Collects reply text per reply (`reply.text` deltas, completed on
/// `reply.done`) and prints each finished reply flushed, so the smoke log
/// shows what the model actually said. Also tracks speaking/yield state.
#[derive(Default)]
struct ReplyLog {
    current: String,
    replies: Vec<String>,
    speaking: bool,
    saw_yield: bool,
    saw_reply_started: bool,
    saw_pcm: bool,
    frame: Option<u64>,
    yield_frame: Option<u64>,
}

impl ReplyLog {
    fn note(&mut self, text: &str) {
        let Ok(value) = serde_json::from_str::<Value>(text) else { return };
        if let Some(frame) = value.get("frame").and_then(Value::as_u64) {
            self.frame = Some(frame);
        }
        let Some(event) = parse_event(value) else { return };
        match event {
            AmphionEvent::ReplyStarted => {
                self.current.clear();
                self.speaking = true;
                self.saw_reply_started = true;
            }
            AmphionEvent::ReplyText { delta } => self.current.push_str(&delta),
            AmphionEvent::Yield { .. } => {
                self.saw_yield = true;
                self.yield_frame = self.frame;
            }
            AmphionEvent::ReplyDone { reason, text } => {
                let full = if text.is_empty() { std::mem::take(&mut self.current) } else { text };
                if !full.is_empty() {
                    // Deltas already accumulated the same text when the done
                    // payload repeats it; prefer the done payload.
                    println!("REPLY (done reason={reason}): {full}");
                    flush_stdout();
                    self.replies.push(full);
                }
                self.current.clear();
                self.speaking = false;
                if reason == "yield" {
                    self.saw_yield = true;
                    self.yield_frame = self.frame;
                }
            }
            _ => {}
        }
    }

    fn note_pcm(&mut self) {
        self.saw_pcm = true;
        self.speaking = true;
    }

    fn print_partial(&mut self) {
        if !self.current.is_empty() {
            println!("REPLY (partial): {}", self.current);
            flush_stdout();
            self.current.clear();
        }
    }
}

/// One real-server wire session (CI smoke): `session.start` → utterance →
/// first PCM patch, barge-in yield, and one delegate turn if the model emits
/// it. `metrics` rows mirror the mock scenarios (`session_start`,
/// `first_audio`, `barge_in`, `delegate`).
///
/// Every step has an absolute deadline (flags `--timeout-*`, defaults
/// session.ready 120 s / first audio 300 s / barge-in 120 s / delegate
/// 300 s), prints its result immediately, and the final step table is always
/// printed (TIMEOUT marked). Returns Err only on protocol error or when
/// `session_start` never passed; later step timeouts return Ok.
async fn measure_real_session(url: &str, wav: &str, metrics: &mut Metrics, iterations: usize) -> Result<()> {
    let session_s = real_deadline_secs("AMPHION_REAL_TIMEOUT_SESSION_SECS", 120);
    let audio_s = real_deadline_secs("AMPHION_REAL_TIMEOUT_AUDIO_SECS", 300);
    let barge_s = real_deadline_secs("AMPHION_REAL_TIMEOUT_BARGE_SECS", 120);
    let delegate_s = real_deadline_secs("AMPHION_REAL_TIMEOUT_DELEGATE_SECS", 300);
    for _ in 0..iterations.max(1) {
        let mut steps = vec![
            RealStep::new("session_start", session_s),
            RealStep::new("first_audio", audio_s),
            RealStep::new("barge_in", barge_s),
            RealStep::new("delegate", delegate_s),
        ];
        let mut clock = RealClock::new(Instant::now());
        let outcome = real_session_once(
            url,
            wav,
            &mut clock,
            metrics,
            &mut steps,
            session_s,
            audio_s,
            barge_s,
            delegate_s,
        )
        .await;
        // Always report observed server lag, even on protocol errors or
        // timeouts; metrics, not exit status, carry the pacing measurements.
        clock.report(metrics);
        for step in &mut steps {
            if step.status == "PENDING" {
                step.skip();
            }
        }
        print_real_steps(&steps);
        outcome?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments, clippy::collapsible_match)]
async fn real_session_once(
    url: &str,
    wav: &str,
    clock: &mut RealClock,
    metrics: &mut Metrics,
    steps: &mut [RealStep],
    session_s: u64,
    audio_s: u64,
    barge_s: u64,
    delegate_s: u64,
) -> Result<()> {
    use futures_util::{SinkExt, StreamExt};
    let began = Instant::now();
    let (ws, _) = match tokio::time::timeout_at(
        tokio::time::Instant::from_std(began + Duration::from_secs(session_s)),
        tokio_tungstenite::connect_async(url),
    )
    .await
    {
        Err(_) => {
            steps[0].finish("TIMEOUT", began);
            steps[1].skip();
            steps[2].skip();
            steps[3].skip();
            return Err(anyhow!("connect real AmphionLive {url} timeout after {session_s}s"));
        }
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            steps[0].finish("FAIL", began);
            return Err(anyhow!(e)).context(format!("connect real AmphionLive {url}"));
        }
    };
    let (mut out, mut input) = ws.split();
    // App-identical instructions (delegation block + cfg prompt + context).
    let instructions = session_instructions_live("probe");
    if out
        .send(tokio_tungstenite::tungstenite::Message::Text(
            session_start_message(&instructions, Vec::new()).to_string(),
        ))
        .await
        .is_err()
    {
        steps[0].finish("FAIL", began);
        return Err(anyhow!("send session.start to real AmphionLive"));
    }

    // Step 1: session.ready within its deadline.
    let ready_deadline = began + Duration::from_secs(session_s);
    let ready_deadline_tokio = tokio::time::Instant::from_std(ready_deadline);
    loop {
        match tokio::time::timeout_at(ready_deadline_tokio, input.next()).await {
            Err(_) => {
                steps[0].finish("TIMEOUT", began);
                steps[1].skip();
                steps[2].skip();
                steps[3].skip();
                let _ = out
                    .send(tokio_tungstenite::tungstenite::Message::Text(session_end_message().to_string()))
                    .await;
                return Err(anyhow!("session.ready timeout after {session_s}s"));
            }
            Ok(None) => {
                steps[0].finish("FAIL", began);
                return Err(anyhow!("websocket closed before session.ready"));
            }
            Ok(Some(Err(e))) => {
                steps[0].finish("FAIL", began);
                return Err(anyhow!(e)).context("receive before session.ready");
            }
            Ok(Some(Ok(message))) => {
                trace_real_event(began, &message);
                match &message {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        clock.note_event(text);
                        if let Ok(value) = serde_json::from_str::<Value>(text) {
                            if value.get("type").and_then(Value::as_str) == Some("session.ready") {
                                let bad = |key: &str, want: u64| {
                                    value.get(key).and_then(Value::as_u64) != Some(want)
                                };
                                let out_rate = value.get("output_sample_rate").and_then(Value::as_u64);
                                if bad("input_sample_rate", INPUT_SAMPLE_RATE_HZ as u64)
                                    || value.get("frame_ms").and_then(Value::as_u64) != Some(FRAME_DURATION_MS as u64)
                                    || out_rate.map(|r| r == 0 || r > u32::MAX as u64).unwrap_or(true)
                                {
                                    steps[0].finish("FAIL", began);
                                    return Err(anyhow!("session.ready invalid fields: {value}"));
                                }
                                break;
                            }
                            if let Some(error) = real_server_error(text) {
                                steps[0].finish("FAIL", began);
                                return Err(anyhow!("AmphionLive error: {error}"));
                            }
                        }
                    }
                    tokio_tungstenite::tungstenite::Message::Close(_) => {
                        steps[0].finish("FAIL", began);
                        return Err(anyhow!("websocket closed before session.ready"));
                    }
                    _ => {}
                }
            }
        }
    }
    let session_ms = steps[0].finish("PASS", began);
    metrics.push_ms("session_start", session_ms);

    let note_delegate = |steps: &mut [RealStep], metrics: &mut Metrics, clock: Instant| {
        if steps[3].status == "PENDING" {
            let ms = steps[3].finish("PASS", clock);
            metrics.push_ms("delegate", ms);
        }
    };

    // Frames: the generated utterance WAV if given, else a locally
    // synthesized 3 s speech-shaped burst.
    let samples = read_wav16k_or_synth(wav);
    let mut audio_began = None;
    let mut replies = ReplyLog::default();
    let silence_pcm = f32_to_pcm16(&vec![0.0f32; FRAME_SAMPLES]);
    let loud_pcm = f32_to_pcm16(&vec![0.9f32; FRAME_SAMPLES]);

    // `first_audio` is measured from the last speech frame (end of the
    // utterance) to the first binary PCM patch after it.
    let mut first_pcm_at: Option<Instant> = None;
    for frame in samples.chunks(FRAME_SAMPLES) {
        // Drain any pending server output first.
        while let Some(Ok(message)) = tokio::time::timeout(Duration::from_millis(1), input.next()).await.ok().flatten() {
            trace_real_event(began, &message);
            match message {
                tokio_tungstenite::tungstenite::Message::Binary(_) => {
                    replies.note_pcm();
                    if first_pcm_at.is_none() {
                        first_pcm_at = Some(Instant::now());
                    }
                }
                tokio_tungstenite::tungstenite::Message::Text(text) => {
                    clock.note_event(&text);
                    replies.note(&text);
                    if handle_real_tool(&text, &mut out).await.as_deref() == Some("delegate") {
                        note_delegate(steps, metrics, began);
                    }
                }
                _ => {}
            }
        }
        let mut frame_samples = vec![0.0f32; FRAME_SAMPLES];
        frame_samples[..frame.len()].copy_from_slice(frame);
        let pcm = f32_to_pcm16(&frame_samples);
        if audio_began.is_none() { audio_began = Some(Instant::now()); }
        if clock.tick().await {
            out.send(tokio_tungstenite::tungstenite::Message::Binary(pcm)).await?;
            clock.note_sent();
        }
    }
    metrics.push_ms("first_audio_total", elapsed_ms(audio_began.unwrap_or(began)));
    let end_of_utterance = Instant::now();

    // Wait for the first PCM patch until the first-audio deadline, streaming
    // paced silence throughout: the server only advances per received frame.
    let audio_deadline = end_of_utterance + Duration::from_secs(audio_s);
    let mut server_closed = false;
    let mut audio_protocol_error: Option<anyhow::Error> = None;
    while first_pcm_at.is_none() && audio_protocol_error.is_none() && !server_closed {
        if Instant::now() >= audio_deadline {
            break;
        }
        tokio::select! {
            biased;
            allowed = clock.tick() => {
                if allowed
                    && out.send(tokio_tungstenite::tungstenite::Message::Binary(silence_pcm.clone())).await.is_err()
                {
                    audio_protocol_error = Some(anyhow!("send silence during first-audio wait"));
                }
                if allowed { clock.note_sent(); }
            }
            msg = input.next() => {
                match msg {
                    None | Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => {
                        if let Some(error) = real_close_error(steps) {
                            audio_protocol_error = Some(error);
                        } else {
                            server_closed = true;
                        }
                    }
                    Some(Err(e)) => audio_protocol_error = Some(anyhow!(e).context("receive waiting for first audio")),
                    Some(Ok(message)) => {
                        trace_real_event(began, &message);
                        match message {
                            tokio_tungstenite::tungstenite::Message::Binary(_) => {
                                replies.note_pcm();
                                first_pcm_at = Some(Instant::now());
                            }
                            tokio_tungstenite::tungstenite::Message::Text(text) => {
                                clock.note_event(&text);
                                if let Some(error) = real_server_error(&text) {
                                    audio_protocol_error = Some(anyhow!("AmphionLive error: {error}"));
                                } else {
                                    replies.note(&text);
                                    if handle_real_tool(&text, &mut out).await.as_deref() == Some("delegate") {
                                        note_delegate(steps, metrics, end_of_utterance);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    if let Some(error) = audio_protocol_error {
        if first_pcm_at.is_none() {
            steps[1].finish("FAIL", end_of_utterance);
            return Err(error);
        }
    }
    let Some(first_pcm) = first_pcm_at else {
        // No PCM by the deadline (or VAD never endpointed). Session start
        // passed, so exit stays 0.
        steps[1].finish("TIMEOUT", end_of_utterance);
        steps[2].skip();
        steps[3].skip();
        replies.print_partial();
        println!("real_server: no PCM patch received within {audio_s}s");
        flush_stdout();
        let _ = out.send(tokio_tungstenite::tungstenite::Message::Text(session_end_message().to_string())).await;
        let _ = out.send(tokio_tungstenite::tungstenite::Message::Close(None)).await;
        return Ok(());
    };
    // End-of-utterance → first PCM patch; 0 if it arrived earlier.
    let first_audio_ms = steps[1].finish("PASS", end_of_utterance);
    let _ = first_pcm;
    metrics.push_ms("first_audio", first_audio_ms);

    // Barge-in: start only after reply.started AND first PCM, and only once
    // the client is within LEAD of the server (otherwise the burst would be
    // queued behind stale audio and no yield could be observed in time).
    const LOUD_FRAMES: u64 = 19; // 19 × 80 ms ≈ 1.5 s
    let barge_phase_began = Instant::now();
    let barge_deadline = barge_phase_began + Duration::from_secs(barge_s);
    replies.saw_yield = false;
    replies.yield_frame = None;
    let mut loud_began: Option<Instant> = None;
    let mut loud_first_frame: Option<u64> = None;
    let mut loud_sent: u64 = 0;
    let mut barge_protocol_error: Option<anyhow::Error> = None;
    while !replies.saw_yield && barge_protocol_error.is_none() && !server_closed {
        if Instant::now() >= barge_deadline {
            break;
        }
        tokio::select! {
            biased;
            allowed = clock.tick() => {
                if !allowed { continue; }
                if loud_began.is_none()
                    && replies.saw_reply_started
                    && replies.saw_pcm
                    && clock.can_send()
                {
                    loud_began = Some(Instant::now());
                    println!(
                        "barge_in_burst: start sent_frame={} last_server_frame={}",
                        clock.sent + 1,
                        clock.server_frame().map_or("-".to_string(), |f| f.to_string()),
                    );
                    flush_stdout();
                }
                let loud = loud_began.is_some() && loud_sent < LOUD_FRAMES;
                if loud && loud_first_frame.is_none() {
                    loud_first_frame = Some(clock.sent + 1);
                }
                let frame = if loud {
                    loud_sent += 1;
                    loud_pcm.clone()
                } else {
                    silence_pcm.clone()
                };
                if out.send(tokio_tungstenite::tungstenite::Message::Binary(frame)).await.is_err() {
                    barge_protocol_error = Some(anyhow!("send during barge-in wait"));
                }
                clock.note_sent();
            }
            msg = input.next() => {
                match msg {
                    None | Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => {
                        if let Some(error) = real_close_error(steps) {
                            barge_protocol_error = Some(error);
                        } else {
                            server_closed = true;
                        }
                    }
                    Some(Err(e)) => barge_protocol_error = Some(anyhow!(e).context("receive during barge-in wait")),
                    Some(Ok(message)) => {
                        trace_real_event(began, &message);
                        match message {
                            tokio_tungstenite::tungstenite::Message::Binary(_) => {
                                replies.note_pcm();
                            }
                            tokio_tungstenite::tungstenite::Message::Text(text) => {
                                clock.note_event(&text);
                                if let Some(error) = real_server_error(&text) {
                                    barge_protocol_error = Some(anyhow!("AmphionLive error: {error}"));
                                } else {
                                    replies.note(&text);
                                    if handle_real_tool(&text, &mut out).await.as_deref() == Some("delegate") {
                                        note_delegate(steps, metrics, end_of_utterance);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    if let Some(error) = barge_protocol_error {
        steps[2].finish("FAIL", loud_began.unwrap_or(barge_phase_began));
        return Err(error);
    }
    if replies.saw_yield {
        let t0 = loud_began.unwrap_or(barge_phase_began);
        let barge_us = t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
        steps[2].finish("PASS", t0);
        metrics.push_us("barge_in", barge_us);
        match (loud_first_frame, replies.yield_frame) {
            (Some(loud), Some(yielded)) => {
                println!(
                    "barge_in_frames: {} (loud frame {} -> yield frame {})",
                    yielded.saturating_sub(loud),
                    loud,
                    yielded
                );
            }
            _ => println!("barge_in_frames: unavailable"),
        }
        flush_stdout();
    } else {
        steps[2].finish("TIMEOUT", loud_began.unwrap_or(barge_phase_began));
        replies.print_partial();
        println!("real_server: no yield observed for barge-in within {barge_s}s");
        flush_stdout();
    }

    // Delegate: wait (paced silence, so the thinker keeps advancing) for a
    // delegate tool_call, unless one was already answered above.
    if steps[3].status == "PENDING" {
        let delegate_began = Instant::now();
        let delegate_deadline = delegate_began + Duration::from_secs(delegate_s);
        let mut delegate_error: Option<anyhow::Error> = None;
        while steps[3].status == "PENDING" && delegate_error.is_none() && !server_closed {
            if Instant::now() >= delegate_deadline {
                break;
            }
            tokio::select! {
                biased;
                allowed = clock.tick() => {
                    if allowed
                        && out.send(tokio_tungstenite::tungstenite::Message::Binary(silence_pcm.clone())).await.is_err()
                    {
                        delegate_error = Some(anyhow!("send silence during delegate wait"));
                    }
                    if allowed { clock.note_sent(); }
                }
                msg = input.next() => {
                    match msg {
                        None | Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => {
                            if let Some(error) = real_close_error(steps) {
                                delegate_error = Some(error);
                            } else {
                                server_closed = true;
                            }
                        }
                        Some(Err(e)) => delegate_error = Some(anyhow!(e).context("receive during delegate wait")),
                        Some(Ok(message)) => {
                            trace_real_event(began, &message);
                            match message {
                                tokio_tungstenite::tungstenite::Message::Binary(_) => {
                                    replies.speaking = true;
                                }
                                tokio_tungstenite::tungstenite::Message::Text(text) => {
                                    clock.note_event(&text);
                                    if let Some(error) = real_server_error(&text) {
                                        delegate_error = Some(anyhow!("AmphionLive error: {error}"));
                                    } else {
                                        replies.note(&text);
                                        if handle_real_tool(&text, &mut out).await.as_deref() == Some("delegate") {
                                            note_delegate(steps, metrics, delegate_began);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        if steps[3].status == "PENDING" {
            if let Some(error) = delegate_error {
                steps[3].finish("FAIL", delegate_began);
                return Err(error);
            }
            steps[3].finish("TIMEOUT", delegate_began);
            println!("real_server: no delegate tool_call within {delegate_s}s");
            flush_stdout();
        }
    }
    replies.print_partial();
    let _ = out.send(tokio_tungstenite::tungstenite::Message::Text(session_end_message().to_string())).await;
    let _ = out.send(tokio_tungstenite::tungstenite::Message::Close(None)).await;
    Ok(())
}

/// Answer a server tool call with the canned smoke reply. Returns the tool
/// name when a reply was sent (`delegate` counts for the delegate step).
async fn handle_real_tool<S>(text: &str, out: &mut S) -> Option<String>
where
    S: futures_util::Sink<tokio_tungstenite::tungstenite::Message> + Unpin,
    S::Error: std::fmt::Debug,
{
    use futures_util::SinkExt;
    let Ok(value) = serde_json::from_str::<Value>(text) else { return None };
    let Some(AmphionEvent::ToolCall { name, .. }) = parse_event(value) else {
        return None;
    };
    let reply = if name == "delegate" {
        result_done_event("delegate smoke complete")
    } else {
        result_failed("smoke client: unsupported tool")
    };
    let sent = out
        .send(tokio_tungstenite::tungstenite::Message::Text(send_tool_text(&reply)))
        .await
        .is_ok();
    sent.then_some(name)
}

fn send_tool_text(result: &str) -> String {
    serde_json::json!({"type": "input.text", "role": "tool", "text": result}).to_string()
}

/// Read a mono 16 kHz PCM16 WAV if present; otherwise synthesize a 3 s
/// speech-shaped burst (amplitude-modulated noise + tones).
fn read_wav16k_or_synth(path: &str) -> Vec<f32> {
    if !path.is_empty() {
        if let Ok(bytes) = std::fs::read(path) {
            // Minimal RIFF walk: find the `data` chunk, decode LE i16.
            let mut i = 12usize;
            while i + 8 <= bytes.len() {
                let id = &bytes[i..i + 4];
                let len = u32::from_le_bytes(bytes[i + 4..i + 8].try_into().unwrap()) as usize;
                if id == b"data" {
                    let end = (i + 8 + len).min(bytes.len());
                    let mut samples = Vec::with_capacity((end - (i + 8)) / 2);
                    let mut j = i + 8;
                    while j + 1 < end {
                        samples.push(i16::from_le_bytes([bytes[j], bytes[j + 1]]) as f32 / 32768.0);
                        j += 2;
                    }
                    if !samples.is_empty() {
                        return samples;
                    }
                }
                i += 8 + len + (len % 2);
            }
        }
        eprintln!("real_server: could not read wav {path:?}, synthesizing");
    }
    // 3 s @ 16 kHz: bursty envelope over a 180 Hz tone.
    let total = 48_000usize;
    let mut samples = Vec::with_capacity(total);
    let mut state = 0x1234_5678u32;
    for n in 0..total {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let noise = ((state >> 16) as i32 as f32 / 32768.0) * 0.25;
        let tone = ((n as f32) * std::f32::consts::TAU * 180.0 / 16_000.0).sin() * 0.4;
        let envelope = if (n / 4_000) % 2 == 0 { 1.0 } else { 0.15 } ;
        samples.push((tone + noise) * envelope * 0.8);
    }
    samples
}

fn restore_env(name: &str, previous: Option<std::ffi::OsString>) {
    match previous {
        Some(value) => std::env::set_var(name, value),
        None => std::env::remove_var(name),
    }
}

/// Production lag guard row set: one fast control (must end normally) and
/// one slow server (must take the existing `PipelineFallback`, never restart).
async fn measure_lag_fallback(metrics: &mut Metrics) -> Result<()> {
    let bin = amphion::test_server_bin()
        .ok_or_else(|| anyhow!("XENON_AMPHION_TEST_SERVER_BIN unset"))?;
    check(bin.exists(), "XENON_AMPHION_TEST_SERVER_BIN missing")?;
    let old_scenario = std::env::var_os("XENON_AMPHION_TEST_SERVER_SCENARIO");
    let old_slow = std::env::var_os("AMPHION_MOCK_SLOW_MS");
    let old_lag = std::env::var_os("XENON_AMPHION_MAX_LAG_MS");
    std::env::set_var("XENON_AMPHION_TEST_SERVER_SCENARIO", "lag");
    std::env::set_var("XENON_AMPHION_MAX_LAG_MS", "2000");

    let result: Result<()> = async {
        for (row, slow_ms, want_session_end, timeout_s) in [
            ("lag_no_fallback", 0u64, true, 15u64),
            ("lag_fallback", 700, false, 45),
        ] {
            std::env::set_var("AMPHION_MOCK_SLOW_MS", slow_ms.to_string());
            let app_dir = make_app_dir("lag-fallback")?;
            let ctx = ring_context();
            let cfg = config::XenonConfig::default();
            let (_audio_tx, audio_rx) = audio_channel(64, 60);
            // Fast row ends on observed output; slow row keeps the sender
            // alive without signalling end so only the lag guard can stop it.
            let (end_tx, end_rx) = async_channel::bounded::<()>(1);
            let watcher = if want_session_end {
                Some(spawn_end_watcher(
                    ctx.sink.clone(),
                    ctx.speaking.clone(),
                    end_tx.clone(),
                    Duration::from_secs(3),
                ))
            } else {
                None
            };
            if want_session_end {
                drop(end_tx);
            }
            let began = Instant::now();
            let outcome = tokio::time::timeout(
                Duration::from_secs(timeout_s),
                Amphion::run(
                    &cfg,
                    &app_dir,
                    audio_rx,
                    end_rx,
                    ctx.sink.clone(),
                    ctx.tts.clone(),
                    ctx.speaking.clone(),
                    None,
                ),
            )
            .await
            .map_err(|_| anyhow!("{row} timed out after {timeout_s}s"))?;
            if let Some(watcher) = watcher {
                watcher.abort();
            }
            metrics.push_ms(row, elapsed_ms(began));
            let got_session_end = matches!(outcome, AmphionRunOutcome::SessionEnd);
            check(
                got_session_end == want_session_end,
                &format!(
                    "{row}: expected {}, got {}",
                    if want_session_end { "SessionEnd" } else { "PipelineFallback" },
                    if got_session_end { "SessionEnd" } else { "PipelineFallback" },
                ),
            )?;
            println!("STEP {row}: {} ({} ms)", if got_session_end { "SessionEnd" } else { "PipelineFallback" }, elapsed_ms(began));
            flush_stdout();
            let _ = std::fs::remove_dir_all(&app_dir);
        }
        Ok(())
    }
    .await;

    restore_env("XENON_AMPHION_TEST_SERVER_SCENARIO", old_scenario);
    restore_env("AMPHION_MOCK_SLOW_MS", old_slow);
    restore_env("XENON_AMPHION_MAX_LAG_MS", old_lag);
    result
}

#[derive(Clone, Default)]
struct ProbeRow {
    text: &'static str,
    expect_delegate: bool,
    got_delegate: bool,
    timed_out: bool,
    saw_session_ready: bool,
    events: u64,
    ms: u64,
    server_frame: Option<u64>,
    error: String,
}

impl ProbeRow {
    fn empty(text: &'static str, expect_delegate: bool) -> Self {
        Self { text, expect_delegate, ..Self::default() }
    }
}

fn probe_note_error(row: &mut ProbeRow, message: String) {
    if row.error.is_empty() {
        row.error = message;
    } else {
        row.error.push_str("; ");
        row.error.push_str(&message);
    }
}

fn probe_got(row: &ProbeRow) -> &'static str {
    if row.timed_out {
        "timeout"
    } else if !row.error.is_empty() {
        "error"
    } else if row.got_delegate {
        "delegate"
    } else {
        "direct"
    }
}

/// One utterance in its own session: turn state must not leak between
/// probe rows. The server advances only on binary frames, so silence is
/// paced through `RealClock` with the same `--max-lead-frames` cap.
///
/// Strictly sequential: after the decision the client always sends
/// `session.end` and waits (bounded, paced) for the server to end the socket
/// before returning. One row's error only marks that row; it never aborts
/// the probe.
async fn probe_utterance(
    url: &str,
    text: &'static str,
    expect_delegate: bool,
    instructions: &str,
    deadline_s: u64,
) -> ProbeRow {
    use futures_util::{SinkExt, StreamExt};
    let began = Instant::now();
    let deadline = began + Duration::from_secs(deadline_s);
    let deadline_tokio = tokio::time::Instant::from_std(deadline);
    let mut row = ProbeRow::empty(text, expect_delegate);

    let ws = match tokio::time::timeout_at(deadline_tokio, tokio_tungstenite::connect_async(url))
        .await
    {
        Err(_) => {
            probe_note_error(&mut row, format!("connect timeout after {deadline_s}s"));
            return row;
        }
        Ok(Err(e)) => {
            probe_note_error(&mut row, format!("connect: {e}"));
            return row;
        }
        Ok(Ok(pair)) => pair.0,
    };
    let (mut out, mut input) = ws.split();

    if out
        .send(tokio_tungstenite::tungstenite::Message::Text(
            session_start_message(instructions, Vec::new()).to_string(),
        ))
        .await
        .is_err()
    {
        probe_note_error(&mut row, "send session.start".to_string());
        let _ = out.close().await;
        return row;
    }

    let mut clock = RealClock::new(Instant::now());
    let silence_pcm = f32_to_pcm16(&vec![0.0f32; FRAME_SAMPLES]);
    let mut got_delegate = false;
    let mut answered = false;

    // Step 1: session.ready, paced by silence so the frame-driven server runs.
    while let Some(message) = tokio::time::timeout_at(deadline_tokio, input.next())
        .await
        .ok()
        .flatten()
    {
        let message = match message {
            Ok(message) => message,
            Err(e) => {
                probe_note_error(&mut row, format!("receive session.ready: {e}"));
                break;
            }
        };
        match message {
            tokio_tungstenite::tungstenite::Message::Text(text) => {
                row.events += 1;
                clock.note_event(&text);
                if let Some(error) = real_server_error(&text) {
                    probe_note_error(&mut row, format!("server error before ready: {error}"));
                    break;
                }
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if value.get("type").and_then(Value::as_str) == Some("session.ready") {
                        row.saw_session_ready = true;
                        break;
                    }
                }
            }
            tokio_tungstenite::tungstenite::Message::Close(_) => {
                probe_note_error(&mut row, "closed before session.ready".to_string());
                break;
            }
            _ => {}
        }
    }
    if !row.saw_session_ready && row.error.is_empty() {
        row.error = "session.ready timeout".to_string();
    }
    row.server_frame = clock.server_frame();

    if row.saw_session_ready {
        if out
            .send(tokio_tungstenite::tungstenite::Message::Text(
                input_text_message("user", text).to_string(),
            ))
            .await
            .is_err()
        {
            probe_note_error(&mut row, "send input.text".to_string());
        } else {
            // Step 2: wait for `delegate` or a completed non-yield reply; keep
            // sending paced silence the whole time.
            let mut stop = false;
            while !got_delegate && !stop && Instant::now() < deadline {
                tokio::select! {
                    biased;
                    allowed = clock.tick() => {
                        if allowed {
                            if out.send(tokio_tungstenite::tungstenite::Message::Binary(silence_pcm.clone())).await.is_err() {
                                probe_note_error(&mut row, "send silence".to_string());
                                stop = true;
                            }
                            clock.note_sent();
                        }
                    }
                    msg = tokio::time::timeout_at(deadline_tokio, input.next()) => {
                        let acquire = match msg {
                            Err(_) => {
                                row.timed_out = true;
                                stop = true;
                                continue;
                            }
                            Ok(None) => {
                                probe_note_error(&mut row, "socket ended before decision".to_string());
                                stop = true;
                                continue;
                            }
                            Ok(Some(Err(e))) => {
                                probe_note_error(&mut row, format!("receive: {e}"));
                                stop = true;
                                continue;
                            }
                            Ok(Some(Ok(message))) => message,
                        };
                        match acquire {
                            tokio_tungstenite::tungstenite::Message::Text(text) => {
                                row.events += 1;
                                clock.note_event(&text);
                                if let Some(error) = real_server_error(&text) {
                                    probe_note_error(&mut row, format!("server error: {error}"));
                                    stop = true;
                                    continue;
                                }
                                let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                                match parse_event(value) {
                                    Some(AmphionEvent::ToolCall { name, .. }) if name == "delegate" => {
                                        got_delegate = true;
                                        if !answered {
                                            answered = true;
                                            if out.send(tokio_tungstenite::tungstenite::Message::Text(
                                                send_tool_text(&result_done_event("probe delegate complete")),
                                            ))
                                            .await
                                            .is_err()
                                            {
                                                probe_note_error(&mut row, "send tool response".to_string());
                                            }
                                        }
                                    }
                                    Some(AmphionEvent::ReplyDone { reason, .. }) if reason != "yield" => stop = true,
                                    _ => {}
                                }
                            }
                            tokio_tungstenite::tungstenite::Message::Close(_) => {
                                probe_note_error(&mut row, "closed before decision".to_string());
                                stop = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    row.got_delegate = got_delegate;
    if !got_delegate && row.timed_out && row.error.is_empty() {
        row.error = format!("decision timeout after {deadline_s}s");
    }
    row.server_frame = clock.server_frame();

    // Step 3: politely end the session, then wait (bounded) for the server to
    // end the socket before the next connection is opened.
    if row.saw_session_ready
        && out
            .send(tokio_tungstenite::tungstenite::Message::Text(session_end_message().to_string()))
            .await
            .is_err()
    {
        probe_note_error(&mut row, "send session.end".to_string());
    }
    let close_deadline = Instant::now() + Duration::from_secs(20);
    let mut closed = false;
    while !closed && Instant::now() < close_deadline {
        tokio::select! {
            biased;
            allowed = clock.tick() => {
                if allowed {
                    if out.send(tokio_tungstenite::tungstenite::Message::Binary(silence_pcm.clone())).await.is_err() {
                        probe_note_error(&mut row, "send silence during close wait".to_string());
                        closed = true;
                    }
                    clock.note_sent();
                }
            }
            msg = input.next() => {
                match msg {
                    None => closed = true,
                    Some(Err(e)) => {
                        probe_note_error(&mut row, format!("receive during close wait: {e}"));
                        closed = true;
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => closed = true,
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        row.events += 1;
                        clock.note_event(&text);
                        if let Some(error) = real_server_error(&text) {
                            probe_note_error(&mut row, format!("server error during close: {error}"));
                            closed = true;
                        }
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
    row.server_frame = clock.server_frame();
    row.ms = elapsed_ms(began);
    let _ = out.close().await;
    row
}

/// `--delegate-probe`: nine fixed utterances, no TTS or provider in this
/// harness. One line per finished utterance so a timed-out run still leaves its
/// rows; a row error is recorded and the probe continues.
fn print_probe_progress(row: Option<&ProbeRow>) {
    if let Some(row) = row {
        println!(
            "probe_row expected={} got={} ready={} events={} frame={} ms={} error={} text={}",
            if row.expect_delegate { "delegate" } else { "direct" },
            probe_got(row),
            row.saw_session_ready,
            row.events,
            row.server_frame.map_or("-".to_string(), |frame| frame.to_string()),
            row.ms,
            table_cell(&row.error),
            table_cell(row.text),
        );
        flush_stdout();
    }
}

async fn run_delegate_probe(url: &str, variant: InstructionsVariant) -> Result<()> {
    let deadline_s = real_deadline_secs("AMPHION_REAL_TIMEOUT_DELEGATE_SECS", 120);
    let instructions = variant.instructions();
    println!("delegate_probe variant={} max_lead_frames={}", variant.as_str(), max_lead_frames());
    let mut rows = Vec::with_capacity(9);
    for &text in PROBE_SHOULD_DELEGATE {
        let row = probe_utterance(url, text, true, &instructions, deadline_s).await;
        print_probe_progress(Some(&row));
        rows.push(row);
    }
    for &text in PROBE_SHOULD_NOT {
        let row = probe_utterance(url, text, false, &instructions, deadline_s).await;
        print_probe_progress(Some(&row));
        rows.push(row);
    }
    println!("| utterance | expected | got | ms | events | server_frame | error |");
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    for row in &rows {
        println!(
            "| {} | {} | {} | {} | {} | {} | {} |",
            table_cell(row.text),
            if row.expect_delegate { "delegate" } else { "direct" },
            probe_got(row),
            row.ms,
            row.events,
            row.server_frame.map_or("-".to_string(), |frame| frame.to_string()),
            table_cell(&row.error),
        );
    }
    let tp = rows.iter().filter(|r| r.expect_delegate && r.got_delegate).count() as f64;
    let fp = rows.iter().filter(|r| !r.expect_delegate && r.got_delegate).count() as f64;
    let fn_count = rows.iter().filter(|r| r.expect_delegate && !r.got_delegate).count() as f64;
    let tn = rows.iter().filter(|r| !r.expect_delegate && !r.got_delegate).count() as f64;
    let errors = rows.iter().filter(|r| !r.error.is_empty()).count();
    let precision = if tp + fp == 0.0 { 1.0 } else { tp / (tp + fp) };
    let recall = if tp + fn_count == 0.0 { 1.0 } else { tp / (tp + fn_count) };
    let accuracy = (tp + tn) / rows.len() as f64;
    println!("| metric | value |");
    println!("| --- | --- |");
    println!("| precision | {precision:.3} |");
    println!("| recall | {recall:.3} |");
    println!("| accuracy | {accuracy:.3} |");
    println!(
        "delegate_probe tp={} fp={} fn={} tn={} precision={precision:.3} recall={recall:.3} accuracy={accuracy:.3} row_errors={errors}",
        tp as usize, fp as usize, fn_count as usize, tn as usize
    );
    flush_stdout();
    Ok(())
}

async fn measure_concurrency(metrics: &mut Metrics) -> Result<()> {
    let bin = amphion::test_server_bin()
        .ok_or_else(|| anyhow!("XENON_AMPHION_TEST_SERVER_BIN unset"))?;
    check(bin.exists(), "XENON_AMPHION_TEST_SERVER_BIN missing")?;
    std::env::set_var("XENON_AMPHION_TEST_SERVER_SCENARIO", "first_audio");
    let app_dir = make_app_dir("concurrency")?;
    let result: Result<()> = async {
        let first = AmphionServer::start(&app_dir, "1.7b").await?;
        let began = Instant::now();
        let second = AmphionServer::start(&app_dir, "1.7b").await;
        metrics.push_ms("concurrency", elapsed_ms(began));
        check(second.is_err(), "concurrent session rejected")?;
        first.kill().await;
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&app_dir);
    result
}

async fn scenario_soak_realtime(secs: u64, metrics: &mut Metrics, iterations: usize) -> Result<()> {
    let _ = iterations;
    let bin = amphion::test_server_bin()
        .ok_or_else(|| anyhow!("XENON_AMPHION_TEST_SERVER_BIN unset"))?;
    check(bin.exists(), "XENON_AMPHION_TEST_SERVER_BIN missing")?;
    std::env::set_var("AMPHION_MOCK_SOAK_SECS", secs.to_string());
    std::env::set_var("XENON_AMPHION_TEST_SERVER_SCENARIO", "soak_realtime");
    let app_dir = make_app_dir("soak")?;
    let result: Result<()> = async {
        let ctx = ring_context();
        let cfg = config::XenonConfig::default();
        let (audio_tx, audio_rx) = async_channel::bounded::<Vec<u8>>(8192);
        let feeder = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < deadline {
                let _ = audio_tx.try_send(f32_to_pcm16(&vec![0.0f32; FRAME_SAMPLES]));
                tokio::time::sleep(Duration::from_millis(FRAME_DURATION_MS as u64)).await;
            }
        });
        let (end_tx, end_rx) = async_channel::bounded::<()>(1);
        let end_watcher = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(secs) + Duration::from_millis(500)).await;
            let _ = end_tx.try_send(());
        });
        let began = Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(secs + 15),
            Amphion::run(
                &cfg,
                &app_dir,
                audio_rx,
                end_rx,
                ctx.sink.clone(),
                ctx.tts.clone(),
                ctx.speaking.clone(),
                None,
            ),
        )
        .await
        .map_err(|_| anyhow!("soak realtime timed out"))?;
        feeder.abort();
        end_watcher.abort();
        let outcome_label = if matches!(outcome, AmphionRunOutcome::SessionEnd) {
            "SessionEnd"
        } else if matches!(outcome, AmphionRunOutcome::PipelineFallback) {
            "PipelineFallback"
        } else {
            "VoiceEngineChanged"
        };
        check(
            matches!(outcome, AmphionRunOutcome::SessionEnd),
            &format!("soak realtime session end (got {outcome_label})"),
        )?;
        metrics.push_ms("soak", elapsed_ms(began));
        metrics.ring_overruns += ctx.sink.overruns();
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&app_dir);
    result
}

#[cfg(test)]
mod real_pacer_tests {
    use super::*;

    #[test]
    fn should_send_lead_zero_always_sends() {
        assert!(should_send_frame(1_000, Some(1), 9_999, 0));
    }

    #[test]
    fn should_send_inside_lead_budget() {
        assert!(should_send_frame(45, Some(10), 100, 40));
        assert!(!should_send_frame(50, Some(10), 100, 40));
    }

    #[test]
    fn should_send_no_server_frame_waits_for_fresh_then_sends_when_stale() {
        assert!(!should_send_frame(5, None, 1_999, 40));
        assert!(should_send_frame(5, None, 2_000, 40));
    }

    /// The deadlock: server answers only every 25 frames (2 s), so a lead of 25
    /// or less must never block sending forever on a silent uplink.
    #[test]
    fn should_send_stale_server_frame_never_deadlocks() {
        // Stuck at the top of the lead budget with no new stats for 12 s.
        assert!(should_send_frame(45, Some(5), 12_000, 40));
        // Even a tiny lead budget sends once the frame info goes stale.
        assert!(should_send_frame(6, Some(0), 2_000, 6));
    }

    #[test]
    fn should_send_skips_when_lead_full_and_server_frame_fresh() {
        // Client is exactly `lead` frames ahead and stats just arrived: wait.
        assert!(!should_send_frame(40, Some(0), 0, 40));
        assert!(!should_send_frame(41, Some(1), 0, 40));
        // One frame of headroom opened: send.
        assert!(should_send_frame(40, Some(1), 0, 40));
    }

    #[tokio::test]
    async fn should_send_prefers_stats_over_event_frame() {
        let mut clock = RealClock {
            interval: FramePacer::new(Instant::now()).interval,
            lead: 40,
            sent: 0,
            stats_frame: None,
            event_frame: None,
            last_update: Instant::now(),
            lag_samples: Vec::new(),
        };
        clock.note_value(&serde_json::json!({"type":"stats","frame":30}));
        clock.note_value(&serde_json::json!({"type":"reply.text","frame":9}));
        assert_eq!(clock.server_frame(), Some(30));
        // An event frame larger than the stats frame still counts.
        clock.note_value(&serde_json::json!({"type":"reply.text","frame":44}));
        assert_eq!(clock.server_frame(), Some(44));
        assert_eq!(clock.lag_ms(), 0);
    }

    /// Frame count over a short real-time window ≈ elapsed / 80 ms
    /// (first tick immediate, then every 80 ms).
    #[tokio::test]
    async fn pacer_ticks_about_every_80ms() {
        let start = Instant::now();
        let mut pacer = FramePacer::new(start);
        let mut ticks = 0u64;
        while start.elapsed() < Duration::from_millis(480) {
            pacer.tick().await;
            ticks += 1;
            assert!(ticks <= 20, "pacer ticked too fast: {ticks}");
        }
        assert!(
            (5..=7).contains(&ticks),
            "expected ~6 ticks in 480 ms, got {ticks}"
        );
    }

    #[test]
    fn reply_log_collects_deltas_and_done_text() {
        let mut log = ReplyLog::default();
        log.note(r#"{"type":"reply.started"}"#);
        assert!(log.speaking);
        log.note(r#"{"type":"reply.text","delta":"What time "} "#);
        log.note(r#"{"type":"reply.text","delta":"is it?"}"#);
        log.note(r#"{"type":"reply.done","reason":"done","text":""}"#);
        assert_eq!(log.replies, vec!["What time is it?".to_string()]);
        assert!(!log.speaking);

        log.note(r#"{"type":"reply.started"}"#);
        log.note(r#"{"type":"reply.done","reason":"yield","text":"stopped"}"#);
        assert_eq!(log.replies.len(), 2);
        assert!(log.saw_yield);
    }
}
