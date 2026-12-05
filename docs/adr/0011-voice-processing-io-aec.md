# 11. VoiceProcessingIO echo cancellation for the always-on mic

- Status: accepted
- Date: 2026-12-05
- Supersedes: none (amends ADR-0005, which mandates cpal for capture)

## Context

The duplex-voice work (issue #14, spec `docs/specs/local-pack.md` §6/§9) needs the
mic open while the pet is Speaking: barge-in detects ≥250 ms of speech and cuts
TTS playback. With a plain cpal input stream the pet hears its own voice and
either barge-ins on itself or loops (STT hears TTS, agent re-replies).

ADR-0005 (audio stack: cpal + sherpa-onnx + Kokoro) mandates cpal for capture.
macOS ships echo cancellation (AECM, plus the platform beamformer/AGC) inside
`kAudioUnitSubType_VoiceProcessingIO`; cpal exposes only the plain input unit.

## Decision

On macOS, when `voice_aec` is true (default), open the mic through
VoiceProcessingIO via `coreaudio-rs` (already in the tree through cpal; same
MIT/Apache licensing) instead of cpal:

- mono client format, 48 kHz, non-interleaved f32; the VPIO resamples the
  hardware rate to it;
- the input callback pushes frames through the existing VAD/STT path
  unchanged (`run_vad`);
- if VPIO cannot start, fall back to the cpal stream and log the reason
  (no silent degradation).

Other platforms keep cpal (no VPIO equivalent in the tree).

## Consequences

- Barge-in works with the mic open during TTS; the echo guard in the runtime
  stays as a backstop for the non-AEC fallback.
- Capture format is fixed to mono 48 kHz on macOS; the segmenter already
  resamples.

## Review fixes (2026-12-05)

1. **AEC reference.** VoiceProcessingIO only cancels echo of audio rendered
   through ITS OWN output element; a separate cpal output (or `say`) is
   invisible to it. When VPIO capture is active, TTS playback is routed
   through the same unit's output element: the TTS worker resamples mono
   into a shared lock-free `RingSink`, a render callback pulls it, silence
   otherwise. Barge-in `Tts::stop()` clears the ring (silence within one
   render quantum, <<150 ms budget); `wait_drained` sees the sink drain.
   `say` fallback + lip-sync (`speech-level` from the same `Playback`
   buffer) are unchanged; `run_say` (non-neural fallback) still uses the
   system output when no VPIO sink is set, and a separate `say` process
   under VPIO is NOT cancelled — accepted, `say` fallback is a last resort.
   When VPIO cannot start, capture falls back to cpal AND playback stays
   on the current path (no silent degradation, both logged).
2. **Ducking.** `kAUVoiceIOProperty_OtherAudioDuckingConfiguration` (2108,
   macOS 14+) set to `mDuckingLevel = kAUVoiceIOOtherAudioDuckingLevelMin`
   (10), `mEnableAdvancedDucking = false`. Availability is checked at
   runtime (macOS version sysctl + `AudioUnitSetProperty` return code); on
   older macOS the platform default stands and a warning is logged.
   Because Xenon's mic can be always-on, VPIO's ducking would otherwise
   lower other apps' audio all day; the minimum level avoids that.
3. **Real-time safety.** The input callback allocates nothing: channel
   data is copied into a preallocated SPSC ring; the worker pops into a
   reused buffer. The render callback pulls into a caller-provided buffer.
   Rings use the `rtrb` crate (MIT/Apache); ownership is split
   (producer thread / consumer thread) — no `unsafe` touches ring memory.
   Barge-in `clear()` is consumer-side only: the stop thread bumps a flush
   generation, the render callback flushes its own read position (the old
   hand-rolled cross-thread `clear()` was UB).
4. **Verification.** `src-tauri/examples/aec_check.rs` (manual; needs
   Microphone permission; never run by the agent):
   `cargo run --manifest-path src-tauri/Cargo.toml --example aec_check` and
   `-- --aec`, prints mic RMS during 3 s playback AEC on vs off.
- One extra native audio unit at runtime; AEC adds a small CPU cost (platform
  DSP) — accepted for the duplex feel (L1 decision, issue #14).
- Other apps' audio is ducked at minimum while VPIO runs (see fix 2 above).
- ADR-0005 stands for everything else (playback, STT, TTS).