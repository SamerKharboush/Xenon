//! Fully-local end-to-end stress harness (Mac Pro, x86-avx, engine b12977).
//!
//! Runs the REAL local components in one process — whisper STT (ggml-base.en),
//! Silero VAD (ggml-silero), whisper wake (ggml-tiny.en), T0 intent rules
//! (`intent.rs`), T1 reflex over a managed `llama-server` sidecar (`engine.rs`
//! `EngineManager` + `reflex.rs`), and Kokoro TTS (`tts.rs` + sherpa-onnx) —
//! no mocks in the data path. Tools are never executed for real: a stub
//! executor yields empty results.
//!
//! The app's modules are mounted with `#[path]` because `xenon_lib` re-exports
//! nothing; a few leaf modules the real code references but this harness never
//! calls are stubbed so the example stays self-contained.
//!
//! ```text
//! XENON_STRESS_MODELS=<voice models dir> \
//! XENON_ENGINE_PACK=<pack.tar.gz> XENON_REFLEX_GGUF=<model.gguf> \
//!   target/debug/examples/local_stress [--quick] [--minutes N]
//! ```
//!
//! Run it through `scripts/stress/local-stress.sh`, which sets `HOME` to a
//! scratch dir so `engine.rs` never touches the user's real config.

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

// --- stubs: leaf modules the mounted code names but this harness never uses ---

mod ui {
    use std::sync::Arc;
    use tokio::sync::RwLock;
    /// The real `ui.rs` alias; engine/voice only need the type.
    pub type ArcRwLockConfig = Arc<RwLock<crate::config::XenonConfig>>;
    pub fn set_typing(_active: bool) {}
}

mod runtime {
    /// Only named in `voice.rs`/`pack.rs` command bodies we never call.
    pub struct Runtime;
    pub async fn build_agent_async(
        _cfg: &crate::config::XenonConfig,
        _app: Option<tauri::AppHandle>,
        _abort: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> crate::agent::Agent {
        unimplemented!("harness never starts AmphionLive")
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
            unimplemented!("harness never installs packs")
        }
    }
}

// --------------------------------------------------------------------- imports

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::RwLock;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperVadContext,
    WhisperVadContextParams, WhisperVadParams,
};

// ---------------------------------------------------------------------- config

const MODEL_ID: &str = "lfm3-1.7b";
const TARGET_RATE: u32 = 16_000;

fn env_path(name: &str, default: &str) -> PathBuf {
    std::env::var_os(name)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

fn out_dir() -> PathBuf {
    env_path("XENON_STRESS_OUT", "scripts/stress/out/local")
}

fn models_dir() -> PathBuf {
    env_path(
        "XENON_STRESS_MODELS",
        "Library/Application Support/com.xenon.app/models",
    )
}

fn physical_cores() -> u32 {
    std::process::Command::new("sysctl")
        .args(["-n", "hw.physicalcpu"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(4)
}

// ------------------------------------------------------------------ utterances

/// (text, expected_tool) — the 30-utterance round-trip set. `expected_tool` is
/// `""` for turns the reflex model should escalate (knowledge / vision /
/// multi-step). Mixes T0-rule hits with T1 commands.
const UTTERANCES: &[(&str, &str)] = &[
    // T0 rule hits
    ("open Safari", "open"),
    ("switch to Chrome", "switch_app"),
    ("scroll down", "scroll"),
    ("press cmd space", "hotkey"),
    ("what app is this", "frontmost_app"),
    ("remember my wifi password is hunter2", "remember"),
    ("launch Calculator", "open"),
    ("bring up Mail", "switch_app"),
    ("scroll to the top", "scroll"),
    // T1 commands
    ("type hello world", "type_text"),
    ("wait a moment", "wait"),
    ("list windows", "list_windows"),
    ("press the escape key", "hotkey"),
    ("open the readme file", "open"),
    ("note that the meeting is at noon", "remember"),
    ("type the word banana", "type_text"),
    ("press enter", "press_keys"),
    ("check my email", "mail_unread"),
    ("done", "done"),
    // must escalate
    ("what is the capital of France", ""),
    ("who is the president of Brazil", ""),
    ("how does photosynthesis work", ""),
    ("research rust 1.90", ""),
    ("compare macos and linux", ""),
    ("write a poem about the sea", ""),
    ("click the blue button", ""),
    ("drag the slider to the right", ""),
    ("look at the screen and tell me what you see", ""),
    ("open Safari and then close it", ""),
    ("scroll down and then type hello", ""),
];

// ------------------------------------------------------------------- reporting

#[derive(Default)]
struct Stage {
    samples: Vec<f64>, // milliseconds
}
impl Stage {
    fn push(&mut self, ms: f64) {
        self.samples.push(ms);
    }
    fn p50(&self) -> f64 {
        pct(&self.samples, 50)
    }
    fn p95(&self) -> f64 {
        pct(&self.samples, 95)
    }
    fn max(&self) -> f64 {
        self.samples.iter().cloned().fold(0.0, f64::max)
    }
}

fn pct(v: &[f64], p: usize) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    s[(s.len() * p / 100).min(s.len() - 1)]
}

struct Stats {
    vad: Stage,
    stt: Stage,
    t0: Stage,
    t1: Stage,
    tts_first: Stage,       // synthesis -> first audio chunk
    eos_first_audio: Stage, // end-of-speech -> first audio
    wer: Vec<f64>,
    t0_hits: usize,
    t0_total: usize,
    t1_correct: usize,
    t1_total: usize,  // reflex turns (non-T0)
    t1_scored: usize, // T1 turns with an expected tool
    t1_tools: Vec<String>,
    wake_hits: usize,
    wake_total: usize,
    errors: usize,
    timeouts: usize,
    panics: AtomicUsize,
    restarts: Vec<f64>, // supervision recovery / cold-restart seconds
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            vad: Stage::default(),
            stt: Stage::default(),
            t0: Stage::default(),
            t1: Stage::default(),
            tts_first: Stage::default(),
            eos_first_audio: Stage::default(),
            wer: Vec::new(),
            t0_hits: 0,
            t0_total: 0,
            t1_correct: 0,
            t1_total: 0,
            t1_scored: 0,
            t1_tools: Vec::new(),
            wake_hits: 0,
            wake_total: 0,
            errors: 0,
            timeouts: 0,
            panics: AtomicUsize::new(0),
            restarts: Vec::new(),
        }
    }
}

fn word_wer(reference: &str, hypothesis: &str) -> f64 {
    let norm = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric() || c.is_whitespace())
            .collect::<String>()
            .split_whitespace()
            .map(|w| w.to_lowercase())
            .collect::<Vec<_>>()
    };
    let r = norm(reference);
    let h = norm(hypothesis);
    if r.is_empty() {
        return if h.is_empty() { 0.0 } else { 1.0 };
    }
    let mut prev: Vec<usize> = (0..=h.len()).collect();
    let mut cur = vec![0usize; h.len() + 1];
    for (i, rw) in r.iter().enumerate() {
        cur[0] = i + 1;
        for (j, hw) in h.iter().enumerate() {
            let cost = if rw == hw { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[h.len()] as f64 / r.len() as f64
}

// ------------------------------------------------------------- stub tool exec

struct StubTool {
    schema: provider::ToolSchema,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl tools::Tool for StubTool {
    fn name(&self) -> &str {
        &self.schema.name
    }
    fn description(&self) -> &str {
        &self.schema.description
    }
    fn schema(&self) -> serde_json::Value {
        self.schema.parameters.clone()
    }
    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<events::ToolResult> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(events::ToolResult {
            call_id: String::new(),
            result: json!({}),
            is_error: false,
            error_message: None,
            image: None,
        })
    }
}

fn build_stub_tools(calls: Arc<AtomicUsize>) -> Vec<Box<dyn tools::Tool>> {
    let ctx = tools::ToolContext {
        app: None,
        provider: None,
        vision_model: String::new(),
        vision_temperature: None,
        vision: false,
        notes: Arc::new(Mutex::new(Vec::new())),
        allow_scripts: false,
        browser_eval: false,
        web: None,
        mail: false,
    };
    let real = tools::create_default_tools(ctx);
    let mut out: Vec<Box<dyn tools::Tool>> = Vec::new();
    for s in tools::tools_to_schemas(&real) {
        if reflex::REFLEX_SET.contains(&s.name.as_str()) {
            out.push(Box::new(StubTool {
                schema: s,
                calls: calls.clone(),
            }));
        }
    }
    out
}

// ------------------------------------------------------------- model loading

fn load_whisper(path: &Path) -> Option<WhisperContext> {
    if !path.exists() {
        eprintln!("skip STT: absent at {}", path.display());
        return None;
    }
    let mut p = WhisperContextParameters::new();
    p.use_gpu(false); // Intel Metal aborts; CPU only (docs/stress-report.md).
    WhisperContext::new_with_params(path, p).ok()
}

fn load_vad(path: &Path) -> Option<WhisperVadContext> {
    if !path.exists() {
        eprintln!("skip VAD: absent at {}", path.display());
        return None;
    }
    let mut p = WhisperVadContextParams::default();
    p.set_n_threads(1);
    p.set_use_gpu(false);
    WhisperVadContext::new(&path.to_string_lossy(), p).ok()
}

fn transcribe(ctx: &WhisperContext, samples: &[f32]) -> String {
    let threads = physical_cores().min(8) as i32;
    let mut fp = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    fp.set_n_threads(threads);
    fp.set_language(Some("en"));
    fp.set_translate(false);
    fp.set_no_context(true);
    fp.set_single_segment(true);
    fp.set_print_special(false);
    fp.set_print_progress(false);
    fp.set_print_realtime(false);
    fp.set_print_timestamps(false);
    let mut hyp = String::new();
    if let Ok(mut state) = ctx.create_state() {
        if state.full(fp, samples).is_ok() {
            for seg in state.as_iter() {
                if let Ok(s) = seg.to_str_lossy() {
                    hyp.push_str(&s);
                }
            }
        }
    }
    hyp.trim().to_string()
}

/// Kokoro synthesis with a first-chunk callback; returns (pcm, rate, first_ms).
fn synth_kokoro(
    model: &sherpa_onnx::OfflineTts,
    text: &str,
    speaker: u32,
) -> Option<(Vec<f32>, u32, f64)> {
    use std::sync::atomic::AtomicU64;
    static FIRST_NS: AtomicU64 = AtomicU64::new(0);
    let gen = sherpa_onnx::GenerationConfig {
        speed: 1.0,
        sid: speaker as i32,
        ..Default::default()
    };
    FIRST_NS.store(0, Ordering::SeqCst);
    let start = Instant::now();
    let cb = move |_pcm: &[f32], _sr: f32| -> bool {
        FIRST_NS.fetch_max(start.elapsed().as_nanos() as u64, Ordering::SeqCst);
        true
    };
    let audio = model.generate_with_config(text, &gen, Some(cb))?;
    if audio.samples().is_empty() {
        return None;
    }
    let first_ns = FIRST_NS.load(Ordering::SeqCst);
    let first_ms = if first_ns == 0 {
        start.elapsed().as_secs_f64() * 1000.0
    } else {
        first_ns as f64 / 1e6
    };
    Some((
        audio.samples().to_vec(),
        audio.sample_rate() as u32,
        first_ms,
    ))
}

// --------------------------------------------------------------- shared state

/// Cloneable handles to the real components. STT/VAD/TTS run on one worker in
/// the app; here they are `Mutex`-guarded so 3 streams overlap on reflex while
/// the CPU-bound models serialize (as in production).
#[derive(Clone)]
struct Ctx {
    vad: Arc<Mutex<WhisperVadContext>>,
    stt: Arc<Mutex<WhisperContext>>,
    kokoro: Arc<Mutex<sherpa_onnx::OfflineTts>>,
    provider: Arc<dyn provider::Provider>,
    tools: Arc<Vec<Box<dyn tools::Tool>>>,
    cfg: Arc<RwLock<config::XenonConfig>>,
    profile: Arc<config::ProviderProfile>,
    stats: Arc<Mutex<Stats>>,
}

impl Ctx {
    fn vad(&self) -> std::sync::MutexGuard<'_, WhisperVadContext> {
        self.vad.lock().unwrap()
    }
    fn stt(&self) -> std::sync::MutexGuard<'_, WhisperContext> {
        self.stt.lock().unwrap()
    }
    fn kokoro(&self) -> std::sync::MutexGuard<'_, sherpa_onnx::OfflineTts> {
        self.kokoro.lock().unwrap()
    }
}

// --------------------------------------------------------------- round trips

/// Lock the VAD, run segmentation, return owned (start,end) sample indices.
fn vad_segments(ctx: &Ctx, samples: &[f32]) -> Vec<(usize, usize)> {
    let segs = ctx
        .vad()
        .segments_from_samples(WhisperVadParams::new(), samples)
        .ok();
    let mut out = Vec::new();
    if let Some(segs) = segs {
        for seg in segs {
            let start = (seg.start as usize * TARGET_RATE as usize) / 100;
            let end = (seg.end as usize * TARGET_RATE as usize) / 100;
            out.push((start, end));
        }
    }
    out
}

/// One full voice round trip on `samples` (16 kHz f32) for a known text.
/// Returns the transcript; records stage latencies into `ctx.stats`.
async fn round_trip(ctx: &Ctx, samples: &[f32], text: &str, expected_tool: &str) -> String {
    // --- VAD segmentation (end-of-speech = after the last segment closes) ---
    let t_vad = Instant::now();
    let segments = vad_segments(ctx, samples);
    let vad_ms = t_vad.elapsed().as_secs_f64() * 1000.0;
    let eos = Instant::now();
    ctx.stats.lock().unwrap().vad.push(vad_ms);

    // --- STT per speech segment ---
    let mut transcript = String::new();
    for (start, end) in &segments {
        let end = (*end).min(samples.len());
        let start = (*start).min(end);
        if end > start {
            let t = Instant::now();
            let piece = {
                let stt = ctx.stt();
                transcribe(&stt, &samples[start..end])
            };
            let dt = t.elapsed().as_secs_f64() * 1000.0;
            ctx.stats.lock().unwrap().stt.push(dt);
            transcript.push_str(&piece);
            transcript.push(' ');
        }
    }
    let transcript = transcript.trim().to_string();
    let wer = word_wer(text, &transcript);
    ctx.stats.lock().unwrap().wer.push(wer);

    // --- T0 intent ---
    let mut accepted_tool: Option<String> = None;
    let t0 = Instant::now();
    let hit = intent::match_intent(&transcript);
    let t0_ms = t0.elapsed().as_secs_f64() * 1000.0;
    {
        let mut s = ctx.stats.lock().unwrap();
        s.t0.push(t0_ms);
        if let Some(h) = &hit {
            s.t0_total += 1;
            if h.tool == expected_tool || expected_tool.is_empty() {
                s.t0_hits += 1;
            }
        }
    }

    if let Some(h) = hit {
        accepted_tool = Some(h.tool.clone());
    } else {
        // --- T1 reflex ---
        let req = reflex::request(&ctx.profile.model, MODEL_ID, &ctx.tools, &transcript);
        let t = Instant::now();
        let attempted = reflex::attempt(ctx.provider.as_ref(), req).await;
        let t1_ms = t.elapsed().as_secs_f64() * 1000.0;
        {
            let mut s = ctx.stats.lock().unwrap();
            s.t1.push(t1_ms);
            s.t1_total += 1;
        }
        if let Some((resp, index)) = attempted {
            let cfg = ctx.cfg.read().await;
            let decision = reflex::decide(&reflex::Step {
                utterance: &transcript,
                response: &resp,
                index,
                tool_result: None,
                verify: None,
                cfg: &cfg,
            });
            drop(cfg);
            let (tool, dec) = match &decision {
                reflex::Decision::Accept(c) => (c.name.clone(), "accept".to_string()),
                reflex::Decision::Escalate(r) => {
                    (String::new(), format!("escalate:{}", r.as_str()))
                }
            };
            {
                let mut s = ctx.stats.lock().unwrap();
                s.t1_tools.push(format!("{transcript} => {tool} [{dec}]"));
                if !expected_tool.is_empty() {
                    s.t1_scored += 1;
                    if let reflex::Decision::Accept(c) = &decision {
                        if c.name == expected_tool {
                            s.t1_correct += 1;
                        }
                    }
                }
            }
            if let reflex::Decision::Accept(call) = decision {
                accepted_tool = Some(call.name);
            }
        } else {
            ctx.stats
                .lock()
                .unwrap()
                .t1_tools
                .push(format!("{transcript} => <no response>"));
        }
    }

    // --- TTS synth of the reply ---
    let reply = accepted_tool
        .clone()
        .map(|t| format!("ok, {t}"))
        .unwrap_or_else(|| "let me think about that".to_string());
    let synth = {
        let kokoro = ctx.kokoro();
        synth_kokoro(&kokoro, &reply, 0)
    };
    let first_audio_ms = eos.elapsed().as_secs_f64() * 1000.0;
    let mut s = ctx.stats.lock().unwrap();
    s.eos_first_audio.push(first_audio_ms);
    match synth {
        Some((_pcm, _rate, first_ms)) => s.tts_first.push(first_ms),
        None => s.errors += 1,
    }
    drop(s);

    transcript
}

// -------------------------------------------------------------- rss / cpu ps

fn ps_rss_kb(pid: u32) -> u64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn ps_cpu_pct(pid: u32) -> f64 {
    std::process::Command::new("ps")
        .args(["-o", "%cpu=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
}

/// PIDs of llama-server children started from our scratch engine dir. Matches
/// the scratch engine path so it can never hit the user's servers (8080/18140).
fn engine_pids() -> Vec<u32> {
    let scratch = engine::engines_dir().to_string_lossy().to_string();
    let out = std::process::Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output();
    let Ok(out) = out else { return Vec::new() };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pids = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.contains("llama-server") && line.contains(&scratch) {
            if let Some(pid) = line.split_whitespace().next().and_then(|p| p.parse().ok()) {
                pids.push(pid);
            }
        }
    }
    pids
}

#[derive(Clone)]
struct RssSample {
    t: f64,
    self_kb: u64,
    engine_kb: u64,
    cpu_self: f64,
    cpu_engine: f64,
}

// ------------------------------------------------------------------ the main

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let quick = std::env::args().any(|a| a == "--quick");
    let minutes: u64 = std::env::args()
        .position(|a| a == "--minutes")
        .and_then(|i| std::env::args().nth(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);

    std::panic::set_hook(Box::new(|info| {
        eprintln!("PANIC: {info}");
    }));

    let out = out_dir();
    std::fs::create_dir_all(&out)?;
    let models = models_dir();

    let stats = Arc::new(Mutex::new(Stats::default()));
    let rss_samples: Arc<Mutex<Vec<RssSample>>> = Arc::new(Mutex::new(Vec::new()));

    // --- engine manager (real EngineManager; scratch HOME keeps it off disk) ---
    let cfg = Arc::new(RwLock::new(config::XenonConfig::default()));
    {
        let mut w = cfg.write().await;
        w.reflex_enabled = true;
        w.reflex_model = MODEL_ID.to_string();
        w.reflex_licence_accepted.push(MODEL_ID.to_string());
        w.tts_model_dir = models
            .join("kokoro-multi-lang-v1_0")
            .to_string_lossy()
            .to_string();
        w.tts_kind = "kokoro".to_string();
        w.tts_speed = 1.0;
    }
    let mgr = engine::EngineManager::new(None, Some(cfg.clone()));

    let t_install = Instant::now();
    mgr.install(MODEL_ID, true).await?;
    eprintln!("engine install: {:.1} s", t_install.elapsed().as_secs_f64());

    let t_start = Instant::now();
    mgr.start().await?;
    wait_ready(&mgr, 0, Duration::from_secs(180)).await?;
    let cold_start = t_start.elapsed();

    // --- load models ---
    let vad = load_vad(&models.join("ggml-silero-v6.2.0.bin"))
        .ok_or_else(|| anyhow::anyhow!("VAD model missing"))?;
    let stt = load_whisper(&models.join("ggml-base.en.bin"))
        .ok_or_else(|| anyhow::anyhow!("STT model missing"))?;
    let tts_dir = models.join("kokoro-multi-lang-v1_0");
    let mut tts_cfg = tts::offline_tts_config(&tts_dir, tts::TtsKind::Kokoro);
    if let Ok(n) = std::env::var("XENON_TTS_THREADS") {
        if let Ok(n) = n.parse::<i32>() {
            tts_cfg.model.num_threads = n;
        }
    }
    let kokoro = sherpa_onnx::OfflineTts::create(&tts_cfg)
        .ok_or_else(|| anyhow::anyhow!("Kokoro model missing at {}", tts_dir.display()))?;
    // Pre-warm (one silent synth, discarded): the first measured synth is not
    // cold — matches the app's startup Preload.
    let _ = synth_kokoro(&kokoro, "ok.", 0);

    // --- warm-up the reflex prefix with the real tool schemas ---
    let calls = Arc::new(AtomicUsize::new(0));
    let stub_tools = Arc::new(build_stub_tools(calls.clone()));
    let profile = mgr.profile().await.expect("profile");
    let provider = reflex::provider(&profile);
    let t = Instant::now();
    reflex::warmup(provider.as_ref(), &profile.model, MODEL_ID, &stub_tools).await;
    let warmup_ms = t.elapsed().as_secs_f64() * 1000.0;

    let ctx = Ctx {
        vad: Arc::new(Mutex::new(vad)),
        stt: Arc::new(Mutex::new(stt)),
        kokoro: Arc::new(Mutex::new(kokoro)),
        provider,
        tools: stub_tools,
        cfg: cfg.clone(),
        profile: Arc::new(profile),
        stats: stats.clone(),
    };

    // --- generate 30 utterances with `say` -> 16 kHz f32 in memory ---
    let clip_dir = out.join("clips");
    std::fs::create_dir_all(&clip_dir)?;
    let clips = generate_clips(&clip_dir);
    eprintln!("generated {} clips", clips.len());

    // --- wake-word quick check (whisper STT + real match_wake) ---
    {
        let (wake_samples, _) = say_clip("hey xenon open safari", "Samantha");
        if !wake_samples.is_empty() {
            let vseg = vad_segments(&ctx, &wake_samples);
            stats.lock().unwrap().wake_total += 1;
            for (s, e) in &vseg {
                let e = (*e).min(wake_samples.len());
                let s = (*s).min(e);
                if e > s {
                    let tr = {
                        let stt = ctx.stt();
                        transcribe(&stt, &wake_samples[s..e])
                    };
                    if voice::match_wake(&tr, "hey xenon", 0.5).is_some() {
                        stats.lock().unwrap().wake_hits += 1;
                    }
                }
            }
        }
    }

    // --- phase 1: voice round trips ---
    let rss_timer = tokio::spawn(sample_rss(rss_samples.clone()));
    let started = Instant::now();
    run_round_trips(&ctx, &clips).await;

    // --- phase 2: concurrency (3 streams, up to 2 min; 20 s in --quick) ---
    let conc_secs = if quick { 20 } else { 120 };
    run_concurrency(conc_secs, &ctx, &clips).await;

    // --- phase 3: engine supervision (kill our child -> restart) ---
    run_supervision(&mgr, &ctx).await;

    // --- phase 4: soak for --minutes ---
    let soak_secs = if quick { 30 } else { minutes * 60 };
    run_soak(soak_secs, &ctx, &clips).await;

    // --- stop engine, finalize RSS ---
    rss_timer.abort();
    let _ = rss_timer.await;
    let _ = tokio::time::timeout(Duration::from_secs(10), mgr.shutdown()).await;

    // --- report ---
    let total_secs = started.elapsed().as_secs_f64();
    let rss = rss_samples.lock().unwrap().clone();
    let report = build_report(
        &stats.lock().unwrap(),
        &rss,
        cold_start,
        warmup_ms,
        total_secs,
    );
    write_outputs(&out, &report)?;

    eprintln!("\n{}", report.markdown);
    if !report.pass {
        eprintln!("BUDGETS: FAIL");
        std::process::exit(2);
    }
    eprintln!("BUDGETS: PASS");
    Ok(())
}

/// Wait for a *fresh* Running (ready counter > base). The ready counter ticks
/// on every start/restart, so this cannot mistake the pre-kill Running state
/// for a recovery.
async fn wait_ready(
    mgr: &engine::EngineManager,
    base: u64,
    timeout: Duration,
) -> anyhow::Result<()> {
    let mut rx = mgr.ready_rx();
    let deadline = Instant::now() + timeout;
    loop {
        let v = *rx.borrow_and_update();
        if v > base && matches!(mgr.status(), engine::Status::Running { .. }) {
            return Ok(());
        }
        if Instant::now() > deadline {
            anyhow::bail!(
                "engine ready counter did not advance past {base}: {:?}",
                mgr.status()
            );
        }
        // Enforce the deadline even while waiting for the next ready tick: a
        // sidecar that never becomes ready would otherwise block forever.
        match tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            rx.changed(),
        )
        .await
        {
            Err(_) => anyhow::bail!(
                "engine ready counter did not advance past {base}: {:?}",
                mgr.status()
            ),
            Ok(Err(_)) => anyhow::bail!("engine ready channel closed"),
            Ok(Ok(())) => {}
        }
    }
}

// ------------------------------------------------------------- clip generator

/// `say -o` -> AIFF -> afconvert 16 kHz mono f32 in memory.
fn say_clip(text: &str, voice: &str) -> (Vec<f32>, String) {
    let pid = std::process::id();
    let aiff = std::env::temp_dir().join(format!("xenon-stress-{pid}.aiff"));
    let wav = std::env::temp_dir().join(format!("xenon-stress-{pid}.wav"));
    let ok = std::process::Command::new("/usr/bin/say")
        .args(["-v", voice, "-o"])
        .arg(&aiff)
        .arg(text)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        let _ = std::process::Command::new("/usr/bin/afconvert")
            .args(["-f", "WAVE", "-d", "LEF32@16000", "-c", "1"])
            .arg(&aiff)
            .arg(&wav)
            .status();
    }
    let _ = std::fs::remove_file(&aiff);
    let samples = std::fs::read(&wav)
        .ok()
        .and_then(|b| parse_wav_f32(&b))
        .unwrap_or_default();
    let _ = std::fs::remove_file(&wav);
    (samples, text.to_string())
}

/// Minimal WAV reader: 16 kHz mono 32-bit float PCM.
fn parse_wav_f32(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut i = 12;
    while i + 8 <= bytes.len() {
        let id = &bytes[i..i + 4];
        let size = u32::from_le_bytes(bytes[i + 4..i + 8].try_into().ok()?) as usize;
        let body = i + 8;
        if id == b"fmt " {
            let bits = u16::from_le_bytes(bytes[body + 14..body + 16].try_into().ok()?);
            let channels = u16::from_le_bytes(bytes[body + 2..body + 4].try_into().ok()?);
            if bits != 32 || channels != 1 {
                return None;
            }
        }
        if id == b"data" {
            let end = (body + size).min(bytes.len());
            let mut out = Vec::with_capacity((end - body) / 4);
            for c in bytes[body..end].chunks_exact(4) {
                out.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
            }
            return Some(out);
        }
        i = body + size + (size & 1);
    }
    None
}

fn generate_clips(dir: &Path) -> Vec<(Vec<f32>, String, &'static str)> {
    std::fs::create_dir_all(dir).unwrap();
    let mut clips = Vec::new();
    for (i, (text, expected)) in UTTERANCES.iter().enumerate() {
        let voice = if i % 2 == 0 { "Samantha" } else { "Daniel" };
        let (pcm, _) = say_clip(text, voice);
        if pcm.is_empty() {
            continue;
        }
        // Pad 300 ms leading + 500 ms trailing silence so VAD has to segment.
        let mut padded = vec![0.0f32; (TARGET_RATE as usize * 3) / 10];
        padded.extend_from_slice(&pcm);
        padded.extend(std::iter::repeat(0.0f32).take(TARGET_RATE as usize / 2));
        let name = format!("{i:02}.f32");
        let _ = std::fs::write(dir.join(&name), pack_f32(&padded));
        let _ = std::fs::write(dir.join(format!("{i:02}.txt")), format!("{text}\n"));
        clips.push((padded, text.to_string(), *expected));
    }
    clips
}

fn pack_f32(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for &s in v {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

// ------------------------------------------------------------- phase drivers

async fn run_round_trips(ctx: &Ctx, clips: &[(Vec<f32>, String, &'static str)]) {
    for (i, (pcm, text, expected)) in clips.iter().enumerate() {
        let r = tokio::time::timeout(
            Duration::from_secs(120),
            round_trip(ctx, pcm, text, expected),
        )
        .await;
        if r.is_err() {
            ctx.stats.lock().unwrap().timeouts += 1;
            eprintln!("round-trip {i} timed out");
        }
    }
}

async fn run_concurrency(secs: u64, ctx: &Ctx, clips: &[(Vec<f32>, String, &'static str)]) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut handles = Vec::new();
    for stream in 0..3u32 {
        let ctx = ctx.clone();
        let clips: Vec<(Vec<f32>, String, &'static str)> = clips.to_vec();
        handles.push(tokio::spawn(async move {
            let mut idx = stream as usize;
            while Instant::now() < deadline {
                let (pcm, text, expected) = &clips[idx % clips.len()];
                let _ = tokio::time::timeout(
                    Duration::from_secs(60),
                    round_trip(&ctx, pcm, text, expected),
                )
                .await;
                idx += 3;
            }
        }));
    }
    for h in handles {
        let _ = h.await;
    }
}

async fn run_supervision(mgr: &engine::EngineManager, ctx: &Ctx) {
    // Kill OUR llama-server child (matched by scratch engine path) and time
    // the EngineManager restart -> Running.
    let pids = engine_pids();
    if pids.is_empty() {
        eprintln!("supervision: no engine pid found, skipping kill test");
        ctx.stats.lock().unwrap().errors += 1;
        return;
    }
    let pid = pids[0];
    let base = *mgr.ready_rx().borrow_and_update();
    eprintln!("supervision: killing our llama-server pid {pid}");
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();

    let t0 = Instant::now();
    let recovered = wait_ready(mgr, base, Duration::from_secs(180))
        .await
        .is_ok();
    let recovery = t0.elapsed();
    if recovered {
        eprintln!("supervision: recovered in {:.1} s", recovery.as_secs_f64());
        ctx.stats
            .lock()
            .unwrap()
            .restarts
            .push(recovery.as_secs_f64());
    } else {
        eprintln!("supervision: did NOT recover within 180 s");
        ctx.stats.lock().unwrap().errors += 1;
    }

    // idle-stop (what runtime::idle_stop_loop calls) then cold restart latency.
    let t_stop = Instant::now();
    mgr.stop().await;
    let idle_stop = t_stop.elapsed();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let base = *mgr.ready_rx().borrow_and_update();
    let t_cold = Instant::now();
    let _ = mgr.start().await;
    let cold = wait_ready(mgr, base, Duration::from_secs(180))
        .await
        .is_ok();
    let cold_restart = t_cold.elapsed();
    eprintln!(
        "supervision: idle-stop {:.2} s, cold restart {:.1} s (ok={cold})",
        idle_stop.as_secs_f64(),
        cold_restart.as_secs_f64()
    );
    if cold {
        ctx.stats
            .lock()
            .unwrap()
            .restarts
            .push(cold_restart.as_secs_f64());
    } else {
        ctx.stats.lock().unwrap().errors += 1;
    }
}

async fn run_soak(secs: u64, ctx: &Ctx, clips: &[(Vec<f32>, String, &'static str)]) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut i = 0usize;
    while Instant::now() < deadline {
        let (pcm, text, expected) = &clips[i % clips.len()];
        let r = tokio::time::timeout(
            Duration::from_secs(120),
            round_trip(ctx, pcm, text, expected),
        )
        .await;
        if r.is_err() {
            ctx.stats.lock().unwrap().timeouts += 1;
        }
        i += 1;
    }
}

async fn sample_rss(samples: Arc<Mutex<Vec<RssSample>>>) {
    let start = Instant::now();
    let self_pid = std::process::id();
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let pids = engine_pids();
        let engine_kb: u64 = pids.iter().map(|p| ps_rss_kb(*p)).sum();
        let engine_cpu: f64 = pids.iter().map(|p| ps_cpu_pct(*p)).sum();
        samples.lock().unwrap().push(RssSample {
            t: start.elapsed().as_secs_f64(),
            self_kb: ps_rss_kb(self_pid),
            engine_kb,
            cpu_self: ps_cpu_pct(self_pid),
            cpu_engine: engine_cpu,
        });
    }
}

// ------------------------------------------------------------------- reports

struct Report {
    markdown: String,
    pass: bool,
    t1_tools: Vec<String>,
}

fn build_report(
    stats: &Stats,
    rss: &[RssSample],
    cold_start: Duration,
    warmup_ms: f64,
    total_secs: f64,
) -> Report {
    let wer = if stats.wer.is_empty() {
        1.0
    } else {
        stats.wer.iter().sum::<f64>() / stats.wer.len() as f64
    };
    let t0_acc = if stats.t0_total == 0 {
        1.0
    } else {
        stats.t0_hits as f64 / stats.t0_total as f64
    };
    // Tool accuracy is measured only on T1 turns with a non-empty expected
    // tool (escalate turns are scored separately as E1 precision).
    let t1_scored = stats.t1_scored;
    let t1_acc = if t1_scored == 0 {
        1.0
    } else {
        stats.t1_correct as f64 / t1_scored as f64
    };
    let wake_acc = if stats.wake_total == 0 {
        1.0
    } else {
        stats.wake_hits as f64 / stats.wake_total as f64
    };

    let (rss_start, rss_peak, rss_end, growth_pct, cpu_avg) = match (rss.first(), rss.last()) {
        (Some(a), Some(b)) => {
            let peak = rss
                .iter()
                .map(|s| s.self_kb + s.engine_kb)
                .max()
                .unwrap_or(0);
            let start = a.self_kb + a.engine_kb;
            let end = b.self_kb + b.engine_kb;
            let growth = if start == 0 {
                0.0
            } else {
                (end as f64 - start as f64) / start as f64 * 100.0
            };
            let cpu = rss.iter().map(|s| s.cpu_self + s.cpu_engine).sum::<f64>()
                / rss.len().max(1) as f64;
            (start, peak, end, growth, cpu)
        }
        _ => (0, 0, 0, 0.0, 0.0),
    };

    // Budget checks (never loosen; report hardware failures with numbers).
    let eos_p50 = stats.eos_first_audio.p50();
    let eos_budget_ok = eos_p50 <= 1200.0;
    let t1_ok = t1_acc >= 0.90;
    let rss_ok = growth_pct.abs() < 5.0;
    let panics = stats.panics.load(Ordering::SeqCst);
    let panics_ok = panics == 0;
    let pass = t1_ok && rss_ok && panics_ok && eos_budget_ok;

    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let hostname = std::env::var("XENON_STRESS_HOST").unwrap_or_else(|_| "Mac Pro".into());
    let restarts = if stats.restarts.is_empty() {
        "n/a".to_string()
    } else {
        stats
            .restarts
            .iter()
            .map(|r| format!("{r:.1}s"))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut md = String::new();
    md.push_str(&format!(
        "| Stage | p50 ms | p95 ms | max ms | n |\n|---|---|---|---|---|\n\
         | VAD | {:.1} | {:.1} | {:.1} | {} |\n\
         | Whisper STT | {:.1} | {:.1} | {:.1} | {} |\n\
         | T0 intent | {:.3} | {:.3} | {:.3} | {} |\n\
         | T1 reflex | {:.1} | {:.1} | {:.1} | {} |\n\
         | Kokoro synth (first chunk) | {:.1} | {:.1} | {:.1} | {} |\n\
         | End-of-speech -> first audio | {:.1} | {:.1} | {:.1} | {} |\n",
        stats.vad.p50(),
        stats.vad.p95(),
        stats.vad.max(),
        stats.vad.samples.len(),
        stats.stt.p50(),
        stats.stt.p95(),
        stats.stt.max(),
        stats.stt.samples.len(),
        stats.t0.p50(),
        stats.t0.p95(),
        stats.t0.max(),
        stats.t0.samples.len(),
        stats.t1.p50(),
        stats.t1.p95(),
        stats.t1.max(),
        stats.t1.samples.len(),
        stats.tts_first.p50(),
        stats.tts_first.p95(),
        stats.tts_first.max(),
        stats.tts_first.samples.len(),
        stats.eos_first_audio.p50(),
        stats.eos_first_audio.p95(),
        stats.eos_first_audio.max(),
        stats.eos_first_audio.samples.len(),
    ));
    md.push_str(&format!(
        "\nAccuracies: WER {:.3} · T0 {:.1}% · T1 tool {:.1}% ({} scored / {} reflex) · wake {:.1}%\n",
        wer,
        t0_acc * 100.0,
        t1_acc * 100.0,
        t1_scored,
        stats.t1_total,
        wake_acc * 100.0,
    ));
    md.push_str(&format!(
        "\nEngine: cold start {:.2} s · warm-up {:.0} ms · restart/cold-restart: {restarts}\n",
        cold_start.as_secs_f64(),
        warmup_ms,
    ));
    md.push_str(&format!(
        "\nRSS start/peak/end: {} / {} / {} MB · growth {:+.2}% · avg CPU {:.1}%\n",
        rss_start / 1024,
        rss_peak / 1024,
        rss_end / 1024,
        growth_pct,
        cpu_avg,
    ));
    md.push_str(&format!(
        "\nErrors {} · timeouts {} · panics {} · total {:.0} s\n",
        stats.errors, stats.timeouts, panics, total_secs,
    ));
    md.push_str(&format!(
        "\nBudgets: reflex turn eos->first audio p50 {:.0} ms (<=1200) {} · T1 tool acc {:.1}% (>=90) {} · RSS growth {:+.2}% (<5) {} · panics {} (==0) {} · host {hostname} · {date}\n",
        eos_p50,
        if eos_budget_ok { "PASS" } else { "FAIL" },
        t1_acc * 100.0,
        if t1_ok { "PASS" } else { "FAIL" },
        growth_pct,
        if rss_ok { "PASS" } else { "FAIL" },
        panics,
        if panics_ok { "PASS" } else { "FAIL" },
    ));

    Report {
        markdown: md,
        pass,
        t1_tools: stats.t1_tools.clone(),
    }
}

fn write_outputs(out: &Path, report: &Report) -> anyhow::Result<()> {
    use std::io::Write;
    let md = out.join("local-stress-summary.md");
    std::fs::write(&md, &report.markdown)?;
    let json = json!({
        "pass": report.pass,
        "summary_markdown": report.markdown,
    });
    std::fs::write(
        out.join("local-stress-summary.json"),
        serde_json::to_string_pretty(&json)?,
    )?;
    std::fs::write(out.join("local-stress-t1.tsv"), report.t1_tools.join("\n"))?;
    let mut f = std::fs::File::create(out.join("local-stress-summary.tsv"))?;
    writeln!(f, "{}", report.markdown.replace('\n', "\t"))?;
    eprintln!("wrote {}", md.display());
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_wer_exact_and_empty() {
        assert_eq!(word_wer("open safari", "open safari"), 0.0);
        assert_eq!(word_wer("open safari", "open firefox"), 0.5);
        assert_eq!(word_wer("", ""), 0.0);
        assert_eq!(word_wer("open safari", ""), 1.0);
    }

    #[test]
    fn parse_wav_f32_roundtrip() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&3u16.to_le_bytes()); // float
        bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.extend_from_slice(&64000u32.to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&32u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        let samples = [1.0f32, -0.5, 0.25];
        bytes.extend_from_slice(&(samples.len() as u32 * 4).to_le_bytes());
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(parse_wav_f32(&bytes).unwrap(), samples.to_vec());
        assert!(parse_wav_f32(b"not a wav").is_none());
    }
}
