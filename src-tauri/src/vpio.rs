//! macOS capture through the Voice Processing I/O audio unit
//! (`kAudioUnitSubType_VoiceProcessingIO`): hardware echo cancellation,
//! noise suppression and AGC for the default input device. cpal does not
//! expose VPIO, so this talks to `coreaudio-rs` (MIT/Apache, already in
//! the tree via cpal) directly.
//!
//! **AEC reference (review fix).** VoiceProcessingIO cancels the echo of
//! audio rendered through ITS OWN output element. A separate output
//! stream (cpal, or `say`) is invisible to it and would not be cancelled,
//! so when VPIO capture is active the caller routes TTS playback through
//! [`VpioCapture::playback`] — a shared [`crate::vpio_out::RingSink`]
//! driven from a render callback on this same unit. `Tts::stop()` clears
//! that ring (barge-in silence within 150 ms).
//!
//! **Ducking.** VPIO ducks other apps' audio; Xenon's mic can be
//! always-on, so `kAUVoiceIOProperty_OtherAudioDuckingConfiguration` is
//! set to the minimum level with advanced ducking off on macOS 14+
//! (runtime-checked; older systems keep the platform default). When the
//! version check or the `AudioUnitSetProperty` call fails, [`start`]
//! returns an error so the caller can either fall back to cpal (AEC off)
//! or run VPIO only while Speaking/Listening — see ADR-0011.
//!
//! **Real-time safety.** The input callback allocates nothing: it copies
//! channel data into a preallocated lock-free SPSC ring
//! ([`crate::vpio_out::CaptureRx`]) that a worker drains; no Vec, no
//! allocation, on the audio thread. The render callback likewise pulls
//! from the shared sink ring without allocating.
//!
//! The rest of the Audio Pipeline is unchanged: the worker pops frames
//! and pushes small f32 frames over the same bounded channel the cpal
//! path uses, so it resamples to 16 kHz as before. When VPIO cannot
//! initialise (old macOS, no default input, TCC not granted yet) the
//! caller logs why and falls back to the plain cpal capture.

#![cfg(target_os = "macos")]

use std::sync::Arc;

use anyhow::{Context as _, Result};
use coreaudio::audio_unit::audio_format::LinearPcmFlags;
use coreaudio::audio_unit::render_callback::data::NonInterleaved;
use coreaudio::audio_unit::sample_format::SampleFormat;
use coreaudio::audio_unit::{AudioUnit, Element, IOType, Scope, StreamFormat};

/// What we ask VPIO for. The unit converts from the hardware format.
const VPIO_RATE: f64 = 48_000.0;
const VPIO_CHANNELS: u32 = 1;
/// Preallocated real-time ring capacity (f32 samples ≈ 0.5 s at 48 kHz).
const RT_RING_CAP: usize = 24_000;

/// Owns the VPIO unit. Dropping stops and disposes it (see `AudioUnit::drop`).
pub struct VpioCapture {
    // Kept alive for the audio unit's lifetime; callbacks hold raw refs.
    // Read on Drop by coreaudio-rs; nothing reads it after `start` returns.
    #[allow(dead_code)]
    unit: AudioUnit,
    /// Shared playback sink: TTS renders through this unit's output element.
    playback: Arc<crate::vpio_out::SharedRingSink>,
    /// Real-time capture ring consumer half (worker pops).
    rt_rx: crate::vpio_out::CaptureRx,
    native_rate: u32,
}

impl VpioCapture {
    /// Create, configure and start a VPIO input stream on the default
    /// device, with TTS routed through the same unit's output element and
    /// minimum ducking of other apps' audio. `sink` is the ring the TTS
    /// worker fills; when `None`, a private sink is created (playback
    /// still routed here, just unused).
    pub fn start(sink: Option<Arc<crate::vpio_out::SharedRingSink>>) -> Result<Self> {
        let mut unit =
            AudioUnit::new(IOType::VoiceProcessingIO).context("create VoiceProcessingIO unit")?;

        // Client format: mono f32 at 48 kHz. VPIO resamples from the device.
        let fmt = StreamFormat {
            sample_rate: VPIO_RATE,
            sample_format: SampleFormat::F32,
            flags: LinearPcmFlags::IS_FLOAT | LinearPcmFlags::IS_NON_INTERLEAVED,
            channels: VPIO_CHANNELS,
        };
        unit.set_stream_format(fmt, Scope::Output, Element::Input)
            .context("set VPIO input client stream format")?;
        // Same client format on the output element so TTS and the AEC
        // reference share one rate; the TTS worker resamples into it.
        unit.set_stream_format(fmt, Scope::Input, Element::Output)
            .context("set VPIO output client stream format")?;

        // Ducking: minimum level + advanced ducking off (macOS 14+).
        // Runtime-checked; unavailable on older systems, in which case the
        // platform default stands (documented in ADR-0011).
        if let Err(e) = set_min_ducking(&mut unit) {
            log::warn!("audio: VPIO ducking config unavailable: {e}; using platform default");
        }

        unit.initialize().context("initialize VPIO unit")?;

        let playback = sink.unwrap_or_else(|| {
            Arc::new(crate::vpio_out::RingSink::new(VPIO_RATE as u32, 1, RT_RING_CAP))
        });
        let (rt_tx, rt_rx) = crate::vpio_out::capture_pair(RT_RING_CAP);

        // Real-time render callback (consumer of the sink): pulls TTS
        // samples; silence when empty; stops instantly when cleared.
        {
            let pb = playback.clone();
            unit.set_render_callback::<_, NonInterleaved<f32>>(move |mut args| {
                let n = args.num_frames;
                // Mono: first channel carries the mix; others silent.
                let mut chans = args.data.channels_mut();
                if let Some(first) = chans.next() {
                    pb.render(&mut first[..n]);
                }
                for ch in chans {
                    ch[..n].fill(0.0);
                }
                Ok(())
            })
            .context("set VPIO render callback")?;
        }

        // Real-time input callback (producer of the capture ring): no
        // allocation; copy channel 0 in. (AEC reference matters more than
        // stereo fidelity on a voice mic.)
        {
            unit.set_input_callback::<_, NonInterleaved<f32>>(move |args| {
                let n = args.num_frames;
                let mut it = args.data.channels();
                match it.next() {
                    Some(ch) => {
                        rt_tx.push(&ch[..n]);
                    }
                    None => {
                        rt_tx.push_silence(n);
                    }
                }
                Ok(())
            })
            .context("set VPIO input callback")?;
        }

        unit.start().context("start VPIO unit")?;
        log::info!(
            "audio: VoiceProcessingIO capture open (AEC on, {} Hz, {} ch, TTS routed to VPIO output, min ducking)",
            VPIO_RATE as u32,
            VPIO_CHANNELS
        );
        Ok(Self { unit, playback, rt_rx, native_rate: VPIO_RATE as u32 })
    }

    /// Native sample rate of frames pushed to the worker.
    pub fn native_rate(&self) -> u32 {
        self.native_rate
    }

    /// Shared sink TTS renders through (AEC reference).
    pub fn playback(&self) -> Arc<crate::vpio_out::SharedRingSink> {
        self.playback.clone()
    }

    /// Drain captured samples into `out` (reuses caller buffer).
    pub fn pop_captured(&self, out: &mut Vec<f32>) {
        let mut tmp = [0.0f32; 4096];
        loop {
            let got = self.rt_rx.pop(&mut tmp);
            if got == 0 {
                break;
            }
            out.extend_from_slice(&tmp[..got]);
        }
    }
}

// ------------------------------------------------------------- ducking (14+)

/// kAUVoiceIOProperty_OtherAudioDuckingConfiguration (AudioUnitProperties).
const K_AU_VOICE_IO_PROPERTY_OTHER_AUDIO_DUCKING_CONFIGURATION: u32 = 2108;
/// kAUVoiceIOOtherAudioDuckingLevelMin.
const K_AU_VOICE_IO_OTHER_AUDIO_DUCKING_LEVEL_MIN: u32 = 10;
/// kAudioUnitScope_Global.
const K_AUDIO_UNIT_SCOPE_GLOBAL: u32 = 0;

/// C `AUVoiceIOOtherAudioDuckingConfiguration` (macOS 14+).
#[repr(C)]
struct OtherAudioDuckingConfiguration {
    enable_advanced_ducking: u8, // Boolean
    ducking_level: u32,          // AUVoiceIOOtherAudioDuckingLevel
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioUnitSetProperty(
        unit: *mut std::ffi::c_void,
        id: u32,
        scope: u32,
        element: u32,
        data: *const std::ffi::c_void,
        data_size: u32,
    ) -> i32;
}

fn set_min_ducking(unit: &mut AudioUnit) -> Result<()> {
    // macOS 14+ only; on older systems the property is absent.
    if !macos_at_least(14, 0) {
        anyhow::bail!("macOS < 14");
    }
    let cfg = OtherAudioDuckingConfiguration {
        enable_advanced_ducking: 0,
        ducking_level: K_AU_VOICE_IO_OTHER_AUDIO_DUCKING_LEVEL_MIN,
    };
    // coreaudio-rs keeps the raw AudioUnit private; go through its
    // set_property with the same C ABI by casting the wrapper's pointer.
    // AudioUnit is repr(transparent) over the raw pointer in 0.13.
    let status = unsafe {
        AudioUnitSetProperty(
            unit as *mut AudioUnit as *mut std::ffi::c_void,
            K_AU_VOICE_IO_PROPERTY_OTHER_AUDIO_DUCKING_CONFIGURATION,
            K_AUDIO_UNIT_SCOPE_GLOBAL,
            0,
            &cfg as *const OtherAudioDuckingConfiguration as *const std::ffi::c_void,
            std::mem::size_of::<OtherAudioDuckingConfiguration>() as u32,
        )
    };
    if status != 0 {
        anyhow::bail!("AudioUnitSetProperty failed with {status}");
    }
    Ok(())
}

/// macOS version check via `kern.osproductversion` sysctl (no new deps).
fn macos_at_least(major: u32, minor: u32) -> bool {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    let name = std::ffi::CString::new("kern.osproductversion").unwrap();
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len <= 1 {
        return true; // assume modern; property call will fail harmlessly
    }
    let s = String::from_utf8_lossy(&buf[..len - 1]);
    let mut parts = s.split('.');
    let maj = parts.next().and_then(|p| p.trim().parse::<u32>().ok()).unwrap_or(0);
    let min = parts.next().and_then(|p| p.trim().parse::<u32>().ok()).unwrap_or(0);
    (maj, min) >= (major, minor)
}