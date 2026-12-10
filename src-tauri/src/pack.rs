//! Local pack: pack manifest v2, device detection, generic component install.
//!
//! Spec: `docs/specs/local-pack.md` §3 (and §9 when trivial). Reuses the
//! engine's single downloader ([`crate::engine::download_verified_cancellable`])
//! and extractors — no second downloader. Voice components install into
//! `config::models_dir()`, reflex GGUFs into `engine::models_dir()`, engine
//! packs into `engine::engines_dir()`.
//!
//! Everything pure is factored out and unit-tested on fixture strings;
//! network installs are only reached through `install_component`, which the
//! Tauri commands call. `recommend` is pure.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use tauri::Manager;
use tokio::sync::{watch, Mutex};

use crate::config::{app_data_dir, XenonConfig};
use crate::engine::{self, CpuProfile};

/// Tauri event for pack install progress.
pub const PACK_EVENT: &str = "pack://progress";

/// Sentinel error string for cancellation (`.part` is kept for resume).
pub const CANCELLED: &str = "__xenon_pack_cancelled";

/// Synthetic id for the engine pack (not a `components` entry).
pub const ENGINE_ID: &str = "engine";

/// Required files inside a `kind=tts` archive dir; without ALL of these the
/// component is NOT installed. (Marker-free: a partially extracted dir lacks
/// one and is re-installed; extraction goes to a temp dir + atomic rename.)
/// Pocket packages ship `lm_main*.onnx` + `vocab.json` instead.
pub const TTS_REQUIRED_FILES: &[&str] = &[
    "model.onnx",
    "tokens.txt",
    "voices.bin",
    "lexicon-us-en.txt",
];

/// Required files for a Pocket TTS package dir.
pub const POCKET_REQUIRED_FILES: &[&str] = &["vocab.json"];

const PACK_MANIFEST_JSON: &str = include_str!("../assets/pack-manifest.json");

// ------------------------------------------------------------------ manifest

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Stt,
    Wake,
    Vad,
    Tts,
    Reflex,
    Duplex,
}

/// One downloaded file inside a `kind=duplex` component directory.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ComponentFile {
    /// Relative path inside the component directory.
    #[serde(default, alias = "name", alias = "path", alias = "rfilename")]
    pub file: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Component {
    pub id: String,
    pub kind: Kind,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    /// Per-file downloads for `kind=duplex` components. `file`/`url`/
    /// `sha256`/`size` above remain valid for single-file components and for
    /// a `kind=duplex` archive runtime pack.
    #[serde(default)]
    pub files: Vec<ComponentFile>,
    #[serde(default)]
    pub licence: String,
    #[serde(default)]
    pub licence_url: String,
    #[serde(default)]
    pub requires_accept: bool,
    /// `tar.gz` or `tar.bz2` when `file` is an archive.
    #[serde(default)]
    pub archive: Option<String>,
    /// Directory the archive extracts to (relative to the models dir).
    #[serde(default)]
    pub dir: Option<String>,
    /// Reflex engine model id (`reflex_model`), distinct from the pack id.
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub default: bool,
}

impl Component {
    pub fn model_id(&self) -> &str {
        self.model_id.as_deref().unwrap_or(&self.id)
    }
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }

    /// Structural validation. Remote acceptance adds URL allow-listing,
    /// licence and real-hash checks; install adds sha256 verification.
    pub fn validate(&self) -> Result<()> {
        if self.id.trim().is_empty() {
            bail!("component id is empty");
        }
        if self.kind != Kind::Duplex {
            require_real_sha(&self.sha256, &self.id)?;
            return Ok(());
        }

        if !self.files.is_empty() {
            for f in &self.files {
                validate_relative_file(&f.file, &self.id)?;
                if f.url.is_empty() {
                    bail!("component {} file {} has no url", self.id, f.file);
                }
                require_real_sha(&f.sha256, &format!("{}:{}", self.id, f.file))?;
                if f.size == 0 {
                    bail!("component {} file {} has no size", self.id, f.file);
                }
            }
            return Ok(());
        }
        // Single-archive runtime packs use the legacy `file` + `url` +
        // `sha256` + `size` fields, published to a `kind=duplex` target.
        validate_relative_file(&self.file, &self.id)?;
        if self.url.is_empty() {
            bail!("component {} has no url", self.id);
        }
        require_real_sha(&self.sha256, &self.id)?;
        if self.size == 0 {
            bail!("component {} has no size", self.id);
        }
        Ok(())
    }

    /// Total downloadable bytes for progress. `0` = unknown, matching pack.
    pub fn download_size(&self) -> u64 {
        if self.kind == Kind::Duplex && !self.files.is_empty() {
            self.files.iter().map(|f| f.size).sum()
        } else {
            self.size
        }
    }

    /// Files to download for `kind=duplex`; empty means legacy archive path.
    pub fn duplex_files(&self) -> Vec<ComponentFile> {
        if self.files.is_empty() {
            Vec::new()
        } else {
            self.files.clone()
        }
    }
    pub(crate) fn to_model_entry(&self) -> engine::ModelEntry {
        engine::ModelEntry {
            id: self.model_id().to_string(),
            name: self.display_name().to_string(),
            file: self.file.clone(),
            url: self.url.clone(),
            sha256: self.sha256.clone(),
            size: self.size,
            licence: self.licence.clone(),
            licence_url: self.licence_url.clone(),
            requires_accept: self.requires_accept,
            default: self.default,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Tier {
    #[serde(default)]
    pub components: Vec<String>,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RecommendRule {
    #[serde(default, rename = "if")]
    pub condition: RecommendCond,
    #[serde(default)]
    pub tier: Option<String>,
    /// Override the reflex engine model id for this rule.
    #[serde(default)]
    pub reflex: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RecommendCond {
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub ram_gb_min: Option<f64>,
    #[serde(default)]
    pub ram_gb_max: Option<f64>,
    #[serde(default)]
    pub free_disk_gb_min: Option<f64>,
    #[serde(default)]
    pub free_disk_gb_max: Option<f64>,
    #[serde(default)]
    pub cores_min: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackManifest {
    #[serde(default)]
    pub schema: u32,
    #[serde(default)]
    pub serial: u64,
    #[serde(default)]
    pub issued: String,
    pub engine: engine::EngineManifest,
    #[serde(default)]
    pub gate_required_profiles: Vec<String>,
    #[serde(default)]
    pub components: Vec<Component>,
    #[serde(default)]
    pub tiers: std::collections::BTreeMap<String, Tier>,
    #[serde(default)]
    pub recommend: Vec<RecommendRule>,
}

/// The bundled manifest (offline fallback; ADR-0010 floor).
pub fn bundled_manifest() -> PackManifest {
    serde_json::from_str(PACK_MANIFEST_JSON).expect("pack-manifest.json must parse")
}

/// Error shown when an AmphionLive component is requested on a machine that
/// is not Apple Silicon.
pub const AMPHION_APPLE_SILICON_ERROR: &str = "AmphionLive needs an Apple Silicon Mac";

/// Is `component_id` an AmphionLive pack component (`amphion-rt`,
/// `amphion-1.7b`, `amphion-4b`, `amphion-9b`, `amphion-talker-qwen3tts`, …)?
pub fn is_amphion_component(component_id: &str) -> bool {
    component_id.starts_with("amphion-")
}

/// Gate: installing `amphion-rt` or any `amphion-*` component on non-arm64
/// is refused with [`AMPHION_APPLE_SILICON_ERROR`]. Other components are
/// unaffected. Pure; tested with injected [`DeviceInfo`].
pub fn check_amphion_component_platform(component_id: &str, device: &DeviceInfo) -> Result<()> {
    if !is_amphion_component(component_id) {
        return Ok(());
    }
    if device.arch != "arm64" {
        bail!("{AMPHION_APPLE_SILICON_ERROR}");
    }
    Ok(())
}

// --------------------------------------------------------------- device info

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// `arm64` or `x86_64`.
    pub arch: String,
    /// Friendly model name ("Mac Pro") when `hw.model` maps to a known one.
    #[serde(default)]
    pub model: String,
    pub cpu_brand: String,
    pub physical_cores: u32,
    pub logical_cores: u32,
    pub cpu_profile: String,
    /// GiB (2^30 bytes), rounded to one decimal.
    pub ram_gb: f64,
    pub gpus: Vec<String>,
    /// Free GiB on the app-data volume.
    pub free_disk_gb: f64,
    /// macOS product version (empty when unknown).
    pub macos: String,
}

/// Detect this machine. `app_data` is the app-data volume (models dir).
pub fn device_info(app_data: &Path) -> DeviceInfo {
    let arch = normalize_arch(std::env::consts::ARCH);
    let physical = sysctl_u64("hw.physicalcpu")
        .or_else(|| sysctl_u64("hw.ncpu"))
        .unwrap_or(1) as u32;
    let logical = sysctl_u64("hw.logicalcpu")
        .or_else(|| sysctl_u64("hw.ncpu"))
        .unwrap_or(physical as u64) as u32;
    let cpu_brand = sysctl_str("machdep.cpu.brand_string")
        .or_else(|| sysctl_str("hw.model"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let model = sysctl_str("hw.model")
        .map(|m| friendly_model_name(&m))
        .unwrap_or_default();
    let ram_gb = parse_ram_gb(&sysctl_str("hw.memsize").unwrap_or_default()).unwrap_or(0.0);
    let macos = sysctl_str("kern.osproductversion")
        .unwrap_or_default()
        .trim()
        .to_string();
    let gpus = run_with_timeout(
        "system_profiler",
        &["SPDisplaysDataType", "-json"],
        std::time::Duration::from_millis(4000),
    )
    .map(|s| parse_gpus(&s))
    .unwrap_or_default();
    DeviceInfo {
        arch,
        model,
        cpu_brand,
        physical_cores: physical.max(1),
        logical_cores: logical.max(physical.max(1)),
        cpu_profile: engine::detect().name().to_string(),
        ram_gb: round1(ram_gb),
        gpus,
        free_disk_gb: round1(free_disk_gb(app_data)),
        macos,
    }
}

pub fn normalize_arch(arch: &str) -> String {
    match arch {
        "aarch64" | "arm64" | "arm64e" => "arm64".to_string(),
        other => other.to_string(),
    }
}

/// `hw.model` identifier → friendly name ("MacPro6,1" → "Mac Pro").
/// Unknown identifiers are returned as-is (trailing `,N` stripped).
pub fn friendly_model_name(identifier: &str) -> String {
    let id = identifier.trim();
    let base = id.split(',').next().unwrap_or(id).trim();
    let name = if base.starts_with("MacBookPro") {
        "MacBook Pro"
    } else if base.starts_with("MacBookAir") {
        "MacBook Air"
    } else if base.starts_with("MacBook") {
        "MacBook"
    } else if base.starts_with("MacPro") {
        "Mac Pro"
    } else if base.starts_with("Macmini") {
        "Mac mini"
    } else if base.starts_with("MacStudio") {
        "Mac Studio"
    } else if base.starts_with("iMac") {
        "iMac"
    } else {
        base
    };
    name.to_string()
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

// -------------------------------------------------------- pure parsers (tests)

/// `sysctl -n <key>` integer output → u64. Pure.
pub fn parse_sysctl_u64(out: &str) -> Option<u64> {
    out.trim().parse().ok()
}

/// `sysctl -n hw.memsize` byte count → GiB. Pure.
pub fn parse_ram_gb(memsize_bytes_out: &str) -> Option<f64> {
    parse_sysctl_u64(memsize_bytes_out).map(|b| b as f64 / (1u64 << 30) as f64)
}

/// `system_profiler SPDisplaysDataType -json` → GPU display names. Pure.
pub fn parse_gpus(json: &str) -> Vec<String> {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let arr = match v.get("SPDisplaysDataType").and_then(|a| a.as_array()) {
        Some(a) => a,
        None => return Vec::new(),
    };
    let mut out = Vec::new();
    for e in arr {
        let name = e
            .get("spdisplays_chipset-model")
            .and_then(|x| x.as_str())
            .or_else(|| e.get("_name").and_then(|x| x.as_str()))
            .or_else(|| e.get("sppci_model").and_then(|x| x.as_str()))
            .or_else(|| e.get("spdisplays_vendor").and_then(|x| x.as_str()));
        if let Some(n) = name {
            let n = n.trim();
            if !n.is_empty() && !out.iter().any(|s| s == n) {
                out.push(n.to_string());
            }
        }
    }
    out
}

/// Pure: `statvfs`-style numbers → free GiB.
pub fn free_gb_from_blocks(avail_blocks: u64, block_size: u64) -> f64 {
    (avail_blocks as f64 * block_size as f64) / (1u64 << 30) as f64
}

/// Free GiB on the volume containing *path* (nearest existing ancestor).
pub fn free_disk_gb(path: &Path) -> f64 {
    let mut p = path.to_path_buf();
    loop {
        if p.exists() {
            break;
        }
        match p.parent() {
            Some(par) => p = par.to_path_buf(),
            None => break,
        }
    }
    statvfs_free_gb(&p).unwrap_or(0.0)
}

#[cfg(unix)]
fn statvfs_free_gb(p: &Path) -> Option<f64> {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    Some(free_gb_from_blocks(st.f_bavail as u64, st.f_frsize as u64))
}
#[cfg(not(unix))]
fn statvfs_free_gb(_p: &Path) -> Option<f64> {
    None
}

pub(crate) fn sysctl_str(key: &str) -> Option<String> {
    run_with_timeout(
        "sysctl",
        &["-n", key],
        std::time::Duration::from_millis(2000),
    )
}

fn sysctl_u64(key: &str) -> Option<u64> {
    parse_sysctl_u64(&sysctl_str(key)?)
}

/// Run a command with a hard timeout; `None` on spawn error / timeout /
/// non-zero exit. Kills only the PID we spawned.
pub fn run_with_timeout(cmd: &str, args: &[&str], timeout: std::time::Duration) -> Option<String> {
    use std::io::Read;
    let mut child = std::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let s = rx
                    .recv_timeout(std::time::Duration::from_millis(500))
                    .unwrap_or_default();
                return if status.success() { Some(s) } else { None };
            }
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill(); // only our PID
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

// ------------------------------------------------------------------ recommend

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recommendation {
    pub tier: String,
    pub components: Vec<String>,
    /// Reflex engine model id chosen (if the tier includes reflex).
    pub reflex: Option<String>,
}

fn cond_matches(c: &RecommendCond, d: &DeviceInfo) -> bool {
    if let Some(a) = &c.arch {
        if *a != d.arch {
            return false;
        }
    }
    if let Some(p) = &c.profile {
        if *p != d.cpu_profile {
            return false;
        }
    }
    if let Some(m) = c.ram_gb_min {
        if d.ram_gb < m {
            return false;
        }
    }
    if let Some(m) = c.ram_gb_max {
        if d.ram_gb > m {
            return false;
        }
    }
    if let Some(m) = c.free_disk_gb_min {
        if d.free_disk_gb < m {
            return false;
        }
    }
    if let Some(m) = c.free_disk_gb_max {
        if d.free_disk_gb > m {
            return false;
        }
    }
    if let Some(m) = c.cores_min {
        if d.physical_cores < m {
            return false;
        }
    }
    true
}

/// Pure. `recommend(device, manifest) -> tier + component list`.
pub fn recommend(device: &DeviceInfo, man: &PackManifest) -> Recommendation {
    let mut tier: Option<String> = None;
    let mut reflex_override: Option<String> = None;
    for rule in &man.recommend {
        if cond_matches(&rule.condition, device) {
            if let Some(t) = &rule.tier {
                tier = Some(t.clone());
            }
            if let Some(r) = &rule.reflex {
                reflex_override = Some(r.clone());
            }
            break; // first matching rule wins
        }
    }
    let tier = tier
        .filter(|t| man.tiers.contains_key(t))
        .unwrap_or_else(|| {
            if man.tiers.contains_key("standard") {
                "standard".into()
            } else {
                man.tiers
                    .keys()
                    .next()
                    .cloned()
                    .unwrap_or_else(|| "lite".into())
            }
        });

    let mut components = man
        .tiers
        .get(&tier)
        .map(|t| t.components.clone())
        .unwrap_or_default();

    // Reflex: the kind=reflex component named in the tier, or the rule override.
    let tier_reflex = components.iter().find_map(|id| {
        man.components
            .iter()
            .find(|c| &c.id == id && c.kind == Kind::Reflex)
            .map(|c| c.model_id().to_string())
    });
    let want = reflex_override.or(tier_reflex);
    let reflex_out = want.as_ref().map(|want| {
        // swap the reflex-kind entry for the named model
        for id in components.iter_mut() {
            let is_reflex = man
                .components
                .iter()
                .any(|c| &c.id == id && c.kind == Kind::Reflex);
            if is_reflex {
                if let Some(target) = man
                    .components
                    .iter()
                    .find(|c| c.kind == Kind::Reflex && (c.model_id() == want || c.id == *want))
                {
                    *id = target.id.clone();
                }
                break;
            }
        }
        man.components
            .iter()
            .find(|c| c.kind == Kind::Reflex && (c.model_id() == want || c.id == *want))
            .map(|c| c.model_id().to_string())
            .unwrap_or_else(|| want.clone())
    });

    Recommendation {
        tier,
        components,
        reflex: reflex_out,
    }
}

// -------------------------------------------------------------------- install

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackRoots {
    /// Voice model root (`config::models_dir()` in production).
    pub models: PathBuf,
    /// Reflex GGUF root (`engine::models_dir()` in production).
    pub engine_models: PathBuf,
    /// Engine pack root (`engine::engines_dir()` in production).
    pub engines: PathBuf,
}

impl PackRoots {
    pub fn production() -> Self {
        Self {
            models: crate::config::models_dir(),
            engine_models: engine::models_dir(),
            engines: engine::engines_dir(),
        }
    }
    #[cfg(test)]
    pub fn temp(dir: &Path) -> Self {
        Self {
            models: dir.join("models"),
            engine_models: dir.join("models").join("reflex"),
            engines: dir.join("engines"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Progress {
    pub component: String,
    pub done: u64,
    pub total: u64,
    pub phase: String,
}

/// Where a component lands: extraction dir for archives, else the file.
pub fn target_path(comp: &Component, roots: &PackRoots) -> PathBuf {
    let base = match comp.kind {
        Kind::Reflex => &roots.engine_models,
        _ => &roots.models,
    };
    if comp.kind == Kind::Duplex {
        return roots.models.join("amphion").join(&comp.id);
    }
    match &comp.dir {
        Some(dir) => base.join(dir),
        None => base.join(&comp.file),
    }
}

/// Installed iff target exists AND (single-file kinds) SHA-256 matches —
/// pre-existing files are adopted, never re-downloaded. Missing or
/// size-mismatched files are `false` WITHOUT hashing; otherwise a cached
/// SHA-256 (state file, re-hashed only when size/mtime change) is checked.
/// `kind=tts` (archive dirs): installed iff every [`TTS_REQUIRED_FILES`] file
/// is present inside `dir`; a partial extraction is never counted.
pub fn is_installed(comp: &Component, roots: &PackRoots) -> bool {
    is_installed_cached(comp, roots, &verify_cache_path())
}

pub fn is_installed_cached(comp: &Component, roots: &PackRoots, cache_file: &Path) -> bool {
    if comp.kind == Kind::Duplex {
        let files = comp.duplex_files();
        if files.is_empty() {
            if require_real_sha(&comp.sha256, &comp.id).is_err() {
                return false;
            }
        } else {
            for f in &files {
                if require_real_sha(&f.sha256, &format!("{}:{}", comp.id, f.file)).is_err() {
                    return false;
                }
            }
        }
        let base = target_path(comp, roots);
        if !comp.files.is_empty() {
            return comp.files.iter().all(|f| {
                let p = base.join(&f.file);
                let Ok(meta) = std::fs::metadata(&p) else {
                    return false;
                };
                if !meta.is_file() || meta.len() != f.size {
                    return false;
                }
                verify_sha_cached(&p, &f.sha256, cache_file)
            });
        }
        let p = base.join(if comp.file.is_empty() {
            "runtime.tar.gz"
        } else {
            &comp.file
        });
        let _ = p; // legacy kind=duplex archive is checked by installed marker
        let required = [base.join(".xenon-duplex-installed")];
        return required.iter().all(|p| p.is_file());
    }
    if comp.kind == Kind::Tts {
        let base = target_path(comp, roots);
        let required: &[&str] = if comp.id.contains("pocket") {
            POCKET_REQUIRED_FILES
        } else {
            TTS_REQUIRED_FILES
        };
        return required.iter().all(|f| base.join(f).is_file());
    }
    let p = target_path(comp, roots);
    // cheap path: missing or wrong size → not installed, no hashing
    let Ok(meta) = std::fs::metadata(&p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if comp.size > 0 && meta.len() != comp.size {
        return false;
    }
    verify_sha_cached(&p, &comp.sha256, cache_file)
}

/// Cache file for verified SHA-256 results (under `app_data_dir()`).
pub fn verify_cache_path() -> PathBuf {
    app_data_dir().join("pack-verify-cache.json")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifyCacheEntry {
    pub size: u64,
    /// Seconds since Unix epoch of last modification (0 when unknown).
    pub mtime: u64,
    pub sha256: String,
}

fn mtime_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Fresh cache lookup: `Some(true/false)` when a cache entry matches size+mtime,
/// `None` on miss/stale. No hashing.
fn cache_lookup(p: &Path, expected: &str, cache_file: &Path) -> Option<bool> {
    let key = std::fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .to_string();
    let meta = std::fs::metadata(p).ok()?;
    let (size, mtime) = (meta.len(), mtime_secs(&meta));
    let map: std::collections::BTreeMap<String, VerifyCacheEntry> =
        std::fs::read_to_string(cache_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
    let e = map.get(&key)?;
    (e.size == size && e.mtime == mtime && !e.sha256.is_empty())
        .then(|| e.sha256.eq_ignore_ascii_case(expected))
}

/// SHA-256 with a persistent cache keyed by path → {size, mtime, sha256}.
/// Re-hashes only when size or mtime changed; a mismatch against *expected*
/// is never cached. Cache read/write failures are ignored.
pub fn verify_sha_cached(path: &Path, expected: &str, cache_file: &Path) -> bool {
    if expected.is_empty() {
        return false;
    }
    let key = std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string();
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let (size, mtime) = (meta.len(), mtime_secs(&meta));
    // load cache
    let mut map: std::collections::BTreeMap<String, VerifyCacheEntry> =
        std::fs::read_to_string(cache_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
    if let Some(e) = map.get(&key) {
        if e.size == size && e.mtime == mtime && !e.sha256.is_empty() {
            return e.sha256.eq_ignore_ascii_case(expected);
        }
    }
    // Cache miss / stale → hash once; on mismatch NOTHING is cached.
    match engine::sha256_hex_of(path) {
        Ok(got) => {
            if !got.eq_ignore_ascii_case(expected) {
                return false;
            }
            map.insert(
                key,
                VerifyCacheEntry {
                    size,
                    mtime,
                    sha256: got.to_ascii_lowercase(),
                },
            );
            if let Some(parent) = cache_file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = crate::config::unique_tmp_path(cache_file);
            if std::fs::write(&tmp, serde_json::to_string(&map).unwrap_or_default()).is_ok() {
                let _ = std::fs::rename(&tmp, cache_file);
            }
            true
        }
        Err(_) => false,
    }
}

/// Resolve component ids (incl. `"engine"`) against the manifest.
pub fn find_component<'a>(man: &'a PackManifest, id: &str) -> Option<&'a Component> {
    man.components.iter().find(|c| c.id == id)
}

/// Expand a tier name or explicit component list into component ids.
pub fn expand_selection(
    man: &PackManifest,
    tier: Option<&str>,
    components: Option<&[String]>,
) -> Result<Vec<String>> {
    if let Some(list) = components {
        if !list.is_empty() {
            for id in list {
                if id != ENGINE_ID && find_component(man, id).is_none() {
                    bail!("unknown component '{id}'");
                }
            }
            return Ok(list.to_vec());
        }
    }
    let tier = tier.unwrap_or("standard");
    let t = man
        .tiers
        .get(tier)
        .ok_or_else(|| anyhow!("unknown tier '{tier}'"))?;
    Ok(t.components.clone())
}

fn validate_relative_file(file: &str, component: &str) -> Result<()> {
    if file.trim().is_empty() {
        bail!("component {component} has empty file name");
    }
    let p = Path::new(file);
    if p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        bail!("component {component} file {file:?} is not a safe relative path");
    }
    Ok(())
}

fn require_real_sha(sha: &str, what: &str) -> Result<()> {
    let s = sha.trim();
    if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("{what} checksum missing from manifest");
    }
    // Reject placeholders (all-same-char, classic counting repetition, 64
    // zeros); no invented hashes anywhere, no exceptions.
    let lower = s.to_ascii_lowercase();
    let first = lower.as_bytes()[0];
    if lower.as_bytes().iter().all(|&b| b == first) {
        bail!("{what} checksum is a placeholder");
    }
    if lower == "0123456789abcdef".repeat(4) {
        bail!("{what} checksum is a placeholder");
    }
    Ok(())
}

fn cancelled(cancel: &dyn Fn() -> bool) -> Result<()> {
    if cancel() {
        bail!("{CANCELLED}");
    }
    Ok(())
}

fn is_cancelled_err(e: &anyhow::Error) -> bool {
    e.to_string() == CANCELLED
}

/// One pack install at a time; components sequential; cancellable.
pub struct PackManager {
    install_lock: Mutex<()>,
    cancel_tx: watch::Sender<bool>,
    /// True from `pack_install` start until it returns (any outcome).
    installing: AtomicBool,
    /// Latest progress per component, so a reopened window shows live state.
    last: std::sync::Mutex<Vec<Progress>>,
    /// Menu-bar status item (top of the tray menu) + last tray title, so the
    /// install can update them without rebuilding the menu.
    tray: std::sync::Mutex<TrayState>,
}

/// Menu-bar state for the local-pack download.
#[derive(Default)]
struct TrayState {
    /// Disabled "Local pack: …" item at the top of the tray menu.
    status_item: Option<tauri::menu::MenuItem<tauri::Wry>>,
    /// Last title set on the tray icon (`None` = cleared).
    title: Option<String>,
}

impl PackManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            install_lock: Mutex::new(()),
            cancel_tx: watch::channel(false).0,
            installing: AtomicBool::new(false),
            last: std::sync::Mutex::new(Vec::new()),
            tray: std::sync::Mutex::new(TrayState::default()),
        })
    }
    /// Remember the tray status item (created once at startup).
    pub fn set_tray_status_item(&self, item: tauri::menu::MenuItem<tauri::Wry>) {
        self.tray.lock().unwrap().status_item = Some(item);
    }
    pub fn cancel(&self) {
        let _ = self.cancel_tx.send(true);
    }
    pub fn cancelled_fn(&self) -> impl Fn() -> bool + Send + Sync {
        let rx = self.cancel_tx.subscribe();
        move || *rx.borrow()
    }
    /// A pack install is running right now (the window may have been closed).
    pub fn installing(&self) -> bool {
        self.installing.load(Ordering::SeqCst)
    }
    /// Remember the latest progress for a component (reopen shows it).
    pub fn record(&self, p: &Progress) {
        let mut last = self.last.lock().unwrap();
        match last.iter_mut().find(|q| q.component == p.component) {
            Some(slot) => *slot = p.clone(),
            None => last.push(p.clone()),
        }
    }
    /// Latest progress per component (empty when nothing has run yet).
    pub fn progress(&self) -> Vec<Progress> {
        self.last.lock().unwrap().clone()
    }
}

/// Menu-bar text for a running install. Pure; tested.
pub fn tray_title(pct: u32) -> String {
    format!("↓ {pct}%")
}

/// Menu-bar tooltip for a running install. Pure; tested.
pub fn tray_tooltip(component: &str, done: u64, total: u64, eta_secs: Option<u64>) -> String {
    let mut s = format!(
        "Downloading local pack — {component} {} / {}",
        fmt_bytes(done),
        fmt_bytes(total)
    );
    if let Some(e) = eta_secs {
        s.push_str(&format!(" · ETA {}", fmt_eta(e)));
    }
    s
}

/// Top-of-menu status line. Pure; tested.
pub fn tray_status_line(pct: u32, eta_secs: Option<u64>) -> String {
    match eta_secs {
        Some(e) => format!("Local pack: downloading {pct}% — ETA {}", fmt_eta(e)),
        None => format!("Local pack: downloading {pct}%"),
    }
}

/// Bytes as a short human string (B / KB / MB / GB). Pure; tested.
pub fn fmt_bytes(n: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else if v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Seconds as a short ETA string ("45 s", "4 min", "1 h 5 min"). Pure; tested.
pub fn fmt_eta(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} s")
    } else if secs < 3600 {
        format!("{} min", secs / 60)
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        if m == 0 {
            format!("{h} h")
        } else {
            format!("{h} h {m} min")
        }
    }
}

/// Overall percent across all components of an install, from per-component
/// (done, total). Components with `total == 0` (unknown size, e.g. engine
/// before the server reports length) are skipped, not counted as done.
/// Pure; tested.
pub fn overall_percent(progress: &[Progress]) -> u32 {
    let (mut done, mut total) = (0u64, 0u64);
    for p in progress {
        if p.total > 0 && !p.component.is_empty() && p.component != "pack" {
            done += p.done.min(p.total);
            total += p.total;
        }
    }
    if total == 0 {
        return 0;
    }
    (done.saturating_mul(100) / total).min(100) as u32
}

/// ETA in seconds from overall done/total and elapsed time, or `None` when
/// there is nothing to estimate from. Pure; tested.
pub fn overall_eta(progress: &[Progress], elapsed_secs: u64) -> Option<u64> {
    let (mut done, mut total) = (0u64, 0u64);
    for p in progress {
        if p.total > 0 && !p.component.is_empty() && p.component != "pack" {
            done += p.done.min(p.total);
            total += p.total;
        }
    }
    if total == 0 || done == 0 || elapsed_secs == 0 || done >= total {
        return None;
    }
    let per_sec = done as f64 / elapsed_secs as f64;
    if per_sec <= 0.0 {
        return None;
    }
    Some(((total - done) as f64 / per_sec).round() as u64)
}

/// Apply the tray title/tooltip/menu status for the current install state.
/// `pct`/`eta` are precomputed by the caller (throttled). No-op without a tray.
fn set_tray_progress(
    app: &tauri::AppHandle,
    mgr: &PackManager,
    title: Option<String>,
    tooltip: String,
    status: String,
) {
    let item = mgr.tray.lock().unwrap().status_item.clone();
    if let Some(item) = item {
        let _ = item.set_text(&status);
    }
    if let Some(tray) = app.tray_by_id("main") {
        let mut st = mgr.tray.lock().unwrap();
        if st.title != title {
            let _ = tray.set_title(title.as_deref());
            st.title = title;
        }
        let _ = tray.set_tooltip(Some(tooltip));
    }
}

/// Clear the tray title/tooltip when no install is running.
fn clear_tray_progress(app: &tauri::AppHandle, mgr: &PackManager) {
    set_tray_progress(app, mgr, None, "Xenon".into(), "Local pack: ready ✓".into());
}

/// Install one component. `emit` receives progress; `cancel` is polled.
/// Licence acceptance is checked by the caller (`pack_install`).
pub async fn install_component(
    comp: &Component,
    roots: &PackRoots,
    cancel: &(dyn Fn() -> bool + Send + Sync),
    emit: &(dyn Fn(Progress) + Send + Sync),
) -> Result<()> {
    cancelled(cancel)?;
    let id = comp.id.clone();
    let emit_c = |done: u64, total: u64, phase: &str| {
        emit(Progress {
            component: id.clone(),
            done,
            total,
            phase: phase.to_string(),
        });
    };

    if comp.kind == Kind::Duplex {
        return install_duplex(comp, roots, cancel, &emit_c).await;
    }
    require_real_sha(&comp.sha256, &comp.id)?;

    // Existing files with matching hash are adopted as installed. Hashing (on
    // a cache miss) runs off the async/UI thread via `spawn_blocking`.
    if comp.kind != Kind::Tts {
        let p = target_path(comp, roots);
        let cache_file = verify_cache_path();
        let expected = comp.sha256.clone();
        let size = comp.size;

        let meta = std::fs::metadata(&p).ok();
        let present = meta.as_ref().map(|m| m.is_file()).unwrap_or(false);
        let size_ok = meta
            .as_ref()
            .map(|m| size == 0 || m.len() == size)
            .unwrap_or(false);
        if present && size_ok {
            match cache_lookup(&p, &expected, &cache_file) {
                Some(true) => {
                    emit_c(size, size, "done");
                    return Ok(());
                }
                Some(false) => { /* cached mismatch → corrupt, refetch below */ }
                None => {
                    emit_c(0, size, "verifying");
                    let p2 = p.clone();
                    let exp2 = expected.clone();
                    let cf2 = cache_file.clone();
                    let ok =
                        tokio::task::spawn_blocking(move || verify_sha_cached(&p2, &exp2, &cf2))
                            .await
                            .unwrap_or(false);
                    if ok {
                        emit_c(size, size, "done");
                        return Ok(());
                    }
                }
            }
        }
        if p.is_file() {
            let _ = std::fs::remove_file(&p);
        }
    }
    require_real_sha(&comp.sha256, &comp.id)?;
    if comp.url.is_empty() {
        bail!("component {} has no url", comp.id);
    }

    if comp.kind == Kind::Tts && comp.archive.is_some() {
        install_archive(comp, roots, cancel, &emit_c).await?;
    } else {
        let dest = target_path(comp, roots);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let total = comp.size;
        emit_c(0, total, "download");
        let mut progress = |done: u64, tot: u64| {
            let total = if tot > 0 { tot } else { total };
            emit_c(done, total, "download");
        };
        engine::download_verified_cancellable(
            &comp.url,
            &dest,
            Some(&comp.sha256),
            &mut progress,
            cancel,
        )
        .await?;
        emit_c(total, total, "verify");
    }
    cancelled(cancel)?;
    emit_c(comp.size, comp.size, "done");
    Ok(())
}

async fn install_duplex(
    comp: &Component,
    roots: &PackRoots,
    cancel: &(dyn Fn() -> bool + Send + Sync),
    emit_c: &(dyn Fn(u64, u64, &str) + Send + Sync),
) -> Result<()> {
    // Fail closed before touching disk on placeholder / malformed checksums.
    let files_to_check = comp.duplex_files();
    if files_to_check.is_empty() {
        require_real_sha(&comp.sha256, &comp.id)?;
    } else {
        for f in &files_to_check {
            require_real_sha(&f.sha256, &format!("{}:{}", comp.id, f.file))?;
        }
    }

    let already = {
        let comp = comp.clone();
        let roots = roots.clone();
        let cache = verify_cache_path();
        tokio::task::spawn_blocking(move || is_installed_cached(&comp, &roots, &cache))
            .await
            .unwrap_or(false)
    };
    if already {
        let size = comp.download_size();
        emit_c(size, size, "done");
        return Ok(());
    }

    let total = comp.download_size();
    let mut offset = 0u64;
    emit_c(0, total, "download");
    let dest_root = target_path(comp, roots);
    let dest_root_preexisted = dest_root.exists();
    std::fs::create_dir_all(&dest_root)?;

    let files = comp.duplex_files();
    if files.is_empty() {
        // Legacy kind=duplex archive runtime pack. Keep the `.partial` →
        // rename + verify guarantee; extraction is performed by the runtime
        // pack builder, not the per-file model components.
        require_real_sha(&comp.sha256, &comp.id)?;
        if comp.url.is_empty() {
            bail!("component {} has no url", comp.id);
        }
        let file_name = if comp.file.is_empty() {
            "runtime.tar.gz"
        } else {
            &comp.file
        };
        let dest = dest_root.join(file_name);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut progress = |done: u64, _tot: u64| {
            let total = if total > 0 { total } else { done };
            emit_c(done, total, "download");
        };
        if let Err(e) = engine::download_verified_cancellable_partial(
            &comp.url,
            &dest,
            Some(&comp.sha256),
            &mut progress,
            cancel,
        )
        .await
        {
            // Atomic: no half-installed dir on sha mismatch (or any
            // download failure) — nothing was extracted; remove only what we
            // created. Sha mismatch removes `.partial` itself.
            if !dest_root_preexisted {
                let _ = std::fs::remove_dir_all(&dest_root);
            }
            return Err(e);
        }
        if let Some(archive_type) = comp.archive.as_deref() {
            let work = dest_root.join(".extract.tmp");
            let _ = std::fs::remove_dir_all(&work);
            std::fs::create_dir_all(&work)?;
            match archive_type {
                "tar.gz" => engine::extract_tar_gz(&dest, &work)?,
                "tar.bz2" => engine::extract_tar_bz2(&dest, &work)?,
                other => bail!("unsupported archive type {other:?}"),
            }
            let src = find_single_top_dir(&work).unwrap_or_else(|| work.clone());
            // Merge extracted runtime into `<id>/`, then remove the archive
            // after all contents are safely in place.
            copy_dir(&src, &dest_root)?;
            let _ = std::fs::remove_dir_all(&work);
            let _ = std::fs::remove_file(&dest);
            std::fs::write(dest_root.join(".xenon-duplex-installed"), b"ok\n")?;
        }
    } else {
        for f in &files {
            cancelled(cancel)?;
            validate_relative_file(&f.file, &comp.id)?;
            require_real_sha(&f.sha256, &format!("{}:{}", comp.id, f.file))?;
            if f.url.is_empty() {
                bail!("component {} file {} has no url", comp.id, f.file);
            }
            let dest = dest_root.join(&f.file);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // Resume individual `<file>.partial` downloads; sha256 mismatch
            // removes that `.partial`, never renames it into place.
            let snapshot = offset;
            let mut progress = |done_file: u64, _tot: u64| {
                let total = if total > 0 {
                    total
                } else {
                    snapshot + done_file
                };
                emit_c(
                    (snapshot + done_file).min(total.max(snapshot + done_file)),
                    total,
                    "download",
                );
            };
            if !(dest.is_file()
                && std::fs::metadata(&dest)
                    .map(|m| m.len() == f.size)
                    .unwrap_or(false)
                && verify_sha_cached(&dest, &f.sha256, &verify_cache_path()))
            {
                if dest.is_file() {
                    let _ = std::fs::remove_file(&dest);
                }
                engine::download_verified_cancellable_partial(
                    &f.url,
                    &dest,
                    Some(&f.sha256),
                    &mut progress,
                    cancel,
                )
                .await?;
            }
            offset += f.size;
            emit_c(offset, total, "download");
        }
    }
    cancelled(cancel)?;
    emit_c(total, total, "verify");
    emit_c(total, total, "done");
    Ok(())
}

async fn install_archive(
    comp: &Component,
    roots: &PackRoots,
    cancel: &(dyn Fn() -> bool + Send + Sync),
    emit: &(dyn Fn(u64, u64, &str) + Send + Sync),
) -> Result<()> {
    let final_dir = target_path(comp, roots);
    let work = roots.models.join(format!(".{}.part", comp.id));
    std::fs::create_dir_all(&roots.models)?;
    let _ = std::fs::remove_dir_all(&work);

    let archive_path = roots.models.join(format!("{}.download", comp.file));
    let total = comp.size;
    emit(0, total, "download");
    let mut progress = |done: u64, tot: u64| {
        let total = if tot > 0 { tot } else { total };
        emit(done, total, "download");
    };
    engine::download_verified_cancellable(
        &comp.url,
        &archive_path,
        Some(&comp.sha256),
        &mut progress,
        cancel,
    )
    .await?;

    cancelled(cancel)?;
    emit(total, total, "verify");

    // Build in a hidden temp dir; publish with an atomic rename into `final_dir`.
    // A crash/cancel mid-extract leaves only `work`, never a half `final_dir`.
    let work = roots.models.join(format!(".{}.part", comp.id));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    match comp.archive.as_deref() {
        Some("tar.bz2") => engine::extract_tar_bz2(&archive_path, &work)?,
        Some("tar.gz") => engine::extract_tar_gz(&archive_path, &work)?,
        other => bail!("unsupported archive type {other:?}"),
    }
    cancelled(cancel)?;
    emit(total, total, "extract");

    // archives usually wrap a single top dir; move it into place atomically
    let src = find_single_top_dir(&work).unwrap_or_else(|| work.clone());
    if let Some(parent) = final_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // swap via a backup so `final_dir` never exists half-populated
    let backup = roots.models.join(format!(".{}.old", comp.id));
    let _ = std::fs::remove_dir_all(&backup);
    let had_old = final_dir.exists();
    if had_old {
        std::fs::rename(&final_dir, &backup)?;
    }
    let publish = if src != work {
        std::fs::rename(&src, &final_dir)
    } else {
        std::fs::rename(&work, &final_dir)
    };
    if let Err(e) = publish {
        // rename can fail across filesystems; copy into a temp then rename
        let tmp_new = roots.models.join(format!(".{}.new", comp.id));
        let _ = std::fs::remove_dir_all(&tmp_new);
        copy_dir(&src, &tmp_new)?;
        std::fs::rename(&tmp_new, &final_dir)?;
        let _ = e;
    }
    if had_old {
        let _ = std::fs::remove_dir_all(&backup);
    }
    let _ = std::fs::remove_dir_all(&work);
    let _ = std::fs::remove_file(&archive_path);
    Ok(())
}

fn find_single_top_dir(work: &Path) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for e in std::fs::read_dir(work).ok()? {
        let e = e.ok()?;
        let p = e.path();
        if p.is_dir() {
            dirs.push(p);
        } else {
            files.push(p);
        }
    }
    if dirs.len() == 1 && files.is_empty() {
        dirs.into_iter().next()
    } else {
        None
    }
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let p = e.path();
        let to = dst.join(e.file_name());
        if p.is_dir() {
            copy_dir(&p, &to)?;
        } else {
            std::fs::copy(&p, &to)?;
        }
    }
    Ok(())
}

/// Remove only this component's files.
pub fn remove_component(comp: &Component, roots: &PackRoots) -> Result<()> {
    let p = target_path(comp, roots);
    if p.is_dir() {
        std::fs::remove_dir_all(&p)?;
    } else if p.exists() {
        std::fs::remove_file(&p)?;
        let _ = std::fs::remove_file(format!("{}.part", p.display()));
    }
    Ok(())
}

// --------------------------------------------------------- config path rule

/// Default-value candidates for a config path field (production roots).
pub fn defaults_for(field: &str) -> Vec<String> {
    let paths: Vec<std::path::PathBuf> = match field {
        "whisper_model_path" => crate::config::default_whisper_candidates(),
        "vad_model_path" => crate::config::default_vad_candidates(),
        "wake_model_path" => crate::config::default_wake_candidates(),
        "tts_model_dir" => crate::config::default_tts_candidates(),
        _ => Vec::new(),
    };
    paths
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect()
}

/// Pure: apply *target* only if *current* is empty, equals a known default,
/// equals the target, or points at a missing file. Never overrides a
/// user-customised path to an existing file.
pub fn path_applies(
    current: &str,
    defaults: &[String],
    target: &Path,
    file_exists: &dyn Fn(&Path) -> bool,
) -> bool {
    let current = current.trim();
    if current.is_empty() {
        return true;
    }
    if current == target.to_string_lossy() {
        return true;
    }
    if defaults.iter().any(|d| d == current) {
        return true;
    }
    !file_exists(Path::new(current))
}

fn set_path(
    cfg_field: &mut String,
    target: &Path,
    field: &str,
    file_exists: &dyn Fn(&Path) -> bool,
) {
    let defaults = defaults_for(field);
    if path_applies(cfg_field, &defaults, target, file_exists) {
        *cfg_field = target.to_string_lossy().to_string();
    }
}

/// After installing, point matching config fields at the pack ONLY when the
/// user hasn't customised them. `file_exists` is injected for purity.
pub fn apply_config_paths(
    cfg: &mut XenonConfig,
    installed: &[&Component],
    models_root: &Path,
    file_exists: &dyn Fn(&Path) -> bool,
) {
    let default_reflex = engine::manifest()
        .models
        .iter()
        .find(|m| m.default)
        .map(|m| m.id.clone())
        .unwrap_or_default();
    for comp in installed {
        match comp.kind {
            Kind::Stt => {
                let t = models_root.join(&comp.file);
                set_path(
                    &mut cfg.whisper_model_path,
                    &t,
                    "whisper_model_path",
                    file_exists,
                );
            }
            Kind::Wake => {
                let t = models_root.join(&comp.file);
                set_path(&mut cfg.wake_model_path, &t, "wake_model_path", file_exists);
            }
            Kind::Vad => {
                let t = models_root.join(&comp.file);
                set_path(&mut cfg.vad_model_path, &t, "vad_model_path", file_exists);
            }
            Kind::Tts => {
                let t = models_root.join(comp.dir.clone().unwrap_or_default());
                set_path(&mut cfg.tts_model_dir, &t, "tts_model_dir", file_exists);
            }
            Kind::Reflex => {
                // `reflex_model` is an id, not a path.
                let model = comp.model_id().to_string();
                if cfg.reflex_model.trim().is_empty()
                    || cfg.reflex_model == model
                    || (!default_reflex.is_empty() && cfg.reflex_model == default_reflex)
                {
                    cfg.reflex_model = model;
                }
            }
            Kind::Duplex => { /* AmphionLive component; no pipeline config rewrite */ }
        }
    }
}

// ------------------------------------------------------------------ commands

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackComponentInfo {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub size: u64,
    pub licence: String,
    pub licence_url: String,
    pub requires_accept: bool,
    pub installed: bool,
    /// Effective manifest differs from what is installed (ADR-0010 offer).
    pub update_available: bool,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PackManifestInfo {
    pub schema: u32,
    pub serial: u64,
    pub engine_tag: String,
    pub engine_installed: bool,
    pub engine_licence: String,
    pub components: Vec<PackComponentInfo>,
    pub tiers: std::collections::BTreeMap<String, Tier>,
    /// Per-tier `update_available` (mirrors `tiers`).
    pub tier_updates: std::collections::BTreeMap<String, bool>,
    /// True when any tier/component has an update available.
    pub update_available: bool,
    pub recommended_tier: String,
    pub recommendation: Recommendation,
    pub device: DeviceInfo,
    /// A pack install is running right now (the window may have been closed).
    pub installing: bool,
    /// Latest progress per component (empty when nothing has run yet).
    pub progress: Vec<Progress>,
}

/// True when the component is installed per the bundled entry but the
/// effective (newer) manifest names different content (sha/size) that is not
/// currently in place — i.e. an upgrade is on offer (ADR-0010). A component
/// that is not installed at all is not an update.
fn component_update_available(comp: &Component, roots: &PackRoots, bundled: &PackManifest) -> bool {
    if is_installed(comp, roots) {
        return false;
    }
    match find_component(bundled, &comp.id) {
        Some(old) if old.sha256 != comp.sha256 || old.size != comp.size => is_installed(old, roots),
        _ => false,
    }
}

/// Installed engine tag (dir under `engines/` containing `bin/llama-server`).
fn installed_engine_tag(engines: &Path) -> Option<String> {
    let mut tags: Vec<String> = std::fs::read_dir(engines)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|t| engine::find_bin(&engines.join(t)).is_some())
        .collect();
    tags.sort();
    tags.pop()
}

/// Engine update offered when an installed tag differs from the effective one.
fn engine_update_available(man: &PackManifest, roots: &PackRoots) -> bool {
    match installed_engine_tag(&roots.engines) {
        Some(tag) => tag != man.engine.tag,
        None => false,
    }
}

fn component_info(
    comp: &Component,
    roots: &PackRoots,
    bundled: &PackManifest,
) -> PackComponentInfo {
    PackComponentInfo {
        id: comp.id.clone(),
        kind: match comp.kind {
            Kind::Stt => "stt",
            Kind::Wake => "wake",
            Kind::Vad => "vad",
            Kind::Tts => "tts",
            Kind::Reflex => "reflex",
            Kind::Duplex => "duplex",
        }
        .to_string(),
        name: comp.display_name().to_string(),
        size: comp.download_size(),
        licence: comp.licence.clone(),
        licence_url: comp.licence_url.clone(),
        requires_accept: comp.requires_accept,
        installed: is_installed(comp, roots),
        update_available: component_update_available(comp, roots, bundled),
        file: comp.file.clone(),
        dir: comp.dir.clone(),
        model_id: comp.model_id.clone(),
    }
}

#[tauri::command]
pub async fn pack_device() -> DeviceInfo {
    let app_data = crate::config::models_dir();
    tokio::task::spawn_blocking(move || device_info(&app_data))
        .await
        .unwrap_or_else(|_| device_info(&crate::config::models_dir()))
}

#[tauri::command]
pub async fn pack_manifest(
    mgr: tauri::State<'_, Arc<PackManager>>,
) -> Result<PackManifestInfo, String> {
    let man = crate::pack_remote::effective_manifest();
    let bundled = bundled_manifest();
    let roots = PackRoots::production();
    let device = pack_device().await;
    let rec = recommend(&device, &man);
    let engine_tag = man.engine.tag.clone();
    let engine_installed = engine::find_bin(&roots.engines.join(&engine_tag)).is_some();
    // Hashing (cache miss) is blocking — keep it off the UI/async thread.
    let man2 = man.clone();
    let bundled2 = bundled.clone();
    let roots2 = roots.clone();
    let mut components: Vec<PackComponentInfo> = tokio::task::spawn_blocking(move || {
        man2.components
            .iter()
            .map(|c| component_info(c, &roots2, &bundled2))
            .collect()
    })
    .await
    .unwrap_or_default();
    let engine_update = engine_update_available(&man, &roots);
    components.push(PackComponentInfo {
        id: ENGINE_ID.to_string(),
        kind: ENGINE_ID.to_string(),
        name: "Inference engine (llama.cpp)".to_string(),
        size: 0,
        licence: "MIT".to_string(),
        licence_url: "https://github.com/ggml-org/llama.cpp/blob/master/LICENSE".to_string(),
        requires_accept: false,
        installed: engine_installed,
        update_available: engine_update,
        file: String::new(),
        dir: None,
        model_id: None,
    });
    // Per-tier upgrade flag: any component (or the engine) in the tier has
    // an update available. `tier_updates` mirrors `tiers`.
    let tier_updates: std::collections::BTreeMap<String, bool> = man
        .tiers
        .iter()
        .map(|(name, tier)| {
            let upd = tier.components.iter().any(|id| {
                if id == ENGINE_ID {
                    engine_update
                } else {
                    components.iter().any(|c| &c.id == id && c.update_available)
                }
            });
            (name.clone(), upd)
        })
        .collect();
    let any_update = tier_updates.values().any(|v| *v);
    Ok(PackManifestInfo {
        schema: man.schema,
        serial: man.serial,
        engine_tag: man.engine.tag.clone(),
        engine_installed,
        engine_licence: "MIT".to_string(),
        components,
        tiers: man.tiers.clone(),
        tier_updates,
        update_available: any_update,
        recommended_tier: rec.tier.clone(),
        recommendation: rec,
        device,
        installing: mgr.installing(),
        progress: mgr.progress(),
    })
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PackInstallArgs {
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub components: Option<Vec<String>>,
    #[serde(default)]
    pub accepted_licences: Vec<String>,
}

/// One pack install at a time; components sequential; cancellable.
///
/// Downloads are owned by the backend: closing the onboarding window does not
/// cancel them. `installing` / `progress` on `PackManager` let a reopened
/// window show live state; the menu bar mirrors the overall percentage
/// (title + tooltip + status item) and a notification fires on completion.
#[tauri::command]
pub async fn pack_install(
    app: tauri::AppHandle,
    mgr: tauri::State<'_, Arc<PackManager>>,
    cfg: tauri::State<'_, crate::ui::ArcRwLockConfig>,
    args: PackInstallArgs,
) -> Result<(), String> {
    let _guard = mgr
        .install_lock
        .try_lock()
        .map_err(|_| "a pack install is already in progress".to_string())?;
    let _ = mgr.cancel_tx.send_replace(false);
    mgr.installing.store(true, Ordering::SeqCst);
    let tts_on = cfg.read().await.tts_enabled;
    let mgr = mgr.inner().clone();
    let res = pack_install_run(&app, &mgr, &cfg, args).await;
    mgr.installing.store(false, Ordering::SeqCst);
    match &res {
        Ok(()) => {
            clear_tray_progress(&app, &mgr);
            notify("Xenon is ready — fully local");
            if tts_on {
                speak(&app, "Xenon is ready — fully local.");
            }
        }
        Err(e) if e == "cancelled" => clear_tray_progress(&app, &mgr),
        Err(e) => {
            let short = short_reason(e);
            set_tray_progress(
                &app,
                &mgr,
                None,
                "Xenon".into(),
                "Local pack: failed — open Settings to retry".into(),
            );
            notify(&format!("Local pack download failed: {short}"));
        }
    }
    res
}

/// First component of an error string (`"<id>: <reason>"` → `"<id> — <reason>"`).
fn short_reason(err: &str) -> String {
    // Notification body must stay short; truncate long tail text.
    const MAX: usize = 160;
    let s = match err.split_once(": ") {
        Some((id, reason)) => format!("{id} — {reason}"),
        None => err.to_string(),
    };
    if s.chars().count() > MAX {
        let mut out: String = s.chars().take(MAX - 1).collect();
        out.push('…');
        out
    } else {
        s
    }
}

/// Post a macOS notification via `osascript` (no new dependency).
pub(crate) fn notify(message: &str) {
    let script = format!(
        "display notification {} with title {}",
        osascript_str(message),
        osascript_str("Xenon")
    );
    // ponytail: stress-harness seam only; unset in production.
    let bin = std::env::var("XENON_STRESS_OSASCRIPT").unwrap_or_else(|_| "osascript".into());
    let _ = std::process::Command::new(bin)
        .arg("-e")
        .arg(script)
        .spawn();
}

/// Quote a string for an AppleScript string literal.
fn osascript_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Pet speaks a short line through the existing TTS path (no new Pet State).
fn speak(app: &tauri::AppHandle, text: &str) {
    if let Some(rt) = app.try_state::<crate::runtime::Runtime>() {
        let _ = rt.tts_handle().speak(text);
    }
}

/// Body of `pack_install` (flags/tooltip are handled by the wrapper).
async fn pack_install_run(
    app: &tauri::AppHandle,
    mgr: &Arc<PackManager>,
    cfg: &crate::ui::ArcRwLockConfig,
    args: PackInstallArgs,
) -> Result<(), String> {
    use tauri::Emitter;

    let man = crate::pack_remote::effective_manifest();
    let roots = PackRoots::production();
    let ids = expand_selection(&man, args.tier.as_deref(), args.components.as_deref())
        .map_err(|e| e.to_string())?;

    // AmphionLive (`amphion-rt`, `amphion-*`) is Apple Silicon only; refuse
    // before any disk or network work on non-arm64 machines.
    let device = device_info(&app_data_dir());
    for id in &ids {
        check_amphion_component_platform(id, &device).map_err(|e| e.to_string())?;
    }

    let cancel = mgr.cancelled_fn();
    let app2 = app.clone();
    let mgr2 = mgr.clone();
    // Overall progress across every component of THIS install (not per file).
    let overall = std::sync::Mutex::new(Vec::<Progress>::new());
    let start = std::time::Instant::now();
    let last_tray = std::sync::Mutex::new(std::time::Instant::now());
    let emit = move |p: Progress| {
        mgr2.record(&p);
        {
            let mut ov = overall.lock().unwrap();
            match ov.iter_mut().find(|q| q.component == p.component) {
                Some(slot) => *slot = p.clone(),
                None => ov.push(p.clone()),
            }
        }
        // Menu bar at most 2×/s.
        let now = std::time::Instant::now();
        let due = {
            let mut lt = last_tray.lock().unwrap();
            if now.duration_since(*lt) >= std::time::Duration::from_millis(500) {
                *lt = now;
                true
            } else {
                false
            }
        };
        if due {
            let ov = overall.lock().unwrap();
            let pct = overall_percent(&ov);
            let eta = overall_eta(&ov, start.elapsed().as_secs());
            let cur = ov
                .iter()
                .find(|q| q.phase == "download" || q.phase == "verifying" || q.phase == "extract");
            let (comp, done, total) = cur
                .map(|q| (q.component.clone(), q.done, q.total))
                .unwrap_or_default();
            set_tray_progress(
                &app2,
                &mgr2,
                Some(tray_title(pct)),
                tray_tooltip(&comp, done, total, eta),
                tray_status_line(pct, eta),
            );
        }
        let _ = app2.emit(PACK_EVENT, &p);
    };

    let mut installed: Vec<Component> = Vec::new();

    for id in &ids {
        if cancel() {
            emit(Progress {
                component: id.clone(),
                done: 0,
                total: 0,
                phase: "cancelled".into(),
            });
            return Err("cancelled".into());
        }
        if id == ENGINE_ID {
            match install_engine(&man, &roots, &cancel, &emit).await {
                Ok(()) => {}
                Err(e) if is_cancelled_err(&e) => {
                    emit(Progress {
                        component: id.clone(),
                        done: 0,
                        total: 0,
                        phase: "cancelled".into(),
                    });
                    return Err("cancelled".into());
                }
                Err(e) => {
                    emit(Progress {
                        component: id.clone(),
                        done: 0,
                        total: 0,
                        phase: "error".into(),
                    });
                    return Err(format!("{id}: {e}"));
                }
            }
            continue;
        }
        let comp = find_component(&man, id)
            .ok_or_else(|| format!("unknown component '{id}'"))?
            .clone();
        if comp.requires_accept {
            let ok = args
                .accepted_licences
                .iter()
                .any(|l| l == &comp.licence || l == &comp.id || l == comp.model_id());
            if !ok {
                return Err(format!(
                    "licence {} must be accepted before downloading {}",
                    comp.licence, comp.name
                ));
            }
        }
        match install_component(&comp, &roots, &cancel, &emit).await {
            Ok(()) => installed.push(comp),
            Err(e) if is_cancelled_err(&e) => {
                emit(Progress {
                    component: id.clone(),
                    done: 0,
                    total: 0,
                    phase: "cancelled".into(),
                });
                return Err("cancelled".into());
            }
            Err(e) => {
                emit(Progress {
                    component: id.clone(),
                    done: 0,
                    total: 0,
                    phase: "error".into(),
                });
                return Err(format!("{id}: {e}"));
            }
        }
    }

    // config paths: only when not user-customised
    if !installed.is_empty() {
        let refs: Vec<&Component> = installed.iter().collect();
        let mut w = cfg.write().await;
        apply_config_paths(&mut w, &refs, &roots.models, &|p| p.exists());
        for comp in &installed {
            if comp.requires_accept {
                let mid = comp.model_id().to_string();
                if !w.reflex_licence_accepted.contains(&mid) {
                    w.reflex_licence_accepted.push(mid);
                }
            }
        }
        let _ = w.save();
    }

    emit(Progress {
        component: "pack".into(),
        done: 1,
        total: 1,
        phase: "done".into(),
    });
    Ok(())
}

async fn install_engine(
    man: &PackManifest,
    roots: &PackRoots,
    cancel: &(dyn Fn() -> bool + Send + Sync),
    emit: &(dyn Fn(Progress) + Send + Sync),
) -> Result<()> {
    cancelled(cancel)?;
    let profile: CpuProfile = engine::detect();
    let arch = profile.pack_arch();
    let tag = man.engine.tag.clone();
    let engine_dir = roots.engines.join(&tag);
    if engine::find_bin(&engine_dir).is_some() {
        emit(Progress {
            component: ENGINE_ID.into(),
            done: 1,
            total: 1,
            phase: "done".into(),
        });
        return Ok(());
    }
    let asset = man
        .engine
        .assets
        .get(arch)
        .ok_or_else(|| anyhow!("no engine asset for arch {arch}"))?;
    require_real_sha(&asset.sha256, "engine pack")?;
    std::fs::create_dir_all(&engine_dir)?;
    let pack_path = roots
        .engines
        .join(format!("xenon-engine-{tag}-{arch}.tar.gz"));
    let id = ENGINE_ID.to_string();
    let emit_c = |done: u64, total: u64, phase: &str| {
        emit(Progress {
            component: id.clone(),
            done,
            total,
            phase: phase.to_string(),
        });
    };
    emit_c(0, 0, "download");
    let mut progress = |done: u64, tot: u64| emit_c(done, tot, "download");
    engine::download_verified_cancellable(
        &asset.url,
        &pack_path,
        Some(&asset.sha256),
        &mut progress,
        cancel,
    )
    .await?;
    cancelled(cancel)?;
    emit_c(1, 1, "extract");
    engine::extract_tar_gz(&pack_path, &engine_dir)?;
    let _ = std::process::Command::new("xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&engine_dir)
        .status();
    if let Some(bin) = engine::find_bin(&engine_dir) {
        engine::make_executable(&bin);
    }
    let _ = std::fs::remove_file(&pack_path);
    emit_c(1, 1, "done");
    Ok(())
}

#[tauri::command]
pub async fn pack_cancel(mgr: tauri::State<'_, Arc<PackManager>>) -> Result<(), String> {
    mgr.cancel();
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
pub struct PackRemoveArgs {
    pub component: String,
}

#[tauri::command]
pub async fn pack_remove(args: PackRemoveArgs) -> Result<(), String> {
    let man = crate::pack_remote::effective_manifest();
    let bundled = bundled_manifest();
    let roots = PackRoots::production();
    if args.component == ENGINE_ID {
        let dir = roots.engines.join(&man.engine.tag);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    // Remove every known target for this id (effective + bundled manifest),
    // so an older installed file is cleaned up after a remote rename.
    let comps: Vec<&Component> = [&man, &bundled]
        .into_iter()
        .filter_map(|m| find_component(m, &args.component))
        .collect();
    if comps.is_empty() {
        return Err(format!("unknown component '{}'", args.component));
    }
    for comp in comps {
        remove_component(comp, &roots).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use tar::Builder as TarBuilder;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    fn dev(arch: &str, profile: &str, ram: f64, free: f64) -> DeviceInfo {
        DeviceInfo {
            arch: arch.into(),
            model: String::new(),
            cpu_brand: String::new(),
            physical_cores: 12,
            logical_cores: 24,
            cpu_profile: profile.into(),
            ram_gb: ram,
            gpus: vec![],
            free_disk_gb: free,
            macos: String::new(),
        }
    }

    #[test]
    fn parsers_on_fixture_strings() {
        assert_eq!(parse_sysctl_u64("  12 \n"), Some(12));
        assert_eq!(parse_sysctl_u64("nope"), None);
        assert_eq!(parse_ram_gb("17179869184"), Some(16.0));
        assert_eq!(parse_ram_gb("8589934592"), Some(8.0));
        assert_eq!(parse_ram_gb(""), None);
        assert_eq!(free_gb_from_blocks(1 << 20, 4096), 4.0);
        assert_eq!(normalize_arch("aarch64"), "arm64");
        assert_eq!(normalize_arch("x86_64"), "x86_64");
        assert_eq!(friendly_model_name("MacPro6,1"), "Mac Pro");
        assert_eq!(friendly_model_name("MacBookAir9,1"), "MacBook Air");
        assert_eq!(friendly_model_name("Macmini9,1"), "Mac mini");
        assert_eq!(friendly_model_name("Unknown99,3"), "Unknown99");
        assert_eq!(friendly_model_name(""), "");
    }

    #[test]
    fn parse_gpus_fixture() {
        let json = r#"{
            "SPDisplaysDataType": [
                {"_name": "Apple M1", "spdisplays_chipset-model": "Apple M1", "sppci_model": "M1"},
                {"_name": "AMD Radeon Pro 5500M", "spdisplays_vendor": "AMD"}
            ]
        }"#;
        assert_eq!(parse_gpus(json), vec!["Apple M1", "AMD Radeon Pro 5500M"]);
        assert!(parse_gpus("not json").is_empty());
        assert!(parse_gpus(r#"{"SPDisplaysDataType": []}"#).is_empty());
        // dedup by first non-empty name
        let dup = r#"{"SPDisplaysDataType":[{"_name":"X","sppci_model":"Y"}]}"#;
        assert_eq!(parse_gpus(dup), vec!["X"]);
    }

    #[test]
    fn recommend_bundled_rules() {
        let man = bundled_manifest();
        // Xeon x86-avx, 64 GB → full / lfm3
        let r = recommend(&dev("x86_64", "x86-avx", 64.0, 400.0), &man);
        assert_eq!(r.tier, "full", "{r:?}");
        assert_eq!(r.reflex.as_deref(), Some("lfm3-1.7b"), "{r:?}");
        assert!(r.components.contains(&"engine".to_string()));
        // arm64 8 GB → full
        let r = recommend(&dev("arm64", "apple", 8.0, 200.0), &man);
        assert_eq!(r.tier, "full", "{r:?}");
        // 4 GB RAM → lite
        let r = recommend(&dev("arm64", "apple", 4.0, 200.0), &man);
        assert_eq!(r.tier, "lite", "{r:?}");
        // <3 GB free → lite
        let r = recommend(&dev("arm64", "apple", 16.0, 2.0), &man);
        assert_eq!(r.tier, "lite", "{r:?}");
        // x86-avx2 8 GB → full
        let r = recommend(&dev("x86_64", "x86-avx2", 8.0, 200.0), &man);
        assert_eq!(r.tier, "full", "{r:?}");
        // x86-avx2 4 GB → lite (ram floor first)
        let r = recommend(&dev("x86_64", "x86-avx2", 4.0, 200.0), &man);
        assert_eq!(r.tier, "lite", "{r:?}");
        // no rule matches → standard fallback
        let mut m2 = man.clone();
        m2.recommend.clear();
        let r = recommend(&dev("arm64", "apple", 8.0, 200.0), &m2);
        assert_eq!(r.tier, "standard", "{r:?}");
    }

    #[test]
    fn recommend_reflex_override_swaps_component() {
        let man = bundled_manifest();
        let r = recommend(&dev("x86_64", "x86-avx", 64.0, 400.0), &man);
        assert!(
            r.components.contains(&"reflex-lfm3-1.7b".to_string()),
            "{r:?}"
        );
        assert!(
            !r.components.contains(&"reflex-qwen3-0.6b".to_string()),
            "{r:?}"
        );
    }

    #[test]
    fn manifest_is_complete_and_real() {
        let man = bundled_manifest();
        assert_eq!(man.schema, 2);
        assert_eq!(man.serial, 4);
        assert!(!man.engine.tag.is_empty());
        assert!(man.engine.assets.contains_key("arm64"));
        assert!(man.engine.assets.contains_key("x86_64"));
        assert_eq!(man.components.len(), 13);
        for a in man.engine.assets.values() {
            assert!(a.url.starts_with("https://"), "{}", a.url);
            assert_eq!(a.sha256.len(), 64, "{}", a.sha256);
        }
        for c in &man.components {
            assert!(!c.licence.is_empty(), "{}", c.id);
            if c.kind == Kind::Duplex && !c.files.is_empty() {
                // Per-file downloads: top-level file/url/sha256 need not be set.
                assert!(!c.files.is_empty(), "{}", c.id);
                for f in &c.files {
                    assert!(!f.file.is_empty(), "{}:{}", c.id, f.file);
                    assert!(f.url.starts_with("https://"), "{}:{}", c.id, f.url);
                    assert_eq!(f.sha256.len(), 64, "{}:{}", c.id, f.file);
                    assert!(
                        f.sha256.chars().all(|x| x.is_ascii_hexdigit()),
                        "{}:{}",
                        c.id,
                        f.file
                    );
                    assert!(f.size > 0, "{}:{}", c.id, f.file);
                }
                c.validate().unwrap();
                continue;
            }
            assert!(c.url.starts_with("https://"), "{}", c.id);
            assert_eq!(c.sha256.len(), 64, "{}", c.id);
            assert!(c.sha256.chars().all(|x| x.is_ascii_hexdigit()), "{}", c.id);
            assert!(!c.file.is_empty(), "{}", c.id);
            c.validate().unwrap();
        }
        // every tier references known components
        for (name, t) in &man.tiers {
            for id in &t.components {
                assert!(
                    id == ENGINE_ID || find_component(&man, id).is_some(),
                    "tier {name} references unknown {id}"
                );
            }
        }
        // bundled voice hashes cross-checked against HF LFS oids
        let vad = find_component(&man, "vad-silero-v6.2.0").unwrap();
        assert_eq!(
            vad.sha256,
            "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987"
        );
        assert_eq!(vad.size, 885098);
        let stt = find_component(&man, "stt-whisper-base-en").unwrap();
        assert_eq!(
            stt.sha256,
            "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002"
        );
        assert_eq!(stt.size, 147964211);
        let tts = find_component(&man, "tts-kokoro-multi-v1_0").unwrap();
        assert_eq!(tts.dir.as_deref(), Some("kokoro-multi-lang-v1_0"));
        assert_eq!(
            tts.sha256,
            "60703707bc05ccd48d60e1eb723f38b07d6e474795a0b6a588d7220400e0f7a4"
        );
    }

    #[test]
    fn selection_expansion() {
        let man = bundled_manifest();
        let ids = expand_selection(&man, Some("lite"), None).unwrap();
        assert_eq!(ids.len(), 4);
        let ids = expand_selection(&man, None, Some(&["vad-silero-v6.2.0".into()])).unwrap();
        assert_eq!(ids, vec!["vad-silero-v6.2.0".to_string()]);
        assert!(expand_selection(&man, Some("nope"), None).is_err());
        assert!(expand_selection(&man, None, Some(&["nope".into()])).is_err());
    }

    #[test]
    fn path_applies_rules() {
        let target = Path::new("/pack/ggml-base.en.bin");
        let defaults = vec!["/default/ggml-base.en.bin".to_string()];
        let exists = |_p: &Path| true;
        // empty → apply
        assert!(path_applies("", &defaults, target, &exists));
        // default value → apply
        assert!(path_applies(
            "/default/ggml-base.en.bin",
            &defaults,
            target,
            &exists
        ));
        // target already → apply (no-op)
        assert!(path_applies(
            "/pack/ggml-base.en.bin",
            &defaults,
            target,
            &exists
        ));
        // customised existing file → never
        assert!(!path_applies(
            "/custom/model.bin",
            &defaults,
            target,
            &exists
        ));
    }

    #[test]
    fn path_applies_missing_file() {
        let target = Path::new("/pack/ggml-base.en.bin");
        let defaults: Vec<String> = vec![];
        // customised path whose file is missing → apply
        assert!(path_applies(
            "/custom/missing.bin",
            &defaults,
            target,
            &|_| false
        ));
    }

    fn comp(id: &str, kind: Kind, file: &str) -> Component {
        Component {
            id: id.into(),
            kind,
            name: String::new(),
            file: file.into(),
            url: String::new(),
            sha256: "0".repeat(64),
            size: 0,
            files: Vec::new(),
            licence: String::new(),
            licence_url: String::new(),
            requires_accept: false,
            archive: None,
            dir: None,
            model_id: None,
            default: false,
        }
    }

    fn injected_device(arch: &str) -> DeviceInfo {
        DeviceInfo {
            arch: arch.into(),
            model: "Mac".into(),
            cpu_brand: String::new(),
            physical_cores: 12,
            logical_cores: 24,
            cpu_profile: if arch == "arm64" { "arm64" } else { "x86-avx" }.into(),
            ram_gb: 64.0,
            gpus: vec![],
            free_disk_gb: 100.0,
            macos: "15.0".into(),
        }
    }

    /// Gating: installing `amphion-rt` or any `amphion-*` component on
    /// non-arm64 is refused with "AmphionLive needs an Apple Silicon Mac"
    /// (injected DeviceInfo; no disk / network touched). Other components
    /// are unaffected. arm64 is accepted.
    #[test]
    fn amphion_components_refused_on_non_arm64() {
        let x86 = injected_device("x86_64");
        let arm = injected_device("arm64");
        let amphion_ids = [
            "amphion-rt",
            "amphion-1.7b",
            "amphion-4b",
            "amphion-9b",
            "amphion-talker-qwen3tts",
        ];
        for id in amphion_ids {
            let err = check_amphion_component_platform(id, &x86).unwrap_err();
            assert_eq!(err.to_string(), AMPHION_APPLE_SILICON_ERROR, "id={id}");
            check_amphion_component_platform(id, &arm).unwrap();
        }
        // non-amphion components are unaffected on either arch
        for id in ["vad-silero-v6.2.0", "stt-whisper-base-en", "engine", "tts-kokoro-multi-v1_0", "reflex-qwen3-0.6b"] {
            check_amphion_component_platform(id, &x86).unwrap();
        }
    }

    #[test]
    fn apply_config_paths_only_when_default() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = PackRoots::temp(&dir);
        std::fs::create_dir_all(&roots.models).unwrap();

        let stt = comp("stt-whisper-base-en", Kind::Stt, "ggml-base.en.bin");
        let vad = comp("vad-silero-v6.2.0", Kind::Vad, "ggml-silero-v6.2.0.bin");
        std::fs::write(roots.models.join(&stt.file), b"x").unwrap();
        std::fs::write(roots.models.join(&vad.file), b"x").unwrap();

        let exists = |p: &Path| p.exists();

        // default paths → rewritten to pack
        let custom = dir.join("custom-keep.bin");
        std::fs::write(&custom, b"keep").unwrap();
        let mut cfg = XenonConfig {
            whisper_model_path: "/default/ggml-base.en.bin".into(),
            vad_model_path: custom.to_string_lossy().to_string(), // customised existing
            ..Default::default()
        };
        apply_config_paths(&mut cfg, &[&stt, &vad], &roots.models, &exists);
        assert_eq!(
            cfg.whisper_model_path,
            roots.models.join(&stt.file).to_string_lossy()
        );
        assert_eq!(
            cfg.vad_model_path,
            custom.to_string_lossy(),
            "customised path kept"
        );

        // missing current file → rewritten
        let mut cfg2 = XenonConfig {
            whisper_model_path: "/does/not/exist.bin".into(),
            ..Default::default()
        };
        apply_config_paths(&mut cfg2, &[&stt], &roots.models, &exists);
        assert_eq!(
            cfg2.whisper_model_path,
            roots.models.join(&stt.file).to_string_lossy()
        );

        // reflex id
        let mut lfm = comp("reflex-lfm3-1.7b", Kind::Reflex, "LFM3-1.7B-Q4_K_M.gguf");
        lfm.model_id = Some("lfm3-1.7b".into());
        let mut cfg3 = XenonConfig::default();
        apply_config_paths(&mut cfg3, &[&lfm], &roots.models, &exists);
        assert_eq!(cfg3.reflex_model, "lfm3-1.7b");

        // customised reflex id kept
        let mut cfg4 = XenonConfig {
            reflex_model: "qwen3-1.7b".into(),
            ..Default::default()
        };
        apply_config_paths(&mut cfg4, &[&lfm], &roots.models, &exists);
        assert_eq!(cfg4.reflex_model, "qwen3-1.7b");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extraction_rejects_traversal() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-x-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // tar.bz2 with ../escape
        let evil = dir.join("evil.tar.bz2");
        {
            let f = std::fs::File::create(&evil).unwrap();
            let mut bz = bzip2::write::BzEncoder::new(f, bzip2::Compression::default());
            write_tar(&mut bz, &[("../escape.txt", b"pwned")]);
            bz.finish().unwrap();
        }
        let out = dir.join("out");
        assert!(engine::extract_tar_bz2(&evil, &out).is_err());
        assert!(!dir.join("escape.txt").exists());

        // absolute path rejected
        let abs = dir.join("abs.tar.bz2");
        {
            let f = std::fs::File::create(&abs).unwrap();
            let mut bz = bzip2::write::BzEncoder::new(f, bzip2::Compression::default());
            write_tar(&mut bz, &[("/etc/passwd", b"root")]);
            bz.finish().unwrap();
        }
        assert!(engine::extract_tar_bz2(&abs, &dir.join("out2")).is_err());

        // benign extracts
        let good = dir.join("good.tar.bz2");
        {
            let f = std::fs::File::create(&good).unwrap();
            let mut bz = bzip2::write::BzEncoder::new(f, bzip2::Compression::default());
            write_tar(&mut bz, &[("kokoro/model.onnx", b"data")]);
            bz.finish().unwrap();
        }
        let out3 = dir.join("out3");
        engine::extract_tar_bz2(&good, &out3).unwrap();
        assert!(out3.join("kokoro/model.onnx").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- tar fixture helpers ---

    fn octal(field: &mut [u8], v: u64) {
        field.copy_from_slice(format!("{:011o}\0", v).as_bytes());
    }

    fn tar_header(name: &str, size: u64) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000644");
        octal(&mut h[124..136], size);
        h[156] = b'0';
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        h[148..156].copy_from_slice(format!("{:06o}\0 ", sum).as_bytes());
        h
    }

    fn write_tar<W: std::io::Write>(w: &mut W, entries: &[(&str, &[u8])]) {
        for (name, body) in entries {
            w.write_all(&tar_header(name, body.len() as u64)).unwrap();
            w.write_all(body).unwrap();
            let pad = (512 - body.len() % 512) % 512;
            w.write_all(&vec![0u8; pad]).unwrap();
        }
        w.write_all(&[0u8; 1024]).unwrap();
    }

    // --- install / adoption / remove (no network) ---

    fn sha_of(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(bytes))
    }

    #[tokio::test]
    async fn install_adopts_existing_matching_file() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = PackRoots::temp(&dir);
        std::fs::create_dir_all(&roots.models).unwrap();
        let body = b"pre-existing whisper model bytes";
        let mut c = comp("stt-whisper-base-en", Kind::Stt, "ggml-base.en.bin");
        c.sha256 = sha_of(body);
        c.size = body.len() as u64;
        c.url = "http://127.0.0.1:1/never".into(); // must not be hit
        std::fs::write(target_path(&c, &roots), body).unwrap();

        let phases = std::sync::Mutex::new(Vec::new());
        let cancel = || false;
        let emit = |p: Progress| phases.lock().unwrap().push(p.phase.clone());
        install_component(&c, &roots, &cancel, &emit)
            .await
            .expect("adopt");
        assert_eq!(
            *phases.lock().unwrap(),
            vec!["verifying".to_string(), "done".to_string()]
        );
        assert_eq!(std::fs::read(target_path(&c, &roots)).unwrap(), body);

        // remove deletes only this component
        let other = comp("vad-silero-v6.2.0", Kind::Vad, "ggml-silero-v6.2.0.bin");
        std::fs::write(target_path(&other, &roots), b"vad").unwrap();
        remove_component(&c, &roots).unwrap();
        assert!(!target_path(&c, &roots).exists());
        assert!(target_path(&other, &roots).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn install_refuses_placeholder_sha() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-ph-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = PackRoots::temp(&dir);
        let mut c = comp("stt-whisper-base-en", Kind::Stt, "ggml-base.en.bin");
        c.sha256 = "TODO".into();
        let cancel = || false;
        let emit = |_p: Progress| {};
        let err = install_component(&c, &roots, &cancel, &emit)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("checksum missing"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_installed_cached_rejects_placeholder_sha_even_with_marker() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-installed-ph-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = PackRoots::temp(&dir);
        let mut c = comp("amphion-rt", Kind::Duplex, "x.tar.gz");
        c.sha256 = "0".repeat(64);
        c.size = 1;
        let base = target_path(&c, &roots);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join(".xenon-duplex-installed"), b"ok").unwrap();
        assert!(!is_installed_cached(&c, &roots, &dir.join("cache.json")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn component_validate_rejects_placeholder_sha_for_non_duplex() {
        for sha in [
            "0".repeat(64),
            "f".repeat(64),
            "a".repeat(64),
            "0123456789abcdef".repeat(4),
            "TODO".into(),
            String::new(),
            "0".repeat(63),
        ] {
            let mut c = comp("stt-whisper-base-en", Kind::Stt, "ggml-base.en.bin");
            c.sha256 = sha.clone();
            let err = c.validate().unwrap_err();
            assert!(
                err.to_string().contains("checksum"),
                "sha={sha:?}: {err}"
            );
        }
    }

    /// Placeholder checksums (64 zeros, all-same-char, classic counting,
    /// invalid hex, empty) are rejected for kind=duplex too — no special
    /// case for any component id. Nothing touches disk or network.
    #[tokio::test]
    async fn duplex_install_refuses_placeholder_sha() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-duplex-ph-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = PackRoots::temp(&dir);
        let cancel = || false;
        let emit = |_p: Progress| {};
        for id in ["amphion-rt", "amphion-1.7b", "amphion-4b", "amphion-9b", "amphion-talker-qwen3tts"] {
            for sha in [
                "0".repeat(64),
                "f".repeat(64),
                "a".repeat(64),
                "0123456789abcdef".repeat(4),
                "TODO".into(),
                String::new(),
                "0".repeat(63),
            ] {
                let mut c = comp(id, Kind::Duplex, "x.tar.gz");
                c.sha256 = sha.clone();
                c.url = "http://127.0.0.1:1/never".into();
                c.size = 1;
                c.archive = Some("tar.gz".into());
                let err = install_component(&c, &roots, &cancel, &emit)
                    .await
                    .unwrap_err();
                let msg = err.to_string();
                assert!(
                    msg.contains("checksum") || msg.contains("placeholder"),
                    "id={id} sha={sha:?}: {msg}"
                );
                assert!(!msg.contains("HTTP"), "must refuse before network: {msg}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Local file server for install rows: one path per fault, served over a
    // random 127.0.0.1 port; never listens on 0.0.0.0.
    #[derive(Clone)]
    enum Fault {
        None,
        DropMidFile,
        WrongSha,
        NotFound,
        Stall,
    }

    async fn serve_one(
        listener: tokio::net::TcpListener,
        body: Vec<u8>,
        fault: Fault,
    ) -> std::net::SocketAddr {
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            // Serve as many connections as the client makes (install + resume).
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut hdr = [0u8; 2048];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut hdr).await;
                let head = String::from_utf8_lossy(&hdr);
                let range_start: usize = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("range: bytes=")
                            .and_then(|v| v.split('-').next()?.parse().ok())
                    })
                    .unwrap_or(0);
                match fault {
                    Fault::NotFound => {
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        continue;
                    }
                    Fault::WrongSha => {
                        let bad = vec![b'z'; body.len()];
                        let _ = sock
                            .write_all(
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                                    bad.len()
                                )
                                .as_bytes(),
                            )
                            .await;
                        let _ = sock.write_all(&bad).await;
                        continue;
                    }
                    Fault::DropMidFile => {
                        if range_start > 0 {
                            // Resume request: serve the remainder properly.
                            let resp = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\n\
                                 Content-Length: {}\r\n\r\n",
                                range_start,
                                body.len() - 1,
                                body.len(),
                                body.len() - range_start
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(&body[range_start.min(body.len())..]).await;
                            continue;
                        }
                        let mid = body.len() / 2;
                        let _ = sock
                            .write_all(
                                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                                    .as_bytes(),
                            )
                            .await;
                        let _ = sock.write_all(&body[..mid]).await;
                        drop(sock); // clean EOF: client must retry with Range
                        continue;
                    }
                    Fault::Stall => {
                        let _ = sock
                            .write_all(
                                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                                    .as_bytes(),
                            )
                            .await;
                        let _ = sock.write_all(&body[..1.min(body.len())]).await;
                        // Keep the socket open but silent; the client stall
                        // detector is 60 s, so cancel/drop from client side.
                        tokio::time::sleep(std::time::Duration::from_secs(65)).await;
                        continue;
                    }
                    Fault::None => {
                        let from = range_start.min(body.len());
                        let resp = if range_start > 0 {
                            format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\n\
                                 Content-Length: {}\r\n\r\n",
                                from,
                                body.len() - 1,
                                body.len(),
                                body.len() - from
                            )
                        } else {
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&body[from..]).await;
                    }
                }
            }
        });
        addr
    }

    /// Row 1 regression (stress harness, local server + injected faults):
    /// cancel mid-download keeps `<file>.part` and installs nothing, a resume
    /// completes atomically, wrong sha/404 fail closed with no half-installed
    /// target, progress is monotonic 0 → 100 %, and no `.tmp*` leftovers
    /// survive in the verify-cache directory.
    #[tokio::test]
    async fn install_local_server_faults_and_recovery() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-fault-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let body: Vec<u8> = (0..4096u32).map(|i| (i % 253) as u8).collect();
        let sha = sha_of(&body);

        let case = |id: &str, fault: Fault| {
            let id = id.to_string();
            let body = body.clone();
            let sha = sha.clone();
            let roots = PackRoots::temp(&dir);
            async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = serve_one(listener, body, fault).await;
                let mut c = comp(&id, Kind::Stt, "ggml-base.en.bin");
                c.url = format!("http://{addr}/f");
                c.sha256 = sha;
                c.size = 4096;
                (c, roots)
            }
        };

        // 1) cancel mid-download: `.part` kept, no target installed.
        {
            let (c, roots) = case("c1", Fault::DropMidFile).await;
            let polls = std::sync::atomic::AtomicUsize::new(0);
            let cancel = || {
                // Fire mid-download: entry checks + first chunks pass,
                // cancellation lands after a few polls.
                polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 4
            };
            let phases = std::sync::Mutex::new(Vec::new());
            let emit = |p: Progress| phases.lock().unwrap().push(p.phase.clone());
            let res = install_component(&c, &roots, &cancel, &emit).await;
            assert!(res.is_err(), "cancelled install must error: {res:?}");
            let target = target_path(&c, &roots);
            let mut part = target.clone().into_os_string();
            part.push(".part");
            assert!(Path::new(&part).exists(), "partial kept for resume");
            assert!(!target.exists(), "no half-installed target on cancel");
            let _ = std::fs::remove_dir_all(&dir);
        }

        // 1b) stall: server holds the body open; client cancel wins, nothing installed.
        {
            let (c, roots) = case("c1s", Fault::Stall).await;
            let polls = std::sync::atomic::AtomicUsize::new(0);
            let cancel = || polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 4;
            let res = install_component(&c, &roots, &cancel, &|_p: Progress| {}).await;
            assert!(res.is_err(), "stalled download must be cancellable: {res:?}");
            assert!(!target_path(&c, &roots).exists());
        }

        // 2) resume: keep going with cancel=false, file lands and verifies.
        {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let (c, roots) = case("c2", Fault::DropMidFile).await;
            let last = std::sync::Mutex::new(0u64);
            let pcts = std::sync::Mutex::new(Vec::new());
            let emit = |p: Progress| {
                let mut l = last.lock().unwrap();
                let mut g = pcts.lock().unwrap();
                #[allow(clippy::manual_checked_ops)]
                if p.total > 0 {
                    let pct = p.done * 100 / p.total;
                    assert!(pct >= *l || pct == 100, "progress must be monotonic: {pct} < {prev}", prev = *l);
                    *l = pct;
                    g.push(pct);
                }
            };
            install_component(&c, &roots, &|| false, &emit).await.expect("resume+verify");
            let target = target_path(&c, &roots);
            assert_eq!(std::fs::read(&target).unwrap(), body);
            assert_eq!(*pcts.lock().unwrap().last().unwrap(), 100u64);
            assert!(!target.with_extension("en.bin.part").exists(), "part renamed away");
            // cached second call: adopted with no server traffic at all
            install_component(&c, &roots, &|| false, &|_p: Progress| {}).await.expect("cache hit adopt");
            // 3) wrong sha: error, no target left behind
            let (mut badc, badr) = case("bad-sha", Fault::WrongSha).await;
            badc.file = "bad.bin".into();
            let res = install_component(&badc, &badr, &|| false, &|_p: Progress| {}).await;
            let e = res.unwrap_err().to_string();
            assert!(e.to_lowercase().contains("sha"), "wrong sha rejected, got: {e}");
            assert!(!target_path(&badc, &badr).exists(), "no target after sha mismatch");
            // 4) 404: error, no target
            let (mut nfc, nfr) = case("notfound", Fault::NotFound).await;
            nfc.file = "nf.bin".into();
            assert!(install_component(&nfc, &nfr, &|| false, &|_p: Progress| {}).await.is_err());
            assert!(!target_path(&nfc, &nfr).exists());
        }

        // 5) 3 concurrent installs into a shared verify cache: all succeed,
        // no tmp collides, nothing half-installed.
        {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let (a, ra) = case("p1", Fault::None).await;
            let (b, rb) = case("p2", Fault::None).await;
            let mut a = a; a.file = "a.bin".into();
            let mut b = b; b.file = "b.bin".into();
            let out = tokio::join!(
                install_component(&a, &ra, &|| false, &|_p: Progress| {}),
                install_component(&b, &rb, &|| false, &|_p: Progress| {})
            );
            out.0.expect("concurrent install a");
            out.1.expect("concurrent install b");
            assert!(target_path(&a, &ra).exists());
            assert!(target_path(&b, &rb).exists());
            assert_eq!(std::fs::read(target_path(&a, &ra)).unwrap(), body);
            assert_eq!(std::fs::read(target_path(&b, &rb)).unwrap(), body);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn set_mtime(p: &Path, secs: u64) {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
        f.set_modified(t).unwrap();
    }

    #[test]
    fn verify_cache_hit_and_invalidation() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("model.bin");
        let cache = dir.join("cache.json");
        let body = b"0123456789";
        std::fs::write(&p, body).unwrap();
        set_mtime(&p, 1_000_000);
        let sha = sha_of(body);

        // miss → hash + cache
        assert!(verify_sha_cached(&p, &sha, &cache));
        let m1: std::collections::BTreeMap<String, VerifyCacheEntry> =
            serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
        assert_eq!(m1.len(), 1);

        // same size+mtime, different bytes → cache HIT (stale true), no rehash
        std::fs::write(&p, b"ABCDEFGHIJ").unwrap();
        set_mtime(&p, 1_000_000);
        assert!(verify_sha_cached(&p, &sha, &cache));

        // mtime change → miss → hash mismatch → false, nothing cached
        set_mtime(&p, 1_000_001);
        assert!(!verify_sha_cached(&p, &sha, &cache));
        let m2: std::collections::BTreeMap<String, VerifyCacheEntry> =
            serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
        assert_eq!(m2.len(), 1);
        assert_eq!(m2.values().next().unwrap().sha256, sha);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_installed_size_mismatch_is_cheap_false() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-size-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = PackRoots::temp(&dir);
        std::fs::create_dir_all(&roots.models).unwrap();
        let cache = dir.join("cache.json");
        let mut c = comp("stt-whisper-base-en", Kind::Stt, "ggml-base.en.bin");
        c.sha256 = sha_of(b"hello");
        c.size = 5;
        std::fs::write(target_path(&c, &roots), b"hello").unwrap();

        // wrong expected size → false WITHOUT hashing/caching
        c.size = 999;
        assert!(!is_installed_cached(&c, &roots, &cache));
        assert!(!cache.exists(), "size mismatch must not touch the cache");

        // correct size → hashed + cached
        c.size = 5;
        assert!(is_installed_cached(&c, &roots, &cache));
        assert!(cache.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tts_partial_dir_not_installed() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-tts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = PackRoots::temp(&dir);
        std::fs::create_dir_all(&roots.models).unwrap();
        let mut c = comp(
            "tts-kokoro-multi-v1_0",
            Kind::Tts,
            "kokoro-multi-lang-v1_0.tar.bz2",
        );
        c.dir = Some("kokoro-multi-lang-v1_0".into());
        c.archive = Some("tar.bz2".into());
        let final_dir = target_path(&c, &roots);

        // partial final dir (only one required file) → not installed
        std::fs::create_dir_all(&final_dir).unwrap();
        std::fs::write(final_dir.join("model.onnx"), b"x").unwrap();
        assert!(
            !is_installed(&c, &roots),
            "partial dir must not count as installed"
        );

        // leftover hidden temp dir from a crashed extraction → not installed
        let _ = std::fs::remove_dir_all(&final_dir);
        let part = roots.models.join(".tts-kokoro-multi-v1_0.part");
        std::fs::create_dir_all(&part).unwrap();
        std::fs::write(part.join("model.onnx"), b"x").unwrap();
        assert!(!is_installed(&c, &roots));

        // complete dir with all required files → installed
        std::fs::create_dir_all(&final_dir).unwrap();
        for f in TTS_REQUIRED_FILES {
            std::fs::write(final_dir.join(f), b"x").unwrap();
        }
        assert!(is_installed(&c, &roots));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live test (network): install the VAD component into a temp dir.
    /// `cargo test -- --ignored live_install_vad --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_install_vad() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = PackRoots::temp(&dir);
        let man = bundled_manifest();
        let vad = find_component(&man, "vad-silero-v6.2.0").unwrap();
        let cancel = || false;
        let emit = |p: Progress| eprintln!("progress: {p:?}");
        install_component(vad, &roots, &cancel, &emit)
            .await
            .expect("live VAD install");
        assert!(is_installed(vad, &roots));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Local HTTP test server serving a small tar.gz with the amphion-rt
    /// top-level layout through the real install code for kind=duplex archive.
    /// Asserts the runtime root amphion.rs resolves contains those paths,
    /// and remove() cleans it. Atomic: no half-installed dir on sha mismatch.
    #[tokio::test]
    async fn amphion_rt_install_path_local_server() {
        use tokio::io::AsyncWriteExt;

        let dir = std::env::temp_dir().join(format!("xenon-pack-amphion-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Build a small tar.gz with the amphion-rt layout
        let payload_dir = dir.join("payload");
        std::fs::create_dir_all(payload_dir.join("amphion-rt/python/bin")).unwrap();
        std::fs::create_dir_all(payload_dir.join("amphion-rt/site-packages/amphionlive_mlx")).unwrap();
        std::fs::create_dir_all(payload_dir.join("amphion-rt/mac")).unwrap();
        std::fs::write(payload_dir.join("amphion-rt/python/bin/python3"), b"#!/bin/sh\necho python3 stub\n").unwrap();
        std::fs::write(payload_dir.join("amphion-rt/site-packages/amphionlive_mlx/__init__.py"), b"# amphionlive_mlx stub\n").unwrap();
        std::fs::write(payload_dir.join("amphion-rt/UPSTREAM_REV"), b"7899b258321d95526f1df1a522b6e7b46c6a081d\n").unwrap();

        // Create tar.gz
        let archive_path = dir.join("amphion-rt.tar.gz");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut encoder = GzEncoder::new(file, Compression::default());
            {
                let mut tar = TarBuilder::new(&mut encoder);
                tar.append_dir_all("amphion-rt", payload_dir.join("amphion-rt")).unwrap();
                tar.finish().unwrap();
            }
            encoder.finish().unwrap();
        }

        let archive_bytes = std::fs::read(&archive_path).unwrap();
        let sha256 = {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(&archive_bytes))
        };
        let size = archive_bytes.len() as u64;

        // Start a local HTTP server
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let archive_bytes_clone = archive_bytes.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return; };
                let mut hdr = [0u8; 2048];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut hdr).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    archive_bytes_clone.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&archive_bytes_clone).await;
            }
        });

        let roots = PackRoots::temp(&dir);
        let c = Component {
            id: "amphion-rt".into(),
            kind: Kind::Duplex,
            name: "AmphionLive runtime (Apple Silicon)".into(),
            file: "xenon-amphion-rt-r3-arm64.tar.gz".into(),
            url: format!("http://{addr}/amphion-rt.tar.gz"),
            sha256: sha256.clone(),
            size,
            files: Vec::new(),
            licence: "Apache-2.0".into(),
            licence_url: String::new(),
            requires_accept: false,
            archive: Some("tar.gz".into()),
            dir: Some("amphion-rt".into()),
            model_id: None,
            default: false,
        };

        // Install it
        let phases = std::sync::Mutex::new(Vec::new());
        let cancel = || false;
        let emit = |p: Progress| phases.lock().unwrap().push(p.phase.clone());
        install_component(&c, &roots, &cancel, &emit)
            .await
            .expect("amphion-rt install");

        // Verify the runtime root contains the expected paths
        let runtime_root = roots.models.join("amphion").join("amphion-rt");
        assert!(runtime_root.join("python/bin/python3").is_file(), "python/bin/python3 missing");
        assert!(runtime_root.join("site-packages/amphionlive_mlx/__init__.py").is_file(), "site-packages missing");
        assert!(runtime_root.join("mac").is_dir(), "mac dir missing");
        assert!(runtime_root.join("UPSTREAM_REV").is_file(), "UPSTREAM_REV missing");
        assert_eq!(
            std::fs::read_to_string(runtime_root.join("UPSTREAM_REV")).unwrap().trim(),
            "7899b258321d95526f1df1a522b6e7b46c6a081d"
        );

        // Verify remove() cleans it
        remove_component(&c, &roots).unwrap();
        assert!(!runtime_root.exists(), "runtime root not cleaned on remove");

        // Test atomic: no half-installed dir on sha mismatch
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let bad_archive = vec![b'z'; archive_bytes.len()];
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener2.accept().await else { return; };
                let mut hdr = [0u8; 2048];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut hdr).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    bad_archive.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&bad_archive).await;
            }
        });

        let mut bad_c = c.clone();
        bad_c.url = format!("http://{addr2}/amphion-rt.tar.gz");
        // Keep the same sha256 but serve wrong content -> sha mismatch
        let res = install_component(&bad_c, &roots, &|| false, &|_p: Progress| {}).await;
        assert!(res.is_err(), "wrong sha must fail");
        assert!(!runtime_root.exists(), "no half-installed dir on sha mismatch");

        let _ = std::fs::remove_dir_all(&dir);
    }

}
#[cfg(test)]
mod tray_tests {
    use super::*;

    fn p(component: &str, done: u64, total: u64, phase: &str) -> Progress {
        Progress {
            component: component.into(),
            done,
            total,
            phase: phase.into(),
        }
    }

    #[test]
    fn fmt_bytes_units() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1024), "1.0 KB");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(120 * 1024 * 1024), "120 MB");
        assert_eq!(fmt_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn fmt_eta_units() {
        assert_eq!(fmt_eta(0), "0 s");
        assert_eq!(fmt_eta(45), "45 s");
        assert_eq!(fmt_eta(240), "4 min");
        assert_eq!(fmt_eta(3600), "1 h");
        assert_eq!(fmt_eta(3900), "1 h 5 min");
    }

    #[test]
    fn overall_percent_across_components() {
        // 120/1100 MB + 2/2 MB done → ~11%
        let v = vec![p("reflex", 120, 1100, "download"), p("vad", 2, 2, "done")];
        assert_eq!(overall_percent(&v), 11);
        // total==0 (engine, unknown size) skipped, not counted as done
        let v = vec![p("engine", 0, 0, "download"), p("vad", 1, 4, "download")];
        assert_eq!(overall_percent(&v), 25);
        // "pack" sentinel ignored
        let v = vec![p("pack", 1, 1, "done"), p("vad", 0, 4, "download")];
        assert_eq!(overall_percent(&v), 0);
        assert_eq!(overall_percent(&[]), 0);
        // done clamped to total
        let v = vec![p("vad", 99, 4, "download")];
        assert_eq!(overall_percent(&v), 100);
    }

    #[test]
    fn overall_eta_math() {
        // 100 of 400 done in 10s → 300 remaining at 10/s → 30s
        let v = vec![p("reflex", 100, 400, "download")];
        assert_eq!(overall_eta(&v, 10), Some(30));
        // nothing done yet → None
        assert_eq!(overall_eta(&v, 0), None);
        let v0 = vec![p("reflex", 0, 400, "download")];
        assert_eq!(overall_eta(&v0, 10), None);
        // complete → None
        let vd = vec![p("reflex", 400, 400, "done")];
        assert_eq!(overall_eta(&vd, 10), None);
        // unknown total → None
        let vu = vec![p("engine", 5, 0, "download")];
        assert_eq!(overall_eta(&vu, 10), None);
    }

    #[test]
    fn tray_text_formatting() {
        assert_eq!(tray_title(42), "↓ 42%");
        assert_eq!(
            tray_tooltip(
                "Fast brain",
                120 * 1024 * 1024,
                1100 * 1024 * 1024,
                Some(240)
            ),
            "Downloading local pack — Fast brain 120 MB / 1.1 GB · ETA 4 min"
        );
        assert_eq!(
            tray_tooltip("VAD", 0, 2 * 1024 * 1024, None),
            "Downloading local pack — VAD 0 B / 2.0 MB"
        );
        assert_eq!(
            tray_status_line(42, Some(240)),
            "Local pack: downloading 42% — ETA 4 min"
        );
        assert_eq!(tray_status_line(7, None), "Local pack: downloading 7%");
    }
}
