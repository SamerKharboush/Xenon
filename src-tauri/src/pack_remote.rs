//! Signed remote pack manifest (ADR-0010, spec `local-pack.md` §4).
//!
//! Fetches `pack-manifest.json` + `.sig` from the `pack-manifest` GitHub
//! release (repo slug mirrors `updater::API_URL`) at most once per 24 h and
//! on demand. A remote manifest is accepted only when:
//!
//! - the detached Ed25519 signature verifies over the exact manifest bytes
//!   against the public key compiled in from `assets/manifest.pub`;
//! - `schema` is known (2);
//! - `serial` is greater than both the bundled serial and the highest
//!   previously accepted serial (persisted in a small state file under
//!   `config_base()`, never in `config.json`);
//! - every URL is https on the fixed host allow-list;
//! - every component (and engine asset) has a non-placeholder sha256.
//!
//! The accepted manifest + signature are cached on disk and re-verified on
//! load. Any failure keeps the bundled manifest and logs why. Nothing here
//! ever downloads a model — offers are surfaced through `pack_manifest` /
//! `pack_check_updates`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use base64::Engine;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::config::app_data_dir;
use crate::pack::{bundled_manifest, Kind, PackManifest};

/// Repo slug — the updater's constant (single release source).
pub const REPO_SLUG: &str = crate::updater::REPO_SLUG;
pub const MANIFEST_TAG: &str = "pack-manifest";
pub fn remote_manifest_url() -> String {
    format!("https://github.com/{REPO_SLUG}/releases/download/{MANIFEST_TAG}/pack-manifest.json")
}
pub fn remote_sig_url() -> String {
    format!(
        "https://github.com/{REPO_SLUG}/releases/download/{MANIFEST_TAG}/pack-manifest.json.sig"
    )
}

/// Schema this build understands.
pub const KNOWN_SCHEMA: u32 = 2;
/// Check interval: once per 24 h (plus on demand).
pub const CHECK_INTERVAL_SECS: i64 = 24 * 60 * 60;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const USER_AGENT: &str = "Xenon-Pack";
/// Ceiling on a fetched manifest/signature body (real ones are a few KB) —
/// a hostile or broken server must not make us buffer unbounded memory.
const MAX_BODY_BYTES: usize = 1 << 20;

/// Hosts a manifest URL may point at.
const URL_ALLOWLIST: &[&str] = &[
    "huggingface.co",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Placeholder shipped until the maintainer runs
/// `scripts/gen-manifest-key.sh --write-pub`. Not a valid key: verification
/// fails closed with "no manifest key configured".
const MANIFEST_PUB: &str = include_str!("../assets/manifest.pub");

// ------------------------------------------------------------------ state

/// Small persisted state (NOT config.json): rollback floor + 24 h throttle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManifestState {
    /// Highest serial ever accepted from the remote.
    #[serde(default)]
    pub highest_serial: u64,
    /// Unix seconds of the last remote check attempt (0 = never).
    #[serde(default)]
    pub last_check_unix: i64,
}

pub fn state_path() -> PathBuf {
    app_data_dir().join("pack-manifest-state.json")
}
pub fn cache_json_path() -> PathBuf {
    app_data_dir().join("pack-manifest.cache.json")
}
pub fn cache_sig_path() -> PathBuf {
    app_data_dir().join("pack-manifest.cache.sig")
}

pub fn load_state() -> ManifestState {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    crate::config::write_tmp_file(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    let _ = crate::config::sync_parent_dir(path);
    Ok(())
}

pub fn save_state(state: &ManifestState) -> Result<()> {
    let json = serde_json::to_vec(state)?;
    atomic_write(&state_path(), &json)
}

/// Pure throttle decision: never checked, or the last check is ≥ 24 h old.
pub fn should_check(now: i64, last: i64) -> bool {
    last <= 0 || now.saturating_sub(last) >= CHECK_INTERVAL_SECS
}

// ------------------------------------------------------------------ key

/// Decode base64 (preferred) or hex key material.
fn decode_material(s: &str) -> Option<Vec<u8>> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(v) = base64::engine::general_purpose::STANDARD.decode(t) {
        return Some(v);
    }
    if t.len() % 2 == 0 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        return (0..t.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&t[i..i + 2], 16).ok())
            .collect();
    }
    None
}

/// The compiled-in manifest public key, or `None` when the shipped
/// `assets/manifest.pub` is still the placeholder (fail closed).
pub fn manifest_pubkey() -> Option<VerifyingKey> {
    let token: String = MANIFEST_PUB
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let bytes = decode_material(&token)?;
    let arr: [u8; 32] = bytes.try_into().ok()?;
    VerifyingKey::from_bytes(&arr).ok()
}

// ------------------------------------------------------------- verification

/// A real sha256: 64 hex chars, not a placeholder (all-same-char or the
/// classic `0123456789abcdef` repetition).
pub fn is_real_sha256(sha: &str) -> bool {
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

/// True when *url* is https and its host is on the manifest allow-list.
pub fn url_allowed(url: &str) -> bool {
    reqwest::Url::parse(url)
        .map(|u| {
            u.scheme() == "https"
                && u.username().is_empty()
                && u.password().is_none()
                && URL_ALLOWLIST.contains(&u.host_str().unwrap_or_default())
        })
        .unwrap_or(false)
}

/// Verify a remote manifest. `min_accepted_serial` is the highest serial
/// previously accepted (0 when re-verifying the on-disk cache, whose serial
/// already equals that floor; the strict `> bundled` check still applies).
/// Returns the parsed manifest or a human-readable rejection reason.
pub fn verify_signed_manifest(
    manifest_bytes: &[u8],
    sig_b64: &str,
    pubkey: &VerifyingKey,
    bundled_serial: u64,
    min_accepted_serial: u64,
    known_schema: u32,
) -> std::result::Result<PackManifest, String> {
    let man: PackManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|e| format!("manifest parse failed: {e}"))?;
    if man.schema != known_schema {
        return Err(format!("unknown manifest schema {}", man.schema));
    }
    if man.serial <= bundled_serial || man.serial <= min_accepted_serial {
        return Err(format!(
            "manifest serial {} is not newer than bundled {bundled_serial} / accepted {min_accepted_serial}",
            man.serial
        ));
    }
    let sig_bytes = decode_material(sig_b64).ok_or("signature is not valid base64/hex")?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| "signature is not 64 bytes".to_string())?;
    let sig = Signature::from_bytes(&sig_arr);
    pubkey
        .verify(manifest_bytes, &sig)
        .map_err(|_| "signature verification failed".to_string())?;

    for asset in man.engine.assets.values() {
        if !url_allowed(&asset.url) {
            return Err(format!("engine URL not on allow-list: {}", asset.url));
        }
        if !is_real_sha256(&asset.sha256) {
            return Err("engine pack sha256 is missing or a placeholder".to_string());
        }
    }
    for c in &man.components {
        if !c.url.is_empty() && !url_allowed(&c.url) {
            return Err(format!("component URL not on allow-list: {}", c.url));
        }
        if !c.licence_url.is_empty() && !url_allowed(&c.licence_url) {
            return Err(format!("licence URL not on allow-list: {}", c.licence_url));
        }
        if c.kind == Kind::Duplex && !c.files.is_empty() {
            for f in &c.files {
                if !url_allowed(&f.url) {
                    return Err(format!(
                        "component {} file {} URL not on allow-list: {}",
                        c.id, f.file, f.url
                    ));
                }
                if !is_real_sha256(&f.sha256) {
                    return Err(format!(
                        "component {} file {} sha256 is missing or a placeholder",
                        c.id, f.file
                    ));
                }
                if f.size == 0 {
                    return Err(format!(
                        "component {} file {} size is missing",
                        c.id, f.file
                    ));
                }
            }
        } else if c.kind == Kind::Duplex {
            // Legacy single-archive runtime pack.
            if !is_real_sha256(&c.sha256) {
                return Err(format!(
                    "component {} sha256 is missing or a placeholder",
                    c.id
                ));
            }
            if c.size == 0 {
                return Err(format!("component {} size is missing", c.id));
            }
        } else if !is_real_sha256(&c.sha256) {
            return Err(format!(
                "component {} sha256 is missing or a placeholder",
                c.id
            ));
        }
        c.validate()
            .map_err(|e| format!("component {} invalid: {e}", c.id))?;
    }
    Ok(man)
}

// ------------------------------------------------------------------ cache

/// Re-verify the cached manifest + signature and return it, or `None`
/// (bundled manifest stays in use). Fails closed when no key is configured.
pub fn load_cached() -> Option<PackManifest> {
    let raw = std::fs::read(cache_json_path()).ok()?;
    let sig = std::fs::read_to_string(cache_sig_path()).ok()?;
    let key = manifest_pubkey()?;
    let man = verify_signed_manifest(&raw, &sig, &key, bundled_manifest().serial, 0, KNOWN_SCHEMA)
        .ok()?;
    Some(man)
}

/// The manifest installs/offers should use: verified cache, else bundled.
pub fn effective_manifest() -> PackManifest {
    load_cached().unwrap_or_else(bundled_manifest)
}

fn store_cache(raw: &[u8], sig: &str) -> Result<()> {
    atomic_write(&cache_json_path(), raw)?;
    atomic_write(&cache_sig_path(), sig.as_bytes())
}

// ------------------------------------------------------------------ fetch

async fn http_get(url: &str) -> std::result::Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    read_capped(resp, MAX_BODY_BYTES).await
}

/// Read the whole body, refusing as soon as it exceeds `cap` bytes (regression:
/// previously `resp.bytes()` buffered an unbounded body).
async fn read_capped(
    resp: reqwest::Response,
    cap: usize,
) -> std::result::Result<Vec<u8>, String> {
    use futures_util::StreamExt;
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("read failed: {e}"))?;
        if buf.len() + chunk.len() > cap {
            return Err(format!("response body exceeds {cap} bytes"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Outcome of one remote check (never auto-downloads anything).
#[derive(Debug, Clone, PartialEq)]
pub enum CheckOutcome {
    /// A newer manifest was accepted (serial).
    Accepted { serial: u64 },
    /// Fetch/parse failed; bundled manifest stays.
    FetchFailed(String),
    /// Manifest fetched but rejected; reason logged.
    Rejected(String),
    /// Throttled (< 24 h since last check).
    Throttled,
    /// Shipped `manifest.pub` is the placeholder.
    NoKey,
}

impl CheckOutcome {
    pub fn message(&self) -> String {
        match self {
            CheckOutcome::Accepted { serial } => format!("pack manifest serial {serial} accepted"),
            CheckOutcome::FetchFailed(e) => format!("pack manifest check failed: {e}"),
            CheckOutcome::Rejected(r) => format!("remote pack manifest rejected: {r}"),
            CheckOutcome::Throttled => "pack manifest checked less than 24 h ago".to_string(),
            CheckOutcome::NoKey => "no manifest key configured".to_string(),
        }
    }
    pub fn update_available(&self) -> bool {
        matches!(self, CheckOutcome::Accepted { .. })
    }
}

/// `pack_check_updates` args (Settings → Local pack → "Check for newer
/// models"; `force` skips the 24 h throttle).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct PackCheckUpdatesArgs {
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PackCheckUpdatesInfo {
    /// False when throttled or no key configured (no network attempt).
    pub checked: bool,
    /// A newer signed manifest was accepted (offer, never auto-download).
    pub update_available: bool,
    pub serial: u64,
    pub message: String,
}

#[tauri::command]
pub async fn pack_check_updates(args: PackCheckUpdatesArgs) -> PackCheckUpdatesInfo {
    let outcome = check_remote(args.force).await;
    PackCheckUpdatesInfo {
        checked: !matches!(outcome, CheckOutcome::Throttled | CheckOutcome::NoKey),
        update_available: outcome.update_available(),
        serial: effective_manifest().serial,
        message: outcome.message(),
    }
}

/// Check the remote manifest once (24 h throttle unless *force*). Never
/// downloads models. Safe to call at startup on a spawned task.
pub async fn check_remote(force: bool) -> CheckOutcome {
    let Some(key) = manifest_pubkey() else {
        log::warn!("no manifest key configured; remote pack manifest disabled");
        return CheckOutcome::NoKey;
    };
    let now = chrono::Utc::now().timestamp();
    let mut state = load_state();
    if !force && !should_check(now, state.last_check_unix) {
        return CheckOutcome::Throttled;
    }
    // Record the attempt first: a failing endpoint must not be hammered.
    state.last_check_unix = now;
    let _ = save_state(&state);

    let raw = match http_get(&remote_manifest_url()).await {
        Ok(b) => b,
        Err(e) => return CheckOutcome::FetchFailed(e),
    };
    let sig = match http_get(&remote_sig_url()).await {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => return CheckOutcome::FetchFailed(e),
    };
    let bundled_serial = bundled_manifest().serial;
    match verify_signed_manifest(
        &raw,
        &sig,
        &key,
        bundled_serial,
        state.highest_serial,
        KNOWN_SCHEMA,
    ) {
        Ok(man) => {
            if let Err(e) = store_cache(&raw, &sig) {
                return CheckOutcome::FetchFailed(format!("cache write failed: {e}"));
            }
            state.highest_serial = man.serial;
            let _ = save_state(&state);
            log::info!("remote pack manifest accepted (serial {})", man.serial);
            CheckOutcome::Accepted { serial: man.serial }
        }
        Err(reason) => {
            log::warn!("remote pack manifest rejected: {reason}");
            CheckOutcome::Rejected(reason)
        }
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigDirGuard;
    use ed25519_dalek::{Signer, SigningKey};

    /// Deterministic TEST keypair (seed 0..32). Never shipped.
    fn test_keypair() -> (SigningKey, VerifyingKey) {
        let seed = [7u8; 32];
        let sk = SigningKey::from_bytes(&seed);
        let vk = sk.verifying_key();
        (sk, vk)
    }

    fn manifest_json(serial: u64) -> Vec<u8> {
        let mut man = bundled_manifest();
        man.serial = serial;
        serde_json::to_vec(&man).unwrap()
    }

    fn sign(sk: &SigningKey, bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(sk.sign(bytes).to_bytes())
    }

    #[test]
    fn throttle_24h() {
        assert!(should_check(1_000_000, 0));
        assert!(should_check(1_000_000, -5));
        assert!(!should_check(
            1_000_000,
            1_000_000 - CHECK_INTERVAL_SECS + 1
        ));
        assert!(should_check(1_000_000, 1_000_000 - CHECK_INTERVAL_SECS));
        assert!(should_check(1_000_000, 1_000_000 - 2 * CHECK_INTERVAL_SECS));
    }

    #[test]
    fn valid_signature_accepted() {
        let (sk, vk) = test_keypair();
        let raw = manifest_json(2);
        let sig = sign(&sk, &raw);
        let man = verify_signed_manifest(&raw, &sig, &vk, 1, 0, KNOWN_SCHEMA).unwrap();
        assert_eq!(man.serial, 2);
        // accepted above the highest-previously-accepted floor
        assert!(verify_signed_manifest(&raw, &sig, &vk, 1, 1, KNOWN_SCHEMA).is_ok());
        // rollback to an already-accepted serial is refused
        let err = verify_signed_manifest(&raw, &sig, &vk, 1, 2, KNOWN_SCHEMA).unwrap_err();
        assert!(err.contains("serial"), "{err}");
        // not newer than bundled
        let err = verify_signed_manifest(&raw, &sig, &vk, 2, 0, KNOWN_SCHEMA).unwrap_err();
        assert!(err.contains("serial"), "{err}");
    }

    #[test]
    fn rollback_serial_rejected() {
        let (sk, vk) = test_keypair();
        let raw = manifest_json(2);
        let sig = sign(&sk, &raw);
        // serial == bundled
        assert!(verify_signed_manifest(&raw, &sig, &vk, 2, 0, KNOWN_SCHEMA).is_err());
        // serial below bundled
        assert!(verify_signed_manifest(&raw, &sig, &vk, 3, 0, KNOWN_SCHEMA).is_err());
        // serial == highest previously accepted
        assert!(verify_signed_manifest(&raw, &sig, &vk, 1, 2, KNOWN_SCHEMA).is_err());
        // serial below highest previously accepted
        assert!(verify_signed_manifest(&raw, &sig, &vk, 1, 3, KNOWN_SCHEMA).is_err());
    }

    #[test]
    fn tampered_byte_rejected() {
        let (sk, vk) = test_keypair();
        let raw = manifest_json(2);
        let sig = sign(&sk, &raw);
        // Flip one char inside the first sha256 value: JSON stays valid, the
        // signed bytes change.
        let mut bad = raw.clone();
        let needle = b"\"sha256\"";
        let at = bad
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("sha256 field")
            + needle.len()
            + 4; // skip `": "` up to the first hex char
        bad[at] = if bad[at] == b'a' { b'b' } else { b'a' };
        let err = verify_signed_manifest(&bad, &sig, &vk, 1, 0, KNOWN_SCHEMA).unwrap_err();
        assert!(err.contains("signature"), "{err}");
        // signature over different bytes
        let other = manifest_json(3);
        let err = verify_signed_manifest(&other, &sig, &vk, 1, 0, KNOWN_SCHEMA).unwrap_err();
        assert!(err.contains("signature"), "{err}");
    }

    #[test]
    fn unknown_schema_rejected() {
        let (sk, vk) = test_keypair();
        let raw = manifest_json(2);
        let sig = sign(&sk, &raw);
        let err = verify_signed_manifest(&raw, &sig, &vk, 1, 0, 99).unwrap_err();
        assert!(err.contains("schema"), "{err}");
    }

    #[test]
    fn non_allowlisted_host_rejected() {
        let (sk, vk) = test_keypair();
        let mut man = bundled_manifest();
        man.serial = 2;
        man.components[0].url = "http://evil.example.com/model.bin".into();
        let raw = serde_json::to_vec(&man).unwrap();
        let sig = sign(&sk, &raw);
        let err = verify_signed_manifest(&raw, &sig, &vk, 1, 0, KNOWN_SCHEMA).unwrap_err();
        assert!(err.contains("allow-list"), "{err}");
        // http on an allowed host is refused too
        let mut man = bundled_manifest();
        man.serial = 2;
        man.components[0].url = "https://huggingface.co.evil.com/x".into();
        let raw = serde_json::to_vec(&man).unwrap();
        let sig = sign(&sk, &raw);
        assert!(verify_signed_manifest(&raw, &sig, &vk, 1, 0, KNOWN_SCHEMA)
            .unwrap_err()
            .contains("allow-list"));
    }

    #[test]
    fn placeholder_hash_rejected() {
        assert!(!is_real_sha256(""));
        assert!(!is_real_sha256("TODO"));
        assert!(!is_real_sha256(&"0".repeat(64)));
        assert!(!is_real_sha256(&"f".repeat(64)));
        assert!(!is_real_sha256(&"0123456789abcdef".repeat(4)));
        assert!(is_real_sha256(&("a".repeat(63) + "b")));

        let (sk, vk) = test_keypair();
        let mut man = bundled_manifest();
        man.serial = 2;
        man.components[0].sha256 = "0".repeat(64);
        let raw = serde_json::to_vec(&man).unwrap();
        let sig = sign(&sk, &raw);
        let err = verify_signed_manifest(&raw, &sig, &vk, 1, 0, KNOWN_SCHEMA).unwrap_err();
        assert!(err.contains("placeholder"), "{err}");
    }

    /// The bundled (offline-fallback) manifest passes the same strict
    /// validation as a signed remote manifest: real sha256s, real URLs,
    /// allow-listed hosts, no placeholders. Sign it with a test key over the
    /// serialized bytes; only `serial` must move forward.
    #[test]
    fn bundled_manifest_passes_same_strict_validation_as_remote() {
        let (sk, vk) = test_keypair();
        let mut man = bundled_manifest();
        man.serial += 1;
        let raw = serde_json::to_vec(&man).unwrap();
        let sig = sign(&sk, &raw);
        verify_signed_manifest(&raw, &sig, &vk, 1, 0, KNOWN_SCHEMA).unwrap();
    }

    /// Task 8: the committed `assets/manifest.pub` must parse as a valid
    /// Ed25519 verifying key (not a placeholder).
    #[test]
    fn committed_manifest_pub_is_valid_ed25519_key() {
        let key = manifest_pubkey();
        assert!(
            key.is_some(),
            "committed manifest.pub must parse as a valid Ed25519 key"
        );
    }

    /// Task 8: bundled manifest serial has been bumped.
    #[test]
    fn bundled_manifest_serial_is_current() {
        assert_eq!(bundled_manifest().serial, 4);
    }

    #[test]
    fn test_signature_not_matching_committed_key_fails_closed() {
        // The committed key is real now, so a manifest signed by a throwaway
        // test key must NOT verify (fail closed) - and no cache is written.
        let (sk, _vk) = test_keypair();
        let raw = manifest_json(2);
        let sig = sign(&sk, &raw);
        let key = manifest_pubkey().expect("committed key parses");
        let err = verify_signed_manifest(&raw, &sig, &key, 1, 0, KNOWN_SCHEMA).unwrap_err();
        assert!(err.contains("signature"), "{err}");
        assert!(load_cached().is_none());
    }

    #[test]
    fn cache_roundtrip_and_reverify() {
        let dir = std::env::temp_dir().join(format!("xenon-pack-remote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = ConfigDirGuard::new(dir.clone());
        let (sk, _vk) = test_keypair();
        let raw = manifest_json(2);
        let sig = sign(&sk, &raw);
        // Cache written by hand (store_cache is private): simulate accepted.
        std::fs::create_dir_all(cache_json_path().parent().unwrap()).unwrap();
        std::fs::write(cache_json_path(), &raw).unwrap();
        std::fs::write(cache_sig_path(), &sig).unwrap();
        // Placeholder key → cache unreadable (fail closed).
        assert!(load_cached().is_none());
        // State file roundtrip.
        let st = ManifestState {
            highest_serial: 2,
            last_check_unix: 42,
        };
        save_state(&st).unwrap();
        assert_eq!(load_state().highest_serial, 2);
        assert_eq!(load_state().last_check_unix, 42);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (stress harness, row 2): an oversized body is refused, not
    /// buffered. `http_get` needs a network, so test the capped reader against
    /// a real one-shot local server.
    #[tokio::test]
    async fn oversized_body_rejected_by_cap() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            // Consume the request before responding (hyper pipelines bytes).
            let mut req = [0u8; 1024];
            let _ = sock.read(&mut req).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_BODY_BYTES + 1
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let chunk = [b'a'; 4096];
            for _ in 0..(MAX_BODY_BYTES + 1) / 4096 + 1 {
                if sock.write_all(&chunk).await.is_err() {
                    return; // client bailed at cap; expected
                }
            }
            let _ = sock.flush().await;
        });
        let client = reqwest::Client::new();
        // The capped read may surface as an in-flight stream error when the
        // server keeps pushing after the cap; both are a refusal.
        match client.get(format!("http://{addr}/")).send().await {
            Ok(resp) if resp.status().is_success() => {
                let e = read_capped(resp, MAX_BODY_BYTES)
                    .await
                    .expect_err("oversized body must be refused");
                assert!(e.contains("exceeds"), "got: {e}");
            }
            Ok(r) => assert!(r.status().is_success(), "{:?}", r.status()),
            Err(_) => panic!("request failed"),
        }
    }

    #[test]
    fn url_allowlist_edges() {
        assert!(url_allowed("https://huggingface.co/a/b"));
        assert!(url_allowed("https://github.com/a/b/releases/download/x/y"));
        assert!(url_allowed("https://objects.githubusercontent.com/x"));
        assert!(url_allowed(
            "https://release-assets.githubusercontent.com/x"
        ));
        assert!(!url_allowed("http://huggingface.co/a"));
        assert!(!url_allowed("https://evil.com/a"));
        assert!(!url_allowed("https://user:huggingface.co@evil.com/a"));
        assert!(!url_allowed("not a url"));
    }
}
