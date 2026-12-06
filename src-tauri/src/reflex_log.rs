//! Opt-in local routing log for the reflex cascade (spec §4.6).
//!
//! One JSON line per turn is appended to `<config_base>/logs/reflex.jsonl`.
//! The file never leaves this Mac and holds **no transcript text** unless
//! `reflex_log_text` is on. Writes go through a background thread (an unbounded
//! channel) so the hot path only does a non-blocking send — no added latency.
//! The log rotates at 10 MB, keeping one `.1` backup.
//!
//! `xenon --reflex-stats` reads the same file and prints tier hit rates,
//! escalation reasons, latency percentiles and the correction rate.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::XenonConfig;

/// Rotation ceiling: 10 MB, one `.1` backup.
const MAX_LOG: u64 = 10 * 1024 * 1024;
/// A correction only counts within this window of the previous turn.
const CORRECTION_WINDOW: Duration = Duration::from_secs(20);
/// Lexical cues that mark the next utterance as a correction.
const CORRECTION_CUES: &[&str] = &["no", "not that", "wrong", "i said"];

/// Which tier handled the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    T0,
    T1,
    T2,
}

impl Tier {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::T0 => "t0",
            Tier::T1 => "t1",
            Tier::T2 => "t2",
        }
    }
}

/// One serialized log line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    /// RFC3339 timestamp.
    pub ts: String,
    pub tier: Tier,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub p_min: Option<f32>,
    #[serde(default)]
    pub escalation_reason: Option<String>,
    pub latency_ms: u64,
    /// `null` on a normal line; `true` on a correction line.
    #[serde(default)]
    pub user_correction: Option<bool>,
    pub cpu_profile: String,
    pub model: String,
    /// Present only when `reflex_log_text` is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Set on a correction line: the `ts` of the turn being corrected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrects: Option<String>,
}

/// Path to the routing log.
pub fn log_path() -> PathBuf {
    crate::config::app_data_dir().join("logs").join("reflex.jsonl")
}

/// True when *text* starts with a correction cue (case-insensitive). The cue
/// must end at a word boundary so "nope" is not read as "no".
pub fn is_correction(text: &str) -> bool {
    let t = text.trim().to_ascii_lowercase();
    CORRECTION_CUES.iter().any(|c| {
        t == *c
            || (t.starts_with(c)
                && t.as_bytes().get(c.len()).is_some_and(|b| !b.is_ascii_alphanumeric()))
    })
}

/// Pure correction decision: given the previous turn's ts and the elapsed time
/// since it, return the ts to reference when *text* is a correction in window.
pub fn correction_ref(text: &str, prev_ts: Option<&str>, elapsed: Duration) -> Option<String> {
    if !is_correction(text) {
        return None;
    }
    let ts = prev_ts?;
    (elapsed <= CORRECTION_WINDOW).then(|| ts.to_string())
}

/// Rotate *path* to `path.1` when it exceeds *max*.
pub fn rotate(path: &Path, max: u64) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > max {
            let mut one = path.as_os_str().to_os_string();
            one.push(".1");
            let _ = std::fs::remove_file(&one);
            let _ = std::fs::rename(path, one);
        }
    }
}

/// Serialize *turn* to one JSON line (no trailing newline).
pub fn to_line(turn: &Turn) -> String {
    serde_json::to_string(turn).expect("Turn is serializable")
}

/// Append one line to *path*, rotating first. Blocking; used by the writer
/// thread and directly by tests.
pub fn append_line(path: &Path, turn: &Turn) -> std::io::Result<()> {
    rotate(path, MAX_LOG);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{}", to_line(turn))
}

/// Background writer: owns the file so the hot path never touches the disk.
struct Writer {
    tx: Sender<Turn>,
}

fn writer() -> &'static Writer {
    static W: OnceLock<Writer> = OnceLock::new();
    W.get_or_init(|| {
        let (tx, rx) = channel::<Turn>();
        std::thread::Builder::new()
            .name("reflex-log".into())
            .spawn(move || {
                let path = log_path();
                for turn in rx {
                    if let Err(e) = append_line(&path, &turn) {
                        log::warn!("reflex log append failed: {e}");
                    }
                }
            })
            .expect("spawn reflex-log thread");
        Writer { tx }
    })
}

/// Previous-turn state for correction detection (ts + monotonic instant).
static LAST: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();

fn last() -> &'static Mutex<Option<(String, Instant)>> {
    LAST.get_or_init(|| Mutex::new(None))
}

/// Build a turn and hand it to the writer. `text` is stored only when
/// *log_text* is set. Handles correction detection off the previous turn.
#[allow(clippy::too_many_arguments)]
pub fn record(
    tier: Tier,
    tool: Option<String>,
    p_min: Option<f32>,
    reason: Option<String>,
    latency_ms: u64,
    cpu_profile: String,
    model: String,
    text: &str,
    log_text: bool,
) {
    let now = Instant::now();
    let ts = chrono::Local::now().to_rfc3339();

    let prev = last().lock().unwrap().clone();
    let ref_ts = prev.as_ref().and_then(|(pts, pat)| {
        correction_ref(text, Some(pts), now.duration_since(*pat))
    });

    if let Some(corrects) = ref_ts {
        let corr = Turn {
            ts: ts.clone(),
            tier,
            tool: None,
            p_min: None,
            escalation_reason: None,
            latency_ms: 0,
            user_correction: Some(true),
            cpu_profile: cpu_profile.clone(),
            model: model.clone(),
            text: log_text.then(|| text.to_string()),
            corrects: Some(corrects),
        };
        let _ = writer().tx.send(corr);
    }

    let turn = Turn {
        ts: ts.clone(),
        tier,
        tool,
        p_min,
        escalation_reason: reason,
        latency_ms,
        user_correction: None,
        cpu_profile,
        model,
        text: log_text.then(|| text.to_string()),
        corrects: None,
    };
    *last().lock().unwrap() = Some((ts, now));
    let _ = writer().tx.send(turn);
}

/// Guard that records exactly one turn when it drops, so every exit path of
/// `run_turn_full` logs without threading a call through each return.
pub struct TurnGuard {
    start: Instant,
    enabled: bool,
    log_text: bool,
    cpu_profile: String,
    model: String,
    text: String,
    tier: Mutex<Option<Tier>>,
    tool: Mutex<Option<String>>,
    p_min: Mutex<Option<f32>>,
    reason: Mutex<Option<String>>,
}

impl TurnGuard {
    /// Start a guard. Reads only the two log flags + profile/model; the caller
    /// passes the utterance text (stored only when text logging is on).
    pub fn new(cfg: &XenonConfig, text: &str) -> Self {
        TurnGuard {
            start: Instant::now(),
            enabled: cfg.reflex_log_enabled,
            log_text: cfg.reflex_log_text,
            cpu_profile: crate::engine::detect().name().to_string(),
            model: crate::engine::selected_model(Some(cfg)).id,
            text: text.to_string(),
            tier: Mutex::new(None),
            tool: Mutex::new(None),
            p_min: Mutex::new(None),
            reason: Mutex::new(None),
        }
    }

    pub fn tier(&self, t: Tier) {
        *self.tier.lock().unwrap() = Some(t);
    }
    pub fn tool(&self, name: &str) {
        *self.tool.lock().unwrap() = Some(name.to_string());
    }
    pub fn p_min(&self, p: f32) {
        *self.p_min.lock().unwrap() = Some(p);
    }
    pub fn reason(&self, r: &str) {
        *self.reason.lock().unwrap() = Some(r.to_string());
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        if !self.enabled {
            return;
        }
        let tier = self.tier.lock().unwrap().unwrap_or(Tier::T2);
        let latency_ms = self.start.elapsed().as_millis() as u64;
        record(
            tier,
            self.tool.lock().unwrap().clone(),
            *self.p_min.lock().unwrap(),
            self.reason.lock().unwrap().clone(),
            latency_ms,
            self.cpu_profile.clone(),
            self.model.clone(),
            &self.text,
            self.log_text,
        );
    }
}

// ------------------------------------------------------------------- stats

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub total: usize,
    pub t0: usize,
    pub t1: usize,
    pub t2: usize,
    pub corrections: usize,
    pub reasons: std::collections::BTreeMap<String, usize>,
    pub lat_t0: Vec<u64>,
    pub lat_t1: Vec<u64>,
    pub lat_t2: Vec<u64>,
    /// (day, turns) for the last 7 calendar days, oldest first.
    pub days: Vec<(String, usize)>,
}

fn pct(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((p * sorted.len() as f64).ceil() as usize).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

impl Stats {
    pub fn hit_rate(&self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        (self.t0 + self.t1) as f64 / self.total as f64
    }
    pub fn correction_rate(&self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        self.corrections as f64 / self.total as f64
    }
}

/// Compute stats over parsed turns.
pub fn compute(turns: &[Turn]) -> Stats {
    let mut s = Stats::default();
    let mut per_day: std::collections::BTreeMap<String, usize> = Default::default();
    for t in turns {
        s.total += 1;
        match t.tier {
            Tier::T0 => {
                s.t0 += 1;
                s.lat_t0.push(t.latency_ms);
            }
            Tier::T1 => {
                s.t1 += 1;
                s.lat_t1.push(t.latency_ms);
            }
            Tier::T2 => {
                s.t2 += 1;
                s.lat_t2.push(t.latency_ms);
            }
        }
        if t.user_correction == Some(true) {
            s.corrections += 1;
        }
        if let Some(r) = &t.escalation_reason {
            *s.reasons.entry(r.clone()).or_default() += 1;
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&t.ts) {
            *per_day.entry(dt.format("%Y-%m-%d").to_string()).or_default() += 1;
        }
    }
    s.lat_t0.sort_unstable();
    s.lat_t1.sort_unstable();
    s.lat_t2.sort_unstable();

    // Last 7 calendar days (today back 6), oldest first.
    let today = chrono::Local::now().date_naive();
    for i in (0..7).rev() {
        let day = (today - chrono::Duration::days(i)).format("%Y-%m-%d").to_string();
        let n = per_day.get(&day).copied().unwrap_or(0);
        s.days.push((day, n));
    }
    s
}

/// Parse a log file's lines into turns (bad lines skipped).
pub fn parse(path: &Path) -> Vec<Turn> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    content
        .lines()
        .filter_map(|l| serde_json::from_str::<Turn>(l).ok())
        .collect()
}

fn fmt_lat(sorted: &[u64]) -> String {
    if sorted.is_empty() {
        return "—".into();
    }
    format!("p50 {} ms  p95 {} ms", pct(sorted, 0.50), pct(sorted, 0.95))
}

/// Render stats as the `--reflex-stats` report.
pub fn report(s: &Stats) -> String {
    let mut out = String::new();
    out.push_str(&format!("Reflex routing log — {} turns\n", s.total));
    out.push_str(&format!("  t0 (rules):  {}\n", s.t0));
    out.push_str(&format!("  t1 (reflex): {}\n", s.t1));
    out.push_str(&format!("  t2 (thinker):{}\n", s.t2));
    out.push_str(&format!("  hit rate (t0+t1): {:.1}%\n", s.hit_rate() * 100.0));
    out.push_str(&format!("  corrections: {} ({:.1}%)\n", s.corrections, s.correction_rate() * 100.0));
    out.push_str("  latency:\n");
    out.push_str(&format!("    t0 {}\n", fmt_lat(&s.lat_t0)));
    out.push_str(&format!("    t1 {}\n", fmt_lat(&s.lat_t1)));
    out.push_str(&format!("    t2 {}\n", fmt_lat(&s.lat_t2)));
    out.push_str("  escalation reasons:\n");
    if s.reasons.is_empty() {
        out.push_str("    —\n");
    } else {
        for (r, n) in &s.reasons {
            out.push_str(&format!("    {r}: {n}\n"));
        }
    }
    out.push_str("  last 7 days:\n");
    for (d, n) in &s.days {
        out.push_str(&format!("    {d}: {n}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(tier: Tier, tool: Option<&str>, reason: Option<&str>, lat: u64, ts: &str) -> Turn {
        Turn {
            ts: ts.into(),
            tier,
            tool: tool.map(String::from),
            p_min: None,
            escalation_reason: reason.map(String::from),
            latency_ms: lat,
            user_correction: None,
            cpu_profile: "x86-avx".into(),
            model: "qwen3-0.6b".into(),
            text: None,
            corrects: None,
        }
    }

    #[test]
    fn line_format_and_field_names() {
        let t = turn(Tier::T1, Some("open"), None, 42, "2026-12-05T10:00:00+00:00");
        let v: serde_json::Value = serde_json::from_str(&to_line(&t)).unwrap();
        assert_eq!(v["tier"], "t1");
        assert_eq!(v["tool"], "open");
        assert_eq!(v["latency_ms"], 42);
        assert!(v["user_correction"].is_null());
        assert!(v.get("text").is_none()); // omitted by default
        assert!(v.get("corrects").is_none());
    }

    #[test]
    fn text_only_when_enabled() {
        let mut t = turn(Tier::T0, Some("open"), None, 1, "2026-12-05T10:00:00+00:00");
        t.text = Some("open Safari".into());
        let v: serde_json::Value = serde_json::from_str(&to_line(&t)).unwrap();
        assert_eq!(v["text"], "open Safari");
    }

    #[test]
    fn correction_detection() {
        assert!(is_correction("no"));
        assert!(is_correction("No, not that one"));
        assert!(is_correction("wrong app"));
        assert!(is_correction("I said Safari"));
        assert!(!is_correction("open Safari"));
        assert!(!is_correction("nope")); // "no" is not a prefix of "nope"
        // In-window references the previous ts; out-of-window does not.
        assert_eq!(
            correction_ref("no", Some("prev"), Duration::from_secs(5)),
            Some("prev".into())
        );
        assert_eq!(correction_ref("no", Some("prev"), Duration::from_secs(21)), None);
        assert_eq!(correction_ref("open", Some("prev"), Duration::from_secs(1)), None);
    }

    #[test]
    fn rotation_keeps_one_backup() {
        let dir = std::env::temp_dir().join(format!("xenon-rl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("reflex.jsonl");
        // Write two lines, rotating with a tiny ceiling so the second append
        // pushes the first into `.1`.
        let a = turn(Tier::T0, Some("open"), None, 1, "2026-12-05T10:00:00+00:00");
        append_line(&path, &a).unwrap();
        rotate(&path, 1); // force rotation now (file > 1 byte)
        let b = turn(Tier::T1, Some("scroll"), None, 2, "2026-12-05T10:01:00+00:00");
        append_line(&path, &b).unwrap();
        let one = dir.join("reflex.jsonl.1");
        assert!(one.exists(), ".1 backup should exist after rotation");
        let backup = std::fs::read_to_string(&one).unwrap();
        assert!(backup.contains("\"tier\":\"t0\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stats_over_fixture() {
        let turns = vec![
            turn(Tier::T0, Some("open"), None, 10, "2026-12-05T10:00:00+00:00"),
            turn(Tier::T1, Some("scroll"), None, 20, "2026-12-05T10:01:00+00:00"),
            turn(Tier::T1, Some("scroll"), None, 30, "2026-12-05T10:02:00+00:00"),
            turn(Tier::T2, None, Some("knowledge"), 100, "2026-12-05T10:03:00+00:00"),
            {
                let mut c = turn(Tier::T2, None, None, 0, "2026-12-05T10:04:00+00:00");
                c.user_correction = Some(true);
                c
            },
        ];
        let s = compute(&turns);
        assert_eq!(s.total, 5);
        assert_eq!((s.t0, s.t1, s.t2), (1, 2, 2));
        assert_eq!(s.corrections, 1);
        assert_eq!(s.reasons.get("knowledge"), Some(&1));
        assert!((s.hit_rate() - 0.6).abs() < 1e-9);
        assert_eq!(pct(&s.lat_t1, 0.50), 20);
        assert_eq!(pct(&s.lat_t1, 0.95), 30);
        let out = report(&s);
        assert!(out.contains("hit rate (t0+t1): 60.0%"));
        assert!(out.contains("knowledge: 1"));
    }

    #[test]
    fn old_config_without_log_fields_loads() {
        // Simulate an old config.json: serialize the default, drop the two new
        // fields, and confirm serde defaults bring them back as false.
        let mut v = serde_json::to_value(XenonConfig::default()).unwrap();
        v.as_object_mut().unwrap().remove("reflex_log_enabled");
        v.as_object_mut().unwrap().remove("reflex_log_text");
        let cfg: XenonConfig = serde_json::from_value(v).unwrap();
        assert!(!cfg.reflex_log_enabled);
        assert!(!cfg.reflex_log_text);
        let _ = json!(null); // keep serde_json import used
    }
}