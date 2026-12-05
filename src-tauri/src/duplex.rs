//! Duplex voice state machines (local-pack.md §6, §9; issue #14).
//!
//! Pure logic only — no audio devices, no tokio — so barge-in, backchannel
//! and the reflex idle-stop timer are unit-testable without a mic.

use std::time::{Duration, Instant};

/// VAD frames are ~30 ms of 16 kHz audio (one Silero window per frame).
pub const VAD_FRAME_MS: f32 = 30.0;

// ------------------------------------------------------------------ barge-in

/// Barge-in detector (spec §6): while the pet is Speaking, once VAD speech has
/// been continuous for `min_ms` the pet is interrupted. Fires at most once per
/// speech run; [`BargeIn::reset`] re-arms it (the runtime resets when the pet
/// stops Speaking).
#[derive(Debug, Default)]
pub struct BargeIn {
    run_ms: f32,
    fired: bool,
}

impl BargeIn {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.run_ms = 0.0;
        self.fired = false;
    }

    /// Feed one VAD frame (`speech` = probability ≥ 0.5, same threshold as the
    /// segmenter). Returns true on the frame where the run crosses `min_ms`.
    pub fn push(&mut self, speech: bool, min_ms: u32) -> bool {
        if self.fired {
            return false;
        }
        if speech {
            self.run_ms += VAD_FRAME_MS;
            if self.run_ms >= min_ms as f32 {
                self.fired = true;
                return true;
            }
        } else {
            self.run_ms = 0.0;
        }
        false
    }

    /// Milliseconds of continuous speech seen so far (diagnostics/tests).
    #[cfg(test)]
    pub fn run_ms(&self) -> f32 {
        self.run_ms
    }
}

// ------------------------------------------------------------------ pre-roll

/// Fixed-size ring of the most recent 16 kHz samples, so a barge-in utterance
/// keeps its first syllables (spec §6: 500 ms pre-roll).
#[derive(Debug)]
pub struct PreRoll {
    buf: Vec<f32>,
    cap: usize,
}

impl PreRoll {
    pub fn new(cap_ms: u64) -> Self {
        let cap = (16_000u64 * cap_ms / 1000) as usize;
        Self { buf: Vec::with_capacity(cap), cap }
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }

    pub fn push(&mut self, samples: &[f32]) {
        self.buf.extend_from_slice(samples);
        if self.buf.len() > self.cap {
            let drop = self.buf.len() - self.cap;
            self.buf.drain(..drop);
        }
    }

    /// Copy of the current pre-roll (oldest first).
    pub fn snapshot(&self) -> Vec<f32> {
        self.buf.clone()
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }
}

// --------------------------------------------------------------- backchannel

/// Backchannel filler decision (spec §6): a thinker turn that has produced no
/// audio 1.2 s after end of speech gets one short cached filler.
pub const BACKCHANNEL_DELAY: Duration = Duration::from_millis(1200);
/// Pre-synthesised at TTS init so it costs no synthesis time.
pub const FILLER_TEXT: &str = "Mm, one sec.";

/// True when the filler should be spoken: the turn is still silent and the
/// delay has passed. Never for turns that already spoke or finished quickly
/// (the caller disarms then).
#[cfg(test)]
pub fn filler_due(silent: bool, elapsed: Duration) -> bool {
    silent && elapsed >= BACKCHANNEL_DELAY
}

// ----------------------------------------------------------- reflex idle-stop

/// Reflex sidecar idle-stop decision (spec §9): stop after
/// `reflex_idle_minutes` without a reflex turn. 0 = never.
pub fn idle_stop_due(last_turn: Instant, now: Instant, idle_minutes: u64) -> bool {
    idle_minutes > 0 && now.duration_since(last_turn) >= Duration::from_secs(idle_minutes * 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn barge_in_fires_only_after_min_speech() {
        let mut b = BargeIn::new();
        // 240 ms of speech: below the 250 ms default.
        for i in 0..8 {
            assert!(!b.push(true, 250), "frame {i} must not fire");
        }
        // 270 ms: fires.
        assert!(b.push(true, 250));
        // Fires once per run.
        assert!(!b.push(true, 250));
    }

    #[test]
    fn barge_in_silence_resets_the_run() {
        let mut b = BargeIn::new();
        for _ in 0..7 {
            b.push(true, 250);
        }
        b.push(false, 250);
        assert_eq!(b.run_ms(), 0.0);
        // Needs the full 250 ms again.
        for i in 0..8 {
            assert!(!b.push(true, 250), "frame {i} must not fire");
        }
        assert!(b.push(true, 250));
    }

    #[test]
    fn barge_in_reset_rearms() {
        let mut b = BargeIn::new();
        for _ in 0..9 {
            b.push(true, 250);
        }
        b.reset();
        assert!(!b.push(true, 250));
    }

    #[test]
    fn pre_roll_keeps_only_the_last_500ms() {
        let mut p = PreRoll::new(500);
        p.push(&vec![0.5; 8_000]); // exactly 500 ms
        assert_eq!(p.len(), 8_000);
        p.push(&vec![0.25; 4_000]); // +250 ms -> oldest 250 ms dropped
        assert_eq!(p.len(), 8_000);
        let snap = p.snapshot();
        assert!((snap[0] - 0.5).abs() < 1e-6);
        assert!((snap[snap.len() - 1] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn filler_only_when_silent_and_slow() {
        assert!(!filler_due(false, BACKCHANNEL_DELAY));
        assert!(!filler_due(true, Duration::from_millis(1199)));
        assert!(filler_due(true, BACKCHANNEL_DELAY));
    }

    #[test]
    fn idle_stop_never_when_zero_and_only_after_minutes() {
        let start = Instant::now();
        assert!(!idle_stop_due(start, start + Duration::from_secs(3600), 0));
        assert!(!idle_stop_due(start, start + Duration::from_secs(14 * 60), 15));
        assert!(idle_stop_due(start, start + Duration::from_secs(15 * 60), 15));
        assert!(idle_stop_due(start, start + Duration::from_secs(16 * 60), 15));
    }
}