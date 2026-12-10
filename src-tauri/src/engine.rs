//! Reflex engine manager (spec §4.2, ADR-0009).
//!
//! Downloads (resumable, SHA-256 verified), extracts and supervises the
//! managed `llama-server` sidecar, runs a warm-up request, and exposes the
//! sidecar as the hidden in-memory provider profile `reflex-local`.
//!
//! The latency gate (§7) is issue #7: this module only exposes the hooks
//! ([`CpuProfile`], [`gate_required`], the warm-up tok/s on [`Status`]).

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex};

use crate::config::XenonConfig;
#[cfg(test)]
use crate::provider::{ChatMessage, ChatRequest, ChatRole, OpenAICompatProvider, Provider};
use crate::ui::ArcRwLockConfig;

/// Tauri event carrying download progress to the UI.
pub const DOWNLOAD_EVENT: &str = "reflex://download";

/// Name of the hidden provider profile registered while the engine runs.
#[allow(dead_code)]
pub const PROVIDER_NAME: &str = "reflex-local";

const MAX_LOG: u64 = 5 * 1024 * 1024;

// ---------------------------------------------------------------- CPU profile

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CpuProfile {
    Apple,
    X86Avx2,
    X86Avx,
}

impl CpuProfile {
    pub fn name(self) -> &'static str {
        match self {
            CpuProfile::Apple => "apple",
            CpuProfile::X86Avx2 => "x86-avx2",
            CpuProfile::X86Avx => "x86-avx",
        }
    }
    /// Engine pack architecture key used in the manifest / pack filename.
    pub fn pack_arch(self) -> &'static str {
        match self {
            CpuProfile::Apple => "arm64",
            _ => "x86_64",
        }
    }
}

/// Detect the CPU profile. Pure mapping (injectable inputs) is
/// [`detect_from`]; this reads the real machine.
pub fn detect() -> CpuProfile {
    detect_from(std::env::consts::ARCH, cpu_has_avx2())
}

/// x86_64 + AVX2 → `X86Avx2`; x86_64 without → `X86Avx`; everything else
/// (aarch64) → `Apple`.
pub(crate) fn detect_from(arch: &str, avx2: bool) -> CpuProfile {
    match arch {
        "x86_64" if avx2 => CpuProfile::X86Avx2,
        "x86_64" => CpuProfile::X86Avx,
        _ => CpuProfile::Apple,
    }
}

#[cfg(target_arch = "x86_64")]
fn cpu_has_avx2() -> bool {
    // `is_x86_feature_detected!` is the reliable path; the sysctl is the
    // spec-mandated cross-check (machdep.cpu.leaf7_features, bit 5 = AVX2).
    is_x86_feature_detected!("avx2") || sysctl_leaf7_avx2()
}
#[cfg(not(target_arch = "x86_64"))]
fn cpu_has_avx2() -> bool {
    false
}

#[cfg(target_arch = "x86_64")]
fn sysctl_leaf7_avx2() -> bool {
    use std::ffi::CString;
    let Ok(name) = CString::new("machdep.cpu.leaf7_features") else {
        return false;
    };
    let mut buf = [0u8; 256];
    let mut len = buf.len() as libc::size_t;
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return false;
    }
    let s = String::from_utf8_lossy(&buf[..len - 1]).trim().to_lowercase();
    let hex = s.strip_prefix("0x").unwrap_or(&s);
    u64::from_str_radix(hex, 16).map(|v| v & (1 << 5) != 0).unwrap_or(false)
}

/// Physical core count (`hw.physicalcpu`), for `-t` on x86_64 and whisper.
pub(crate) fn physical_cores() -> Option<u32> {
    use std::ffi::CString;
    let name = CString::new("hw.physicalcpu").ok()?;
    let mut n: u32 = 0;
    let mut len = std::mem::size_of::<u32>() as libc::size_t;
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut n as *mut u32 as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && n > 0).then_some(n)
}

// ------------------------------------------------------------------- manifest

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub engine: EngineManifest,
    /// CPU profiles whose default model needs the §7 latency gate.
    #[serde(default)]
    #[allow(dead_code)]
    pub gate_required_profiles: Vec<String>,
    pub models: Vec<ModelEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineManifest {
    pub tag: String,
    /// Minimum llama.cpp build with LFM3 support (informational).
    #[serde(default)]
    #[allow(dead_code)]
    pub min_tag: String,
    pub assets: std::collections::BTreeMap<String, AssetEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetEntry {
    pub url: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub name: String,
    pub file: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub size: u64,
    pub licence: String,
    #[allow(dead_code)]
    pub licence_url: String,
    #[serde(default)]
    pub requires_accept: bool,
    #[serde(default)]
    pub default: bool,
}

pub fn manifest() -> Manifest {
    // Single source of truth: pack-manifest.json (schema 2). The legacy
    // reflex-models.json asset has been removed; nothing reads it.
    let pack = crate::pack::bundled_manifest();
    Manifest {
        engine: pack.engine.clone(),
        gate_required_profiles: pack.gate_required_profiles.clone(),
        models: pack
            .components
            .iter()
            .filter(|c| c.kind == crate::pack::Kind::Reflex)
            .map(crate::pack::Component::to_model_entry)
            .collect(),
    }
}

/// Resolve the model for the current CPU profile: config `reflex_model` when
/// set, else the manifest default.
pub fn selected_model(cfg: Option<&XenonConfig>) -> ModelEntry {
    resolve_model(&manifest(), cfg)
}

fn resolve_model(man: &Manifest, cfg: Option<&XenonConfig>) -> ModelEntry {
    let want = cfg
        .map(|c| c.reflex_model.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            man.models
                .iter()
                .find(|m| m.default)
                .map(|m| m.id.clone())
                .unwrap_or_default()
        });
    man.models
        .iter()
        .find(|m| m.id == want)
        .cloned()
        .unwrap_or_else(|| panic!("reflex model {want} not in manifest"))
}

/// §7 hook (gate itself is issue #7): true when the current CPU profile must
/// run the latency gate before trusting the default model.
#[allow(dead_code)]
pub fn gate_required() -> bool {
    manifest()
        .gate_required_profiles
        .iter()
        .any(|p| p == detect().name())
}

// ---------------------------------------------------------------------- paths

pub fn engines_dir() -> PathBuf {
    crate::config::app_data_dir().join("engines")
}
pub fn models_dir() -> PathBuf {
    crate::config::app_data_dir().join("models").join("reflex")
}
fn logs_dir() -> PathBuf {
    crate::config::app_data_dir().join("logs")
}
pub fn engine_log() -> PathBuf {
    logs_dir().join("engine.log")
}

/// Installed engine tag (dir under `engines/` containing `bin/llama-server`).
pub fn installed_engine() -> Option<String> {
    let dir = engines_dir();
    let mut tags: Vec<String> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|t| find_bin(&dir.join(t)).is_some())
        .collect();
    tags.sort();
    tags.pop()
}

/// Locate `bin/llama-server` inside an extracted pack dir.
pub(crate) fn find_bin(engine_dir: &Path) -> Option<PathBuf> {
    let direct = engine_dir.join("bin").join("llama-server");
    if direct.exists() {
        return Some(direct);
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(engine_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.into_iter().find_map(|d| {
        let b = d.join("bin").join("llama-server");
        b.exists().then_some(b)
    })
}

// --------------------------------------------------------------------- status

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Status {
    NotInstalled,
    Downloading { pct: u8 },
    Starting,
    Running { port: u16, tok_s: Option<f32> },
    Failed { err: String },
    Stopped,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Status::NotInstalled => write!(f, "not installed"),
            Status::Downloading { pct } => write!(f, "downloading ({pct}%)"),
            Status::Starting => write!(f, "starting"),
            Status::Running { port, tok_s } => match tok_s {
                Some(t) => write!(f, "running on 127.0.0.1:{port} ({t:.1} tok/s)"),
                None => write!(f, "running on 127.0.0.1:{port}"),
            },
            Status::Failed { err } => write!(f, "failed: {err}"),
            Status::Stopped => write!(f, "stopped"),
        }
    }
}

// ------------------------------------------------------------------ supervisor

/// A spawned llama-server. Injectable so tests can drive the supervisor
/// without a real engine pack.
#[async_trait]
pub(crate) trait EngineChild: Send + Sync {
    #[allow(dead_code)]
    fn id(&self) -> Option<u32>;
    async fn kill(&self) -> Result<()>;
    /// Resolves with the exit code when the process ends.
    async fn wait(&self) -> i32;
}

#[derive(Clone)]
pub(crate) struct SpawnSpec {
    pub bin: PathBuf,
    pub gguf: PathBuf,
    pub port: u16,
    pub threads: Option<u32>,
    pub device_none: bool,
    pub lib: Option<PathBuf>,
    pub log: PathBuf,
}

pub(crate) type SpawnFn = Arc<dyn Fn(SpawnSpec) -> Result<Box<dyn EngineChild>, String> + Send + Sync>;

#[derive(Debug, Clone)]
pub(crate) struct SupervisorCfg {
    pub health_timeout: Duration,
    pub restart_base: Duration,
    pub max_restarts: usize,
    pub window: Duration,
}
impl Default for SupervisorCfg {
    fn default() -> Self {
        Self {
            health_timeout: Duration::from_secs(60),
            restart_base: Duration::from_secs(2),
            max_restarts: 5,
            window: Duration::from_secs(600),
        }
    }
}

struct TokioChild(Mutex<tokio::process::Child>);

#[async_trait]
impl EngineChild for TokioChild {
    fn id(&self) -> Option<u32> {
        self.0.try_lock().ok().and_then(|c| c.id())
    }
    async fn kill(&self) -> Result<()> {
        let mut c = self.0.lock().await;
        c.kill().await?;
        Ok(())
    }
    async fn wait(&self) -> i32 {
        let mut c = self.0.lock().await;
        match c.wait().await {
            Ok(s) => s.code().unwrap_or(-1),
            Err(_) => -1,
        }
    }
}

impl Drop for TokioChild {
    fn drop(&mut self) {
        // Kill only the PID we spawned; never anything else.
        if let Ok(mut c) = self.0.try_lock() {
            let _ = c.start_kill();
        }
    }
}

fn rotate_log(path: &Path, max: u64) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > max {
            let mut one = path.as_os_str().to_os_string();
            one.push(".1");
            let _ = std::fs::remove_file(&one);
            let _ = std::fs::rename(path, one);
        }
    }
}

fn real_spawn(spec: SpawnSpec) -> Result<Box<dyn EngineChild>, String> {
    if let Some(parent) = spec.log.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create log dir: {e}"))?;
    }
    rotate_log(&spec.log, MAX_LOG);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&spec.log)
        .map_err(|e| format!("open engine log: {e}"))?;
    let mut cmd = tokio::process::Command::new(&spec.bin);
    cmd.arg("-m")
        .arg(&spec.gguf)
        .arg("-c")
        .arg("4096")
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(spec.port.to_string())
        .arg("--jinja")
        .arg("--cache-reuse")
        .arg("256");
    if spec.device_none {
        cmd.arg("--device").arg("none");
    }
    if let Some(t) = spec.threads {
        cmd.arg("-t").arg(t.to_string());
    }
    if let Some(lib) = &spec.lib {
        let existing = std::env::var("DYLD_LIBRARY_PATH").unwrap_or_default();
        let joined = if existing.is_empty() {
            lib.display().to_string()
        } else {
            format!("{}:{existing}", lib.display())
        };
        cmd.env("DYLD_LIBRARY_PATH", joined);
    }
    cmd.stdout(std::process::Stdio::from(
        log.try_clone().map_err(|e| format!("clone log: {e}"))?,
    ))
    .stderr(std::process::Stdio::from(log));
    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn llama-server: {e}"))?;
    Ok(Box::new(TokioChild(Mutex::new(child))))
}

/// Pick a free loopback port (bind :0, read, drop).
fn pick_free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind :0")
        .local_addr()
        .expect("local_addr")
        .port()
}

async fn poll_health(port: u16, timeout: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    let start = std::time::Instant::now();
    loop {
        if *stop.borrow() {
            return false;
        }
        if start.elapsed() > timeout {
            return false;
        }
        if let Ok(r) = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
        {
            if r.status().as_u16() == 200 {
                return true;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
            _ = stop.changed() => {}
        }
    }
}

struct Inner {
    /// std Mutex: status is only ever locked for a single statement (no
    /// await while held), so sync locking is safe from both async and CLI
    /// (main-thread) contexts — no `blocking_*` needed anywhere.
    status: std::sync::Mutex<Status>,
    running: Mutex<Option<(u16, String)>>, // (port, model file stem)
    stop_tx: watch::Sender<bool>,
    /// Incremented every time the child reaches Running (port + model stem
    /// latched in `running`). The runtime subscribes to send the reflex
    /// warm-up (real tool schemas) after each start/restart.
    ready_tx: watch::Sender<u64>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    app: Option<tauri::AppHandle>,
    config: Option<ArcRwLockConfig>,
    spawn: SpawnFn,
    sup: SupervisorCfg,
    /// Manifest in use. Production: embedded `manifest()`. Tests: injected
    /// (placeholder shas, local URLs) so nothing can reach the network.
    manifest: Manifest,
    /// Monotonic clock of the most recent turn (reflex idle-stop, issue #14).
    last_turn: std::sync::Mutex<std::time::Instant>,
}

async fn supervise(
    inner: Arc<Inner>,
    mut stop: watch::Receiver<bool>,
    spec: SpawnSpec,
    model_stem: String,
) {
    let mut restarts: Vec<std::time::Instant> = Vec::new();
    let outcome;
    loop {
        if *stop.borrow() {
            outcome = Status::Stopped;
            break;
        }
        let spec = SpawnSpec { port: pick_free_port(), ..spec.clone() };
        let child = match (inner.spawn)(spec.clone()) {
            Ok(c) => c,
            Err(e) => {
                outcome = Status::Failed { err: e };
                break;
            }
        };
        *inner.status.lock().unwrap() = Status::Starting;

        if !poll_health(spec.port, inner.sup.health_timeout, &mut stop).await {
            let _ = child.kill().await;
            if *stop.borrow() {
                outcome = Status::Stopped;
                break;
            }
            log::warn!("llama-server did not become healthy; restarting");
        } else {
            *inner.running.lock().await = Some((spec.port, model_stem.clone()));
            *inner.status.lock().unwrap() = Status::Running { port: spec.port, tok_s: None };
            // Signal the runtime to send the reflex warm-up (real prefix).
            inner.ready_tx.send_modify(|n| *n += 1);
            let code = tokio::select! {
                c = child.wait() => c,
                _ = stop.changed() => {
                    let _ = child.kill().await;
                    outcome = Status::Stopped;
                    break;
                }
            };
            *inner.running.lock().await = None;
            if *stop.borrow() {
                outcome = Status::Stopped;
                break;
            }
            log::warn!("llama-server exited (code {code}); restarting");
        }

        // Restart budget: max N restarts per window, then Failed.
        let now = std::time::Instant::now();
        restarts.retain(|t| now.duration_since(*t) < inner.sup.window);
        if restarts.len() >= inner.sup.max_restarts {
            outcome = Status::Failed {
                err: format!(
                    "engine crashed {} times in {} min; giving up",
                    restarts.len(),
                    inner.sup.window.as_secs() / 60
                ),
            };
            break;
        }
        restarts.push(now);
        let backoff = inner
            .sup
            .restart_base
            .saturating_mul(1 << (restarts.len() - 1).min(4));
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = stop.changed() => {}
        }
    }
    *inner.running.lock().await = None;
    *inner.status.lock().unwrap() = outcome;
}

// ------------------------------------------------------------------- manager

pub struct EngineManager {
    inner: Arc<Inner>,
}

impl EngineManager {
    pub fn new(app: Option<tauri::AppHandle>, config: Option<ArcRwLockConfig>) -> Arc<Self> {
        Self::with_parts(app, config, Arc::new(real_spawn), SupervisorCfg::default())
    }

    pub(crate) fn with_parts(
        app: Option<tauri::AppHandle>,
        config: Option<ArcRwLockConfig>,
        spawn: SpawnFn,
        sup: SupervisorCfg,
    ) -> Arc<Self> {
        Self::with_manifest(app, config, spawn, sup, manifest())
    }

    /// Test seam: inject a manifest (placeholder shas / local URLs).
    pub(crate) fn with_manifest(
        app: Option<tauri::AppHandle>,
        config: Option<ArcRwLockConfig>,
        spawn: SpawnFn,
        sup: SupervisorCfg,
        manifest: Manifest,
    ) -> Arc<Self> {
        let initial = if installed_engine().is_some() {
            Status::Stopped
        } else {
            Status::NotInstalled
        };
        Arc::new(Self {
            inner: Arc::new(Inner {
                status: std::sync::Mutex::new(initial),
                running: Mutex::new(None),
                stop_tx: watch::channel(false).0,
                ready_tx: watch::channel(0u64).0,
                task: Mutex::new(None),
                app,
                config,
                spawn,
                sup,
                manifest,
                last_turn: std::sync::Mutex::new(std::time::Instant::now()),
            }),
        })
    }

    pub fn status(&self) -> Status {
        self.inner.status.lock().unwrap().clone()
    }

    /// Mark a conversation turn now (reflex idle-stop timer resets).
    pub fn note_turn(&self) {
        *self.inner.last_turn.lock().unwrap() = std::time::Instant::now();
    }

    /// When the most recent turn happened (manager construction if none yet).
    pub fn last_turn(&self) -> std::time::Instant {
        *self.inner.last_turn.lock().unwrap()
    }

    /// Test seam: an engine that reports Running at *port* with *model* as the
    /// model file stem, so the reflex branch of `run_turn_full` runs end-to-end
    /// against a local mock OpenAI server. Never used in production.
    #[cfg(test)]
    pub async fn test_running(port: u16, model: &str) -> Arc<Self> {
        let mgr = Self::with_parts(None, None, Arc::new(|_| unreachable!("test spawn")), SupervisorCfg::default());
        *mgr.inner.status.lock().unwrap() = Status::Running { port, tok_s: None };
        *mgr.inner.running.lock().await = Some((port, model.to_string()));
        mgr
    }

    /// Subscribe to engine-ready notifications (each start/restart).
    pub fn ready_rx(&self) -> watch::Receiver<u64> {
        self.inner.ready_tx.subscribe()
    }

    /// The hidden `reflex-local` profile while Running; `None` otherwise.
    /// Never persisted to config.json, never in the provider list.
    #[allow(dead_code)]
    pub async fn profile(&self) -> Option<crate::config::ProviderProfile> {
        let (port, model) = self.inner.running.lock().await.clone()?;
        Some(crate::config::ProviderProfile {
            name: PROVIDER_NAME.to_string(),
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: None,
            model,
            vision_model: String::new(),
            supports_tools: true,
            supports_vision: false,
            temperature: Some(0.0),
        })
    }

    fn emit_progress(&self, what: &str, pct: u8, done: bool) {
        if let Some(app) = &self.inner.app {
            use tauri::Emitter;
            let _ = app.emit(
                DOWNLOAD_EVENT,
                serde_json::json!({ "what": what, "pct": pct, "done": done }),
            );
        }
    }

    /// Download (or take from `XENON_ENGINE_PACK`) + extract the engine pack
    /// and fetch the model GGUF (or take `XENON_REFLEX_GGUF`).
    pub async fn install(&self, model_id: &str, accept_licence: bool) -> Result<()> {
        let man = &self.inner.manifest;
        let model = if model_id.is_empty() {
            man.models
                .iter()
                .find(|m| m.default)
                .cloned()
                .ok_or_else(|| anyhow!("manifest has no default model"))?
        } else {
            man.models
                .iter()
                .find(|m| m.id == model_id)
                .cloned()
                .ok_or_else(|| anyhow!("unknown reflex model '{model_id}'"))?
        };
        if model.requires_accept && !accept_licence {
            bail!(
                "the {} must be accepted before downloading {}",
                model.licence,
                model.name
            );
        }

        // --- engine pack ---
        let tag = man.engine.tag.clone();
        let engine_dir = engines_dir().join(&tag);
        if find_bin(&engine_dir).is_none() {
            std::fs::create_dir_all(&engine_dir)?;
            *self.inner.status.lock().unwrap() = Status::Downloading { pct: 0 };
            let arch = detect().pack_arch();
            let pack_path = engines_dir().join(format!("xenon-engine-{tag}-{arch}.tar.gz"));
            if let Some(local) = dev_override("XENON_ENGINE_PACK") {
                std::fs::copy(&local, &pack_path)?;
                // Verify against the sibling .sha256 when it holds a real hash.
                if sibling_real_sha(&local) {
                    let sum = std::fs::read_to_string(PathBuf::from(format!(
                        "{}.sha256",
                        local.display()
                    )))?;
                    let expected = sum.split_whitespace().next().unwrap_or("");
                    verify_sha(&pack_path, expected)?;
                }
            } else {
                let asset = man
                    .engine
                    .assets
                    .get(arch)
                    .ok_or_else(|| anyhow!("no engine asset for arch {arch}"))?;
                // Integrity: never install without a real checksum.
                require_real_sha(&asset.sha256, "engine pack")?;
                download_verified(&asset.url, &pack_path, Some(&asset.sha256), &mut |w, t| {
                    self.emit_progress("engine", download_pct(w, t), false);
                })
                .await?;
            }
            extract_tar_gz(&pack_path, &engine_dir)?;
            strip_quarantine(&engine_dir);
            if let Some(bin) = find_bin(&engine_dir) {
                make_executable(&bin);
            }
            let _ = std::fs::remove_file(&pack_path);
        }

        // --- model ---
        let model_path = models_dir().join(&model.file);
        if !model_path.exists() {
            std::fs::create_dir_all(models_dir())?;
            if let Some(local) = dev_override("XENON_REFLEX_GGUF") {
                std::fs::copy(&local, &model_path)?;
            } else {
                require_real_sha(&model.sha256, "model")?;
                download_verified(&model.url, &model_path, Some(&model.sha256), &mut |w, t| {
                    self.emit_progress("model", download_pct(w, t), false);
                })
                .await?;
            }
        }
        self.emit_progress("model", 100, true);

        // --- licence acceptance (persisted) ---
        if model.requires_accept && accept_licence {
            if let Some(cfg) = &self.inner.config {
                let mut w = cfg.write().await;
                if !w.reflex_licence_accepted.contains(&model.id) {
                    w.reflex_licence_accepted.push(model.id.clone());
                }
                let _ = w.save();
            }
        }

        *self.inner.status.lock().unwrap() = Status::Stopped;
        Ok(())
    }

    pub async fn remove(&self) -> Result<()> {
        self.stop().await;
        let tag = self.inner.manifest.engine.tag.clone();
        let _ = std::fs::remove_dir_all(engines_dir().join(&tag));
        for m in &self.inner.manifest.models {
            let _ = std::fs::remove_file(models_dir().join(&m.file));
        }
        *self.inner.status.lock().unwrap() = Status::NotInstalled;
        Ok(())
    }

    pub async fn start(&self) -> Result<()> {
        let model = match &self.inner.config {
            Some(c) => resolve_model(&self.inner.manifest, Some(&*c.read().await)),
            None => resolve_model(&self.inner.manifest, None),
        };
        // Licence gate (config-backed; dev env override skips the download
        // but not the acceptance requirement).
        if model.requires_accept {
            // Config-less manager (CLI / tests / dev override): no gate.
            let accepted = match &self.inner.config {
                Some(c) => c.read().await.reflex_licence_accepted.contains(&model.id),
                // Config-less manager (CLI / tests): start() never downloads,
                // so no gate.
                None => true,
            };
            if !accepted {
                bail!(
                    "{} not accepted — accept the {} in Settings → Reflex first",
                    model.name,
                    model.licence
                );
            }
        }
        let tag = self.inner.manifest.engine.tag.clone();
        let engine_dir = engines_dir().join(&tag);
        let bin = find_bin(&engine_dir)
            .ok_or_else(|| anyhow!("engine not installed — download it first"))?;
        let gguf = models_dir().join(&model.file);
        if !gguf.exists() {
            bail!("model {} not downloaded", model.file);
        }

        let mut task = self.inner.task.lock().await;
        if task.is_some() {
            bail!("engine already running");
        }
        let spec = SpawnSpec {
            lib: bin
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.join("lib"))
                .filter(|p| p.exists()),
            bin,
            gguf,
            port: 0,
            threads: match detect() {
                CpuProfile::Apple => None,
                _ => physical_cores(),
            },
            device_none: !matches!(detect(), CpuProfile::Apple),
            log: engine_log(),
        };
        let model_stem = model
            .file
            .strip_suffix(".gguf")
            .unwrap_or(&model.file)
            .to_string();
        let _ = self.inner.stop_tx.send_replace(false);
        let stop = self.inner.stop_tx.subscribe();
        let inner = self.inner.clone();
        *task = Some(tokio::spawn(async move {
            supervise(inner, stop, spec, model_stem).await;
        }));
        Ok(())
    }

    pub async fn stop(&self) {
        let _ = self.inner.stop_tx.send(true);
        let handle = self.inner.task.lock().await.take();
        if let Some(h) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(5), h).await;
        }
        let mut st = self.inner.status.lock().unwrap();
        if !matches!(*st, Status::Failed { .. } | Status::NotInstalled) {
            *st = Status::Stopped;
        }
    }

    /// App-quit hook: stop the supervisor and kill the child.
    pub async fn shutdown(&self) {
        self.stop().await;
    }
}

fn download_pct(written: u64, total: u64) -> u8 {
    written
        .checked_mul(100)
        .and_then(|v| v.checked_div(total))
        .map(|p| p as u8)
        .unwrap_or(0)
}

/// Dev overrides (`XENON_ENGINE_PACK` / `XENON_REFLEX_GGUF`) are honoured
/// only in debug builds, or when a real (64-hex) `.sha256` sits next to the
/// file — a release build can never be pointed at an unverified pack.
fn dev_override(var: &str) -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var(var).ok()?);
    (cfg!(debug_assertions) || sibling_real_sha(&p)).then_some(p)
}

/// A real sha256: 64 hex chars, not a placeholder (all-same-char or the
/// classic `0123456789abcdef` repetition).
fn is_real_sha256(sha: &str) -> bool {
    let s = sha.trim();
    if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    let first = lower.as_bytes()[0];
    if lower.as_bytes().iter().all(|&b| b == first) {
        return false;
    }
    lower != "0123456789abcdef".repeat(4)
}

/// True when `<path>.sha256` exists and holds a real (non-placeholder) digest.
fn sibling_real_sha(p: &Path) -> bool {
    let Ok(s) = std::fs::read_to_string(PathBuf::from(format!("{}.sha256", p.display()))) else {
        return false;
    };
    let h = s.split_whitespace().next().unwrap_or("");
    is_real_sha256(h)
}

/// Refuse to install when the manifest checksum is missing/placeholder.
fn require_real_sha(sha: &str, what: &str) -> Result<()> {
    if !is_real_sha256(sha) {
        bail!("{what} checksum missing from manifest");
    }
    Ok(())
}

// ------------------------------------------------------------------ downloads

#[cfg(test)]
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn verify_sha(path: &Path, expected: &str) -> Result<()> {
    let got = sha256_hex_of(path)?;
    if got != expected {
        bail!("sha256 mismatch: expected {expected}, got {got}");
    }
    Ok(())
}

/// SHA-256 hex of a file (streaming).
pub fn sha256_hex_of(path: &Path) -> Result<String> {
    use sha2::Digest;
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 128 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Resumable download (`.part` + `Range`), SHA-256 verified; the `.part` is
/// removed on any failure and renamed only after it verifies.
pub(crate) async fn download_verified(
    url: &str,
    dest: &Path,
    expected: Option<&str>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<()> {
    download_verified_cancellable(url, dest, expected, progress, &|| false).await
}

/// Cancellable variant. `cancel` polled per chunk; on cancellation the
/// `.part` is KEPT (so the next call resumes with `Range`) and the error
/// string is [`crate::pack::CANCELLED`].
///
/// Stall detection: a stream that produces no bytes for [`STALL_SECS`] is
/// aborted and retried with Range resume up to [`STALL_MAX_ATTEMPTS`] times
/// with exponential backoff ([`stall_backoff`]); then it fails visibly.
pub(crate) async fn download_verified_cancellable(
    url: &str,
    dest: &Path,
    expected: Option<&str>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
    cancel: &(dyn Fn() -> bool + Send + Sync),
) -> Result<()> {
    download_verified_cancellable_with_partial(url, dest, expected, progress, cancel, ".part").await
}

/// Same verified atomic download as [`download_verified_cancellable`], with a
/// per-file partial suffix. `kind=duplex` uses `.partial`; other packs retain
/// `.part`. The `.partial`/`.part` is renamed only after SHA-256 verifies.
pub(crate) async fn download_verified_cancellable_partial(
    url: &str,
    dest: &Path,
    expected: Option<&str>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
    cancel: &(dyn Fn() -> bool + Send + Sync),
) -> Result<()> {
    download_verified_cancellable_with_partial(url, dest, expected, progress, cancel, ".partial")
        .await
}

async fn download_verified_cancellable_with_partial(
    url: &str,
    dest: &Path,
    expected: Option<&str>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
    cancel: &(dyn Fn() -> bool + Send + Sync),
    partial_suffix: &str,
) -> Result<()> {
    use futures_util::StreamExt;
    use std::io::{Seek, SeekFrom, Write};

    let mut part = dest.as_os_str().to_os_string();
    part.push(partial_suffix);
    let part = PathBuf::from(part);

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&part)?;
    // Resume from an existing `.part` (previous interrupted / cancelled run).
    let mut written: u64 = file.metadata().map(|m| m.len()).unwrap_or(0);
    file.seek(SeekFrom::End(0))?;
    // Already-present `.part` bytes count as done in total-progress math.
    if written > 0 {
        progress(written, 0);
    }
    let mut total: u64 = 0;
    let mut attempt: u32 = 0;
    let cancelled_msg = crate::pack::CANCELLED.to_string();

    let result = async {
        loop {
            if cancel() {
                file.flush()?;
                bail!("{cancelled_msg}");
            }
            let client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .build()?;
            let mut req = client.get(url);
            if written > 0 {
                req = req.header(reqwest::header::RANGE, format!("bytes={written}-"));
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    if attempt < 3 {
                        attempt += 1;
                        log::warn!("download attempt {attempt} failed: {e}; resuming");
                        continue;
                    }
                    bail!("download failed: {e}");
                }
            };
            let status = resp.status();
            if status == reqwest::StatusCode::PARTIAL_CONTENT {
                file.set_len(written)?;
                file.seek(SeekFrom::Start(written))?;
                if let Some(v) = resp.headers().get(reqwest::header::CONTENT_RANGE) {
                    if let Some(s) = v.to_str().ok().and_then(|v| v.split('/').nth(1)) {
                        total = s.parse().unwrap_or(0);
                    }
                }
            } else if status.is_success() {
                if written > 0 {
                    log::warn!("server ignored Range (HTTP {status}); restarting download");
                }
                file.set_len(0)?;
                file.seek(SeekFrom::Start(0))?;
                written = 0;
                total = resp.content_length().unwrap_or(0);
            } else {
                bail!("download failed: HTTP {status}");
            }

            let mut failed: Option<String> = None;
            let mut was_cancelled = false;
            let mut stalled = false;
            let mut stream = resp.bytes_stream();
            let mut last_progress = std::time::Instant::now();
            loop {
                match tokio::time::timeout(
                    std::time::Duration::from_millis(STALL_CHECK_MS),
                    stream.next(),
                )
                .await
                {
                    Ok(Some(chunk)) => {
                        if cancel() {
                            was_cancelled = true;
                            break;
                        }
                        match chunk {
                            Ok(c) => {
                                if let Err(e) = file.write_all(&c) {
                                    failed = Some(e.to_string());
                                    break;
                                }
                                written += c.len() as u64;
                                last_progress = std::time::Instant::now();
                                progress(written, total);
                            }
                            Err(e) => {
                                failed = Some(format!("download body failed: {e}"));
                                break;
                            }
                        }
                    }
                    Ok(None) => break, // stream finished
                    Err(_) => {
                        // timeout tick: check stall + cancellation
                        if cancel() {
                            was_cancelled = true;
                            break;
                        }
                        if is_stalled(0, last_progress.elapsed().as_millis() as u64, STALL_SECS * 1000) {
                            stalled = true;
                            break;
                        }
                    }
                }
            }
            if was_cancelled {
                file.flush()?;
                bail!("{cancelled_msg}");
            }
            let mut attempt_failed: Option<String> = failed;
            if stalled && attempt_failed.is_none() {
                attempt_failed = Some(format!("stalled: no bytes for {STALL_SECS}s"));
            }
            if let Some(e) = attempt_failed {
                // `attempt` counts retries used; stalled downloads get
                // STALL_MAX_ATTEMPTS retries, other body errors get 3.
                let can_retry = if stalled {
                    stall_should_retry(stalled, attempt + 1)
                } else {
                    attempt < 3
                };
                if can_retry {
                    attempt += 1;
                    file.flush()?;
                    let delay = stall_backoff(attempt);
                    log::warn!("download attempt {attempt} failed: {e}; retry in {}ms at {written}", delay.as_millis());
                    tokio::time::sleep(delay).await;
                    continue;
                }
                bail!("{e}");
            }
            // Stream ended cleanly. If the server closed early, treat as a
            // retryable break when we know `total`.
            file.flush()?;
            if total > 0 && written < total {
                if attempt < 3 {
                    attempt += 1;
                    log::warn!("download ended early at {written}/{total}; retry in {}ms", stall_backoff(attempt).as_millis());
                    tokio::time::sleep(stall_backoff(attempt)).await;
                    continue;
                }
                bail!("download truncated at {written}/{total}");
            }
            break;
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    if let Err(e) = result {
        // Keep the `.part` on cancellation so the next run resumes; remove it
        // on any other failure.
        if e.to_string() != cancelled_msg {
            let _ = std::fs::remove_file(&part);
        }
        return Err(e);
    }
    if let Some(exp) = expected {
        if let Err(e) = verify_sha(&part, exp) {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    }
    std::fs::rename(&part, dest)?;
    Ok(())
}

/// No bytes for this many seconds → stalled → retry with Range resume.
pub(crate) const STALL_SECS: u64 = 60;
/// Max retries for a stalled download before failing visibly.
pub(crate) const STALL_MAX_ATTEMPTS: u32 = 5;
/// Tick used to poll stall/cancellation while waiting for the next chunk.
const STALL_CHECK_MS: u64 = 500;

/// Pure: after `attempt` retries (1-based), should a stalled download retry?
pub(crate) fn stall_should_retry(stalled: bool, attempt: u32) -> bool {
    stalled && attempt < STALL_MAX_ATTEMPTS
}

/// Pure: exponential backoff for retry `attempt` (1-based): 1s,2s,4s,… cap 30s.
pub(crate) fn stall_backoff(attempt: u32) -> std::time::Duration {
    let secs = 1u64.checked_shl(attempt.saturating_sub(1).min(16)).unwrap_or(30).min(30);
    std::time::Duration::from_secs(secs.clamp(1, 30))
}

/// Pure stall detector. `last_byte_ms` = ms timestamp of last received byte
/// (or download start), `now_ms` = current ms. No bytes for `stall_ms` → stalled.
pub(crate) fn is_stalled(last_byte_ms: u64, now_ms: u64, stall_ms: u64) -> bool {
    now_ms.saturating_sub(last_byte_ms) >= stall_ms
}


// ------------------------------------------------------------------ extraction

/// Extract a `.tar.gz` pack, rejecting absolute / `..` entries.
pub(crate) fn extract_tar_gz(pack: &Path, dest_root: &Path) -> Result<()> {
    let f = std::fs::File::open(pack)?;
    let gz = flate2::read::GzDecoder::new(f);
    extract_tar(gz, dest_root)
}

/// Extract a `.tar.bz2` pack, rejecting absolute / `..` entries.
pub(crate) fn extract_tar_bz2(pack: &Path, dest_root: &Path) -> Result<()> {
    let f = std::fs::File::open(pack)?;
    let bz = bzip2::read::BzDecoder::new(f);
    extract_tar(bz, dest_root)
}

fn extract_tar<R: std::io::Read>(reader: R, dest_root: &Path) -> Result<()> {
    std::fs::create_dir_all(dest_root)?;
    let mut ar = tar::Archive::new(reader);
    for entry in ar.entries()? {
        let mut e = entry?;
        let p = e.path()?.into_owned();
        if p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
            bail!("refusing path traversal in pack: {}", p.display());
        }
        // reject links that escape dest_root
        if e.header().entry_type().is_symlink() || e.header().entry_type().is_hard_link() {
            if let Some(link) = e.link_name()? {
                if link.is_absolute()
                    || link.components().any(|c| matches!(c, Component::ParentDir))
                {
                    bail!("refusing link escaping dest in pack: {}", p.display());
                }
            }
        }
        match e.unpack_in(dest_root) {
            Ok(true) => {}
            Ok(false) => bail!("refusing entry outside dest in pack: {}", p.display()),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn strip_quarantine(dir: &Path) {
    let _ = std::process::Command::new("xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(dir)
        .status();
}

pub(crate) fn make_executable(bin: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(bin) {
        let mut perm = meta.permissions();
        perm.set_mode(perm.mode() | 0o755);
        let _ = std::fs::set_permissions(bin, perm);
    }
}

// ------------------------------------------------------------------- commands

#[tauri::command]
pub async fn reflex_status(
    mgr: tauri::State<'_, Arc<EngineManager>>,
) -> Result<Status, String> {
    Ok(mgr.status())
}

#[tauri::command]
pub async fn reflex_install(
    mgr: tauri::State<'_, Arc<EngineManager>>,
    model_id: String,
    accept_licence: bool,
) -> Result<(), String> {
    mgr.install(&model_id, accept_licence).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn reflex_remove(mgr: tauri::State<'_, Arc<EngineManager>>) -> Result<(), String> {
    mgr.remove().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn reflex_start(mgr: tauri::State<'_, Arc<EngineManager>>) -> Result<(), String> {
    mgr.start().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn reflex_stop(mgr: tauri::State<'_, Arc<EngineManager>>) -> Result<(), String> {
    mgr.stop().await;
    Ok(())
}

/// Model picker data for Settings / onboarding (spec §4.5).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub licence: String,
    pub licence_url: String,
    pub requires_accept: bool,
    pub default: bool,
    pub installed: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ManifestInfo {
    pub cpu_profile: String,
    pub engine_tag: String,
    pub engine_installed: bool,
    pub gate_required: bool,
    pub models: Vec<ModelInfo>,
}

#[tauri::command]
pub async fn reflex_manifest() -> ManifestInfo {
    let man = manifest();
    let dir = models_dir();
    ManifestInfo {
        cpu_profile: detect().name().to_string(),
        engine_tag: man.engine.tag.clone(),
        engine_installed: installed_engine().is_some(),
        gate_required: gate_required(),
        models: man
            .models
            .iter()
            .map(|m| ModelInfo {
                id: m.id.clone(),
                name: m.name.clone(),
                size: m.size,
                licence: m.licence.clone(),
                licence_url: m.licence_url.clone(),
                requires_accept: m.requires_accept,
                default: m.default,
                installed: dir.join(&m.file).exists(),
            })
            .collect(),
    }
}

/// True when *url* is an https huggingface.co page (the only hosts the
/// manifest's `licence_url` values may point at).
fn licence_url_allowed(url: &str) -> bool {
    reqwest::Url::parse(url)
        .map(|u| {
            u.scheme() == "https"
                && u.host_str() == Some("huggingface.co")
                && u.username().is_empty()
                && u.password().is_none()
        })
        .unwrap_or(false)
}

/// Open a reflex model's licence page. Allow-listed to huggingface.co hosts
/// only — the manifest is the single source of these URLs.
#[tauri::command]
pub fn reflex_open_licence(url: String) -> Result<(), String> {
    if !licence_url_allowed(&url) {
        return Err("refusing to open a non-Hugging Face licence URL".to_string());
    }
    std::process::Command::new("open")
        .arg(&url)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolSchema;

    #[test]
    fn cpu_profile_mapping_injected_inputs() {
        assert_eq!(detect_from("x86_64", true), CpuProfile::X86Avx2);
        assert_eq!(detect_from("x86_64", false), CpuProfile::X86Avx);
        assert_eq!(detect_from("aarch64", false), CpuProfile::Apple);
        assert_eq!(detect_from("aarch64", true), CpuProfile::Apple);
        assert_eq!(detect_from("arm64", false), CpuProfile::Apple);
        assert_eq!(CpuProfile::Apple.pack_arch(), "arm64");
        assert_eq!(CpuProfile::X86Avx.pack_arch(), "x86_64");
        assert_eq!(CpuProfile::X86Avx2.name(), "x86-avx2");
    }

    #[test]
    fn licence_url_allowlist_huggingface_only() {
        assert!(licence_url_allowed("https://huggingface.co/Qwen/Qwen3-0.6B-GGUF/blob/main/LICENSE"));
        assert!(!licence_url_allowed("http://huggingface.co/x"));
        assert!(!licence_url_allowed("https://evil.example/huggingface.co"));
        assert!(!licence_url_allowed("https://huggingface.co.evil.example/x"));
        assert!(!licence_url_allowed("https://user@huggingface.co/x"));
        assert!(!licence_url_allowed("not a url"));
        for m in manifest().models {
            assert!(licence_url_allowed(&m.licence_url), "{}", m.id);
        }
    }

    #[test]
    fn manifest_parses_and_is_complete() {
        let man = manifest();
        assert!(!man.engine.tag.is_empty());
        assert!(man.engine.assets.contains_key("arm64"));
        assert!(man.engine.assets.contains_key("x86_64"));
        for a in man.engine.assets.values() {
            assert!(a.url.starts_with("https://"), "engine url: {}", a.url);
            // Embedded manifest must never ship placeholders: real 64-hex.
            assert_eq!(a.sha256.len(), 64, "engine sha: {}", a.sha256);
            assert!(
                a.sha256.chars().all(|c| c.is_ascii_hexdigit()),
                "engine sha: {}",
                a.sha256
            );
        }
        assert!(!man.models.is_empty());
        assert_eq!(man.models.iter().filter(|m| m.default).count(), 1);
        for m in &man.models {
            assert!(m.url.starts_with("https://"), "{}", m.id);
            assert_eq!(m.sha256.len(), 64, "{}", m.id);
            assert!(
                m.sha256.chars().all(|c| c.is_ascii_hexdigit()),
                "{}",
                m.id
            );
            assert!(!m.licence.is_empty(), "{}", m.id);
            assert!(!m.licence_url.is_empty(), "{}", m.id);
            assert!(m.file.ends_with(".gguf"), "{}", m.id);
        }
        let lfm = man.models.iter().find(|m| m.id == "lfm3-1.7b").unwrap();
        assert!(lfm.requires_accept);
        assert_eq!(lfm.licence, "LFM Open License v1.0");
        assert!(man.gate_required_profiles.contains(&"x86-avx".to_string()));
    }

    fn octal(field: &mut [u8], v: u64) {
        field.copy_from_slice(format!("{:011o}\0", v).as_bytes());
    }

    /// Hand-rolled tar header: `tar::Builder` refuses `..` paths, but the
    /// extractor must still reject them, so the test builds raw bytes.
    fn tar_header(name: &str, size: u64) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000755");
        octal(&mut h[124..136], size);
        h[156] = b'0';
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        h[148..156].copy_from_slice(format!("{:06o}\0 ", sum).as_bytes());
        h
    }

    fn write_pack(path: &Path, entries: &[(&str, &[u8])]) {
        use flate2::write::GzEncoder;
        use std::io::Write;
        let f = std::fs::File::create(path).unwrap();
        let mut enc = GzEncoder::new(f, flate2::Compression::default());
        for (name, body) in entries {
            enc.write_all(&tar_header(name, body.len() as u64)).unwrap();
            enc.write_all(body).unwrap();
            let pad = (512 - body.len() % 512) % 512;
            enc.write_all(&vec![0u8; pad]).unwrap();
        }
        enc.write_all(&[0u8; 1024]).unwrap();
        enc.finish().unwrap();
    }

    #[test]
    fn tar_extraction_rejects_parent_dir_entries() {
        let dir = std::env::temp_dir().join(format!("xenon-tar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pack = dir.join("evil.tar.gz");
        write_pack(&pack, &[("../escape.txt", b"pwned")]);
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        assert!(extract_tar_gz(&pack, &out).is_err());
        assert!(!dir.join("escape.txt").exists());

        // A benign pack extracts normally.
        let good = dir.join("good.tar.gz");
        write_pack(&good, &[("x/bin/llama-server", b"#!/bin/sh\n")]);
        let out2 = dir.join("out2");
        std::fs::create_dir_all(&out2).unwrap();
        extract_tar_gz(&good, &out2).unwrap();
        assert!(out2.join("x/bin/llama-server").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn read_request(sock: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    fn response_head(status: &str, len: usize, extra: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\n{extra}\r\n")
    }

    /// Mock server: first connection sends half the body then drops; the
    /// second must carry `Range` and gets a 206 for the rest.
    #[tokio::test]
    async fn download_resumes_with_range() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let body: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        let hash = sha256_hex(&body);
        let split = body.len() / 2;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body2 = body.clone();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut sock).await;
            sock.write_all(response_head("200 OK", body2.len(), "").as_bytes())
                .await
                .unwrap();
            sock.write_all(&body2[..split]).await.unwrap();
            sock.flush().await.unwrap();
            drop(sock);

            let (mut sock, _) = listener.accept().await.unwrap();
            let req = read_request(&mut sock).await;
            let start: usize = req
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .map(str::to_string)
                })
                .and_then(|v| v.split('-').next().map(str::to_string))
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| panic!("no Range header on resume: {req}"));
            sock.write_all(
                response_head(
                    "206 Partial Content",
                    body2.len() - start,
                    &format!("Content-Range: bytes {start}-{}/{}\r\n", body2.len() - 1, body2.len()),
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            sock.write_all(&body2[start..]).await.unwrap();
            sock.flush().await.unwrap();
        });

        let dir = std::env::temp_dir().join(format!("xenon-eng-dl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("model.gguf");
        let mut last_pct = 0u8;
        download_verified(
            &format!("http://{addr}/model"),
            &dest,
            Some(&hash),
            &mut |_w, _t| last_pct = 100,
        )
        .await
        .expect("resumed download should verify");
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert!(!dir.join("model.gguf.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = last_pct;
    }

    /// A SHA mismatch errors and removes the `.part` file.
    #[tokio::test]
    async fn download_sha_mismatch_removes_part() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let body = b"not the file you expected".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut sock).await;
            sock.write_all(response_head("200 OK", body.len(), "").as_bytes())
                .await
                .unwrap();
            sock.write_all(&body).await.unwrap();
            sock.flush().await.unwrap();
        });

        let dir = std::env::temp_dir().join(format!("xenon-eng-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("model.gguf");
        let err = download_verified(
            &format!("http://{addr}/model"),
            &dest,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
            &mut |_, _| {},
        )
        .await
        .expect_err("sha mismatch must fail");
        assert!(err.to_string().contains("sha256 mismatch"));
        assert!(!dest.exists());
        assert!(!dir.join("model.gguf.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- integrity / licence gates ---

    /// Serializes tests that mutate process-wide env vars. Tokio mutex so the
    /// guard can be held across `.await` without blocking a runtime worker.
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A placeholder/empty manifest checksum must refuse the install — no
    /// unverified engine pack, ever. Uses an injected placeholder manifest so
    /// the test can never reach the network (the embedded manifest now has
    /// real shas).
    #[tokio::test]
    async fn install_refuses_placeholder_engine_sha() {
        let _g = ENV_LOCK.lock().await;
        std::env::remove_var("XENON_ENGINE_PACK");
        std::env::remove_var("XENON_REFLEX_GGUF");
        let dir = std::env::temp_dir().join(format!("xenon-ph-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _base = crate::config::ConfigDirGuard::new(dir.clone());
        let mut man = manifest();
        for a in man.engine.assets.values_mut() {
            a.sha256 = "TODO-fill-after-engine-release".to_string();
        }
        let mgr = EngineManager::with_manifest(
            None,
            None,
            Arc::new(real_spawn),
            SupervisorCfg::default(),
            man,
        );
        let err = mgr
            .install("qwen3-0.6b", false)
            .await
            .expect_err("placeholder sha must refuse install");
        assert!(
            err.to_string()
                .contains("engine pack checksum missing from manifest"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Placeholder checksums (64 zeros, all-same-char, classic counting,
    /// invalid hex, empty) are rejected; no invented hashes anywhere.
    #[test]
    fn require_real_sha_rejects_placeholders() {
        for sha in [
            "0".repeat(64),
            "f".repeat(64),
            "a".repeat(64),
            "0123456789abcdef".repeat(4),
            "TODO".into(),
            String::new(),
            "0".repeat(63),
        ] {
            let err = require_real_sha(&sha, "test").unwrap_err();
            assert!(
                err.to_string().contains("checksum missing from manifest"),
                "sha={sha:?}: {err}"
            );
        }
        let valid = "a".repeat(63) + "b";
        require_real_sha(&valid, "test").unwrap();
    }

    /// requires_accept models always need accept_licence at install time.
    #[tokio::test]
    async fn install_requires_licence_accept() {
        let mgr = EngineManager::new(None, None);
        let err = mgr
            .install("lfm3-1.7b", false)
            .await
            .expect_err("licence must be accepted");
        assert!(err.to_string().contains("must be accepted"), "{err}");
    }

    /// Dev overrides: honoured in debug builds; in release only with a real
    /// sibling .sha256 (asserted via the same predicate the release path uses).
    #[tokio::test]
    async fn dev_override_rules() {
        let _g = ENV_LOCK.lock().await;
        std::env::remove_var("XENON_ENGINE_PACK");
        assert!(dev_override("XENON_ENGINE_PACK").is_none());

        let dir = std::env::temp_dir().join(format!("xenon-ovr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pack = dir.join("pack.tar.gz");
        std::fs::write(&pack, b"fake").unwrap();

        // No sibling sha: not real.
        assert!(!sibling_real_sha(&pack));
        // Debug build: override honoured regardless.
        std::env::set_var("XENON_ENGINE_PACK", &pack);
        assert_eq!(dev_override("XENON_ENGINE_PACK"), Some(pack.clone()));

        // Real 64-hex sibling: honoured even in release.
        let real = "a".repeat(63) + "b";
        std::fs::write(
            PathBuf::from(format!("{}.sha256", pack.display())),
            real,
        )
        .unwrap();
        assert!(sibling_real_sha(&pack));

        // Placeholder sibling: not real (release would refuse the override).
        std::fs::write(
            PathBuf::from(format!("{}.sha256", pack.display())),
            "a".repeat(64),
        )
        .unwrap();
        assert!(!sibling_real_sha(&pack));

        // Placeholder sibling: not real (release would refuse the override).
        std::fs::write(
            PathBuf::from(format!("{}.sha256", pack.display())),
            "TODO-fill-after-engine-release",
        )
        .unwrap();
        assert!(!sibling_real_sha(&pack));

        std::env::remove_var("XENON_ENGINE_PACK");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Config-backed start(): licence gate blocks until accepted, then the
    /// supervisor spawns via the injected stub.
    #[tokio::test]
    async fn start_gate_config_backed() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let spawns = Arc::new(AtomicUsize::new(0));
        let killed = Arc::new(AtomicBool::new(false));
        let spawn = stub_spawn(0, spawns.clone(), killed.clone());
        let sup = SupervisorCfg {
            health_timeout: Duration::from_millis(500),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!(
            "xenon-gate-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _g = crate::config::ConfigDirGuard::new(dir.clone());
        let tag = manifest().engine.tag.clone();
        let ad = crate::config::app_data_dir();
        std::fs::create_dir_all(ad.join("engines").join(&tag).join("bin")).unwrap();
        std::fs::write(ad.join("engines").join(&tag).join("bin").join("llama-server"), b"stub").unwrap();
        std::fs::create_dir_all(ad.join("models").join("reflex")).unwrap();
        let model = selected_model(None);
        std::fs::write(ad.join("models").join("reflex").join(&model.file), b"stub").unwrap();

        let cfg = Arc::new(tokio::sync::RwLock::new(crate::config::XenonConfig::default()));
        let mgr = EngineManager::with_parts(None, Some(cfg.clone()), spawn, sup);
        let err = mgr.start().await.expect_err("licence not accepted");
        assert!(err.to_string().contains("not accepted"), "{err}");

        cfg.write()
            .await
            .reflex_licence_accepted
            .push(model.id.clone());
        mgr.start().await.expect("accepted licence should start");
        let st = wait_status(&mgr, "running", 5000).await;
        assert!(matches!(st, Status::Running { .. }), "status: {st}");
        mgr.stop().await;
        assert!(killed.load(std::sync::atomic::Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- supervisor lifecycle with an injected stub child ---

    struct StubChild {
        killed: Arc<std::sync::atomic::AtomicBool>,
        handle: Mutex<Option<tokio::task::JoinHandle<i32>>>,
    }

    #[async_trait]
    impl EngineChild for StubChild {
        fn id(&self) -> Option<u32> {
            Some(4242)
        }
        async fn kill(&self) -> Result<()> {
            self.killed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(h) = self.handle.lock().await.take() {
                h.abort();
            }
            Ok(())
        }
        async fn wait(&self) -> i32 {
            match self.handle.lock().await.take() {
                Some(h) => h.await.unwrap_or(-1),
                None => -1,
            }
        }
    }

    /// Stub llama-server: an in-process tokio listener answering
    /// `/health` with 200. `crash_after` = number of health answers before
    /// the process "dies" (0 = serve forever).
    fn stub_spawn(
        crash_after: usize,
        spawns: Arc<std::sync::atomic::AtomicUsize>,
        killed: Arc<std::sync::atomic::AtomicBool>,
    ) -> SpawnFn {
        Arc::new(move |spec: SpawnSpec| {
            spawns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let killed = killed.clone();
            let killed_task = killed.clone();
            let handle = tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let listener = match tokio::net::TcpListener::bind(("127.0.0.1", spec.port)).await {
                    Ok(l) => l,
                    Err(_) => return -1,
                };
                let mut served = 0usize;
                loop {
                    if killed_task.load(std::sync::atomic::Ordering::SeqCst) {
                        return 0;
                    }
                    let Ok((mut sock, _)) = listener.accept().await else {
                        return 0;
                    };
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .await
                        .ok();
                    served += 1;
                    if crash_after > 0 && served >= crash_after {
                        return 1; // crash
                    }
                }
            });
            Ok(Box::new(StubChild {
                killed,
                handle: Mutex::new(Some(handle)),
            }) as Box<dyn EngineChild>)
        })
    }

    fn supervisor_manager(spawn: SpawnFn, sup: SupervisorCfg) -> (Arc<EngineManager>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "xenon-sup-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin").join("llama-server"), b"stub").unwrap();
        std::fs::write(dir.join("model.gguf"), b"stub").unwrap();
        let mgr = EngineManager::with_parts(None, None, spawn, sup);
        (mgr, dir)
    }

    async fn wait_status(mgr: &EngineManager, want: &str, ms: u64) -> Status {
        let deadline = std::time::Instant::now() + Duration::from_millis(ms);
        loop {
            let st = mgr.status();
            let tag = serde_json::to_value(&st).unwrap()["state"]
                .as_str()
                .unwrap()
                .to_string();
            if tag == want || std::time::Instant::now() > deadline {
                return st;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The supervisor needs an installed engine + model on disk; point
    /// `config_base` at the supervisor temp dir via the test guard.
    #[allow(dead_code)]
    fn with_base<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
        let _g = crate::config::ConfigDirGuard::new(dir.to_path_buf());
        f()
    }

    #[tokio::test]
    async fn supervisor_restarts_crashed_engine_then_runs() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        // Spawns 1-2 crash after one health answer; spawn 3 serves forever.
        let count = Arc::new(AtomicUsize::new(0));
        let killed = Arc::new(AtomicBool::new(false));
        let count2 = count.clone();
        let killed2 = killed.clone();
        let spawn: SpawnFn = Arc::new(move |spec: SpawnSpec| {
            let n = count2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let crash_after = if n < 2 { 1 } else { 0 };
            stub_spawn(crash_after, Arc::new(AtomicUsize::new(0)), killed2.clone())(spec)
        });
        let sup = SupervisorCfg {
            health_timeout: Duration::from_millis(500),
            restart_base: Duration::from_millis(10),
            ..Default::default()
        };
        let (mgr, dir) = supervisor_manager(spawn, sup);
        let _g = crate::config::ConfigDirGuard::new(dir.clone());
        // start() reads the manifest tag; create that layout.
        let tag = manifest().engine.tag.clone();
        let ad = crate::config::app_data_dir();
        std::fs::create_dir_all(ad.join("engines").join(&tag).join("bin")).unwrap();
        std::fs::copy(
            dir.join("bin").join("llama-server"),
            ad.join("engines").join(&tag).join("bin").join("llama-server"),
        )
        .unwrap();
        std::fs::create_dir_all(ad.join("models").join("reflex")).unwrap();
        let model = selected_model(None);
        std::fs::copy(
            dir.join("model.gguf"),
            ad.join("models").join("reflex").join(&model.file),
        )
        .unwrap();
        mgr.start().await.expect("start");
        // Wait until the third spawn (the one that serves forever).
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while count.load(std::sync::atomic::Ordering::SeqCst) < 3
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let st = wait_status(&mgr, "running", 5000).await;
        assert!(matches!(st, Status::Running { .. }), "status: {st}");
        assert!(
            count.load(std::sync::atomic::Ordering::SeqCst) >= 3,
            "spawns: {}",
            count.load(std::sync::atomic::Ordering::SeqCst)
        );
        mgr.stop().await;
        assert!(killed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(matches!(mgr.status(), Status::Stopped));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn supervisor_gives_up_after_five_restarts() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let spawns = Arc::new(AtomicUsize::new(0));
        let killed = Arc::new(AtomicBool::new(false));
        let spawn = stub_spawn(1, spawns.clone(), killed);
        let sup = SupervisorCfg {
            health_timeout: Duration::from_millis(100),
            restart_base: Duration::from_millis(5),
            ..Default::default()
        };
        let (mgr, dir) = supervisor_manager(spawn, sup);
        let _g = crate::config::ConfigDirGuard::new(dir.clone());
        // start() reads the manifest tag; create that layout.
        let tag = manifest().engine.tag.clone();
        let ad = crate::config::app_data_dir();
        std::fs::create_dir_all(ad.join("engines").join(&tag).join("bin")).unwrap();
        std::fs::copy(dir.join("bin").join("llama-server"), ad.join("engines").join(&tag).join("bin").join("llama-server")).unwrap();
        std::fs::create_dir_all(ad.join("models").join("reflex")).unwrap();
        // selected_model uses config None -> default lfm3 file name.
        let model = selected_model(None);
        std::fs::copy(dir.join("model.gguf"), ad.join("models").join("reflex").join(&model.file)).unwrap();
        mgr.start().await.expect("start");
        let st = wait_status(&mgr, "failed", 10000).await;
        assert!(matches!(st, Status::Failed { .. }), "status: {st}");
        // 1 initial + 5 restarts.
        assert_eq!(spawns.load(std::sync::atomic::Ordering::SeqCst), 6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live engine test (run manually):
    /// `XENON_ENGINE_PACK=<pack.tar.gz> XENON_REFLEX_GGUF=<qwen3-0.6b.gguf>
    ///  cargo test -- --ignored live_engine_tool_call --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_engine_tool_call_with_logprobs() {
        let pack = std::env::var("XENON_ENGINE_PACK").expect("XENON_ENGINE_PACK");
        let gguf = std::env::var("XENON_REFLEX_GGUF").expect("XENON_REFLEX_GGUF");
        std::env::set_var("XENON_ENGINE_PACK", &pack);
        std::env::set_var("XENON_REFLEX_GGUF", &gguf);

        let cfg = crate::config::XenonConfig {
            reflex_model: "qwen3-0.6b".to_string(),
            ..Default::default()
        };
        let cfg = Arc::new(tokio::sync::RwLock::new(cfg));
        let mgr = EngineManager::new(None, Some(cfg));
        mgr.install("qwen3-0.6b", false).await.expect("install");
        mgr.start().await.expect("start");
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        let st = loop {
            let st = mgr.status();
            if matches!(st, Status::Running { .. } | Status::Failed { .. })
                || std::time::Instant::now() > deadline
            {
                break st;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let Status::Running { port, tok_s } = st else {
            panic!("engine did not start: {st}");
        };
        eprintln!("engine running on {port}, warm-up tok/s: {tok_s:?}");

        let profile = mgr.profile().await.expect("hidden profile");
        assert_eq!(profile.name, PROVIDER_NAME);
        assert!(!std::fs::read_to_string(crate::config::config_base().join("xenon").join("config.json"))
            .map(|c| c.contains(PROVIDER_NAME))
            .unwrap_or(false));

        let provider = OpenAICompatProvider::new(profile.base_url.clone(), None);
        let req = ChatRequest {
            model: profile.model.clone(),
            messages: vec![ChatMessage::text(
                ChatRole::User,
                "What is the weather in Paris?",
            )],
            tools: Some(vec![ToolSchema {
                name: "get_weather".into(),
                description: "Get the weather for a city".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "city": { "type": "string" } },
                    "required": ["city"]
                }),
            }]),
            stream: false,
            temperature: Some(0.0),
            max_tokens: Some(128),
            tool_choice: Some(serde_json::json!("required")),
            response_format: None,
            logprobs: Some(true),
            top_logprobs: Some(3),
            extra_body: None,
        };
        let started = std::time::Instant::now();
        let resp = provider.chat_response(req).await.expect("completion");
        let elapsed = started.elapsed();
        let logprob_count = resp.logprobs.len();
        eprintln!(
            "live test: tool_calls={:?} logprob_tokens={logprob_count} latency={elapsed:?} timings={:?} warmup_tok_s={tok_s:?}",
            resp.tool_calls, resp.timings
        );
        assert!(!resp.tool_calls.is_empty(), "expected a tool call");
        assert!(logprob_count > 0, "expected logprobs");
        mgr.stop().await;
        assert!(matches!(mgr.status(), Status::Stopped));
    }
}

#[cfg(test)]
mod stall_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stall_detector_pure() {
        assert!(!is_stalled(1_000, 1_500, 60_000));
        assert!(!is_stalled(1_000, 60_999, 60_000));
        assert!(is_stalled(1_000, 61_000, 60_000));
        assert!(is_stalled(0, 60_000, 60_000));
        assert!(!is_stalled(0, 59_999, 60_000));
    }

    #[test]
    fn stall_backoff_exponential_cap() {
        assert_eq!(stall_backoff(1), Duration::from_secs(1));
        assert_eq!(stall_backoff(2), Duration::from_secs(2));
        assert_eq!(stall_backoff(3), Duration::from_secs(4));
        assert_eq!(stall_backoff(4), Duration::from_secs(8));
        assert_eq!(stall_backoff(5), Duration::from_secs(16));
        assert_eq!(stall_backoff(99), Duration::from_secs(30));
    }

    #[test]
    fn stall_retry_budget() {
        assert!(stall_should_retry(true, 1));
        assert!(stall_should_retry(true, 4));
        assert!(!stall_should_retry(true, STALL_MAX_ATTEMPTS));
        assert!(!stall_should_retry(false, 1));
        assert_eq!(STALL_SECS, 60);
        assert_eq!(STALL_MAX_ATTEMPTS, 5);
    }
}
