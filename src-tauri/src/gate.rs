//! Model-selection latency gate (spec §7, issue #7).
//!
//! After an install (or the first start) the manager runs 5 warm reflex calls
//! on a fixed harmless utterance and computes p50. If the model is LFM3-1.7B
//! and p50 > 1.0 s on this machine, Xenon switches to Qwen3-0.6B when it is
//! installed, otherwise offers it to the user.
//!
//! The decision logic ([`decide`]) is pure and unit-tested; [`run`] does the
//! I/O (5 calls through the reflex provider, nothing is ever executed — the
//! gate only measures latency, it never runs a tool).

use std::time::Duration;

use crate::config::XenonConfig;
use crate::engine::EngineManager;
use crate::reflex;
use crate::tools::Tool;

/// The default model the gate measures, and its fallback.
pub const GATED_MODEL: &str = "lfm3-1.7b";
/// The automatic fallback when the gate fails.
pub const FALLBACK_MODEL: &str = "qwen3-0.6b";
/// p50 ceiling (seconds) for the gated model.
pub const P50_LIMIT: f64 = 1.0;
/// Warm calls per measurement.
const CALLS: usize = 5;
/// Fixed harmless utterance (never executed; only timed).
const UTTERANCE: &str = "warm up";

/// What the gate decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Keep the current model.
    Keep,
    /// Switch to *0* now (it is installed).
    Switch(String),
    /// Offer *0* to the user (not installed).
    Offer(String),
}

/// Pure decision: only LFM3-1.7B is gated; a p50 at or under the limit keeps
/// it; otherwise Qwen3-0.6B is used when installed, else offered.
pub fn decide(model_id: &str, p50: f64, installed: &[String]) -> Action {
    if model_id != GATED_MODEL || p50 <= P50_LIMIT {
        return Action::Keep;
    }
    let has = |id: &str| installed.iter().any(|m| m == id);
    if has(FALLBACK_MODEL) {
        Action::Switch(FALLBACK_MODEL.to_string())
    } else {
        Action::Offer(FALLBACK_MODEL.to_string())
    }
}

/// p50 of *samples* (seconds). Empty → 0.
pub fn p50(samples: &[Duration]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut v: Vec<f64> = samples.iter().map(|d| d.as_secs_f64()).collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// Installed reflex model ids (GGUF files present under `models/reflex`).
pub fn installed_models() -> Vec<String> {
    let dir = crate::engine::models_dir();
    let mut ids = Vec::new();
    for m in crate::engine::manifest().models {
        if dir.join(&m.file).exists() {
            ids.push(m.id);
        }
    }
    ids
}

/// Run the gate for the *running* engine. Returns the action taken; the p50 is
/// stored in `cfg.reflex_gate_results[profile]` by the caller.
///
/// Nothing is executed: the reflex request is timed and dropped.
pub async fn run(
    mgr: &EngineManager,
    cfg: &XenonConfig,
    tools: &[Box<dyn Tool>],
) -> Option<(Action, f64)> {
    let profile = mgr.profile().await?;
    let model_id = crate::engine::selected_model(Some(cfg)).id;
    let provider = reflex::provider(&profile);
    let req = reflex::request(&profile.model, &model_id, tools, UTTERANCE);
    let mut samples = Vec::with_capacity(CALLS);
    for _ in 0..CALLS {
        let t = std::time::Instant::now();
        let _ = provider.chat_response(req.clone()).await;
        samples.push(t.elapsed());
    }
    let p = p50(&samples);
    let action = decide(&model_id, p, &installed_models());
    Some((action, p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn installed(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn non_gated_model_always_keeps() {
        assert_eq!(decide("qwen3-0.6b", 9.0, &installed(&[])), Action::Keep);
        assert_eq!(decide("qwen3-1.7b", 9.0, &installed(&["qwen3-0.6b"])), Action::Keep);
    }

    #[test]
    fn fast_lfm3_keeps() {
        assert_eq!(decide(GATED_MODEL, 0.4, &installed(&[])), Action::Keep);
        assert_eq!(decide(GATED_MODEL, P50_LIMIT, &installed(&[])), Action::Keep);
    }

    #[test]
    fn slow_lfm3_switches_when_fallback_installed() {
        assert_eq!(
            decide(GATED_MODEL, 1.5, &installed(&["qwen3-0.6b"])),
            Action::Switch("qwen3-0.6b".to_string())
        );
    }

    #[test]
    fn slow_lfm3_offers_when_fallback_missing() {
        assert_eq!(
            decide(GATED_MODEL, 1.5, &installed(&["lfm3-1.7b"])),
            Action::Offer("qwen3-0.6b".to_string())
        );
        assert_eq!(decide(GATED_MODEL, 1.5, &installed(&[])), Action::Offer("qwen3-0.6b".to_string()));
    }

    #[test]
    fn p50_picks_median_and_handles_empty() {
        assert_eq!(p50(&[]), 0.0);
        let s = [Duration::from_millis(100), Duration::from_millis(300), Duration::from_millis(200)];
        assert!((p50(&s) - 0.2).abs() < 1e-9);
        let even = [Duration::from_millis(100), Duration::from_millis(400)];
        assert!((p50(&even) - 0.4).abs() < 1e-9);
    }
}