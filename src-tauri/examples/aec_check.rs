//! Manual AEC verification (issue #14 review item 4). NEVER run this
//! unattended: opening the mic can trigger a macOS TCC prompt.
//!
//! Plays 3 s of speech through the SAME output path the app uses while
//! recording from the mic, and prints mic RMS during playback with AEC on
//! (VoiceProcessingIO capture + VPIO output) vs off (plain cpal capture +
//! `say` output), so the user can verify echo cancellation actually works.
//!
//! Run from the repo root:
//!   cargo run --manifest-path src-tauri/Cargo.toml --example aec_check
//!   cargo run --manifest-path src-tauri/Cargo.toml --example aec_check -- --aec
//!
//! Requires Microphone permission for the terminal. The speech is the
//! system voice (`say`) so no model download is needed.

#![cfg(target_os = "macos")]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};

fn main() -> anyhow::Result<()> {
    let aec = std::env::args().any(|a| a == "--aec");
    let secs: u64 = std::env::args()
        .find_map(|a| a.strip_prefix("--secs=").and_then(|s| s.parse().ok()))
        .unwrap_or(3);

    // ---- capture: VPIO (AEC on) or plain cpal (off) ---------------------
    let (rms, stop, sink) = capture(aec)?;
    std::thread::sleep(Duration::from_millis(300)); // let capture settle

    // ---- playback through the active path --------------------------------
    let text = "The quick brown fox jumps over the lazy dog.";
    if aec {
        // AEC-ON: render say-output PCM through the VPIO unit's output
        // element (the SAME unit the mic captures from — that is what
        // makes AEC possible). `say` to the speakers directly would
        // bypass the VPIO reference, so never spawn it here.
        let tmp = std::env::temp_dir().join("xenon-aec-check.aiff");
        let _ = std::fs::remove_file(&tmp);
        let status = std::process::Command::new("/usr/bin/say")
            .args(["-o", tmp.to_str().unwrap(), text])
            .status()?;
        if !status.success() {
            anyhow::bail!("say -o failed");
        }
        let pcm = decode_aiff(&tmp)?;
        let _ = std::fs::remove_file(&tmp);
        assert!(!pcm.is_empty(), "decoded pcm empty");
        let sink = sink.as_ref().expect("VPIO sink in AEC mode");
        // Push secs of audio at 48 kHz, chunked so the bounded ring keeps
        // up with the render callback (blocks when full).
        let n = (secs as usize) * 48_000;
        let mut i = 0usize;
        let src_len = pcm.len();
        while i < n {
            let want = (n - i).min(2048);
            let mut chunk = [0.0f32; 2048];
            for (k, slot) in chunk.iter_mut().enumerate().take(want) {
                *slot = pcm[(i + k) % src_len];
            }
            let mut pushed = 0usize;
            while pushed < want {
                let got = sink.push(&chunk[pushed..want]);
                if got == 0 {
                    std::thread::sleep(Duration::from_millis(2));
                } else {
                    pushed += got;
                }
            }
            i += want;
        }
        // Playback happens in the VPIO render callback; the push loop above
        // already blocked until the ring accepted everything, so playback is
        // still draining. Wait it out.
        std::thread::sleep(Duration::from_secs(secs + 1));
    } else {
        let mut child = std::process::Command::new("/usr/bin/say")
            .arg(text)
            .spawn()?;
        std::thread::sleep(Duration::from_secs(secs + 1));
        let _ = child.kill();
    }

    // ---- measure ----------------------------------------------------------
    let t0 = Instant::now();
    let mut peak = 0.0f32;
    let mut sum = 0.0f64;
    let mut n = 0u64;
    while t0.elapsed() < Duration::from_secs(secs) {
        let r = f32::from_bits(rms.load(Ordering::Relaxed));
        peak = peak.max(r);
        sum += r as f64;
        n += 1;
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, Ordering::SeqCst);
    let mean = if n > 0 { (sum / n as f64) as f32 } else { 0.0 };

    println!(
        "AEC {}: mic RMS during {secs}s playback — mean {mean:.4}, peak {peak:.4}",
        if aec { "ON (VoiceProcessingIO)" } else { "OFF (cpal)" }
    );
    println!("(lower with AEC on = echo cancelled)");
    Ok(())
}

type CaptureHandle = (
    Arc<AtomicU32>,
    Arc<AtomicBool>,
    Option<Arc<xenon_lib::vpio_out::SharedRingSink>>,
);

/// Start capture; returns (shared RMS bits, stop flag, VPIO sink).
/// VPIO when `aec`; sink is `Some` only in AEC mode.
fn capture(aec: bool) -> anyhow::Result<CaptureHandle> {
    let rms = Arc::new(AtomicU32::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    if aec {
        let sink = Arc::new(xenon_lib::vpio_out::RingSink::new(48_000, 1, 48_000 * 4));
        let v = xenon_lib::vpio::VpioCapture::start(Some(sink.clone()))?;
        let rms2 = rms.clone();
        let stop2 = stop.clone();
        std::thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                let mut buf = Vec::new();
                v.pop_captured(&mut buf);
                if buf.is_empty() {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                rms2.store(rms_of(&buf).to_bits(), Ordering::Relaxed);
            }
        });
        return Ok((rms, stop, Some(sink)));
    }

    let host = cpal::default_host();
    let device = host.default_input_device().context("no input device")?;
    let supported = device.default_input_config()?;
    let cfg: cpal::StreamConfig = supported.config();
    let rms2 = rms.clone();
    let stream: Stream = match supported.sample_format() {
        SampleFormat::F32 => device.build_input_stream::<f32, _, _>(
            &cfg,
            move |data: &[f32], _| rms2.store(rms_of(data).to_bits(), Ordering::Relaxed),
            |e| log::warn!("capture error: {e}"),
            None,
        )?,
        SampleFormat::I16 => device.build_input_stream::<i16, _, _>(
            &cfg,
            move |data: &[i16], _| {
                let f: Vec<f32> = data.iter().map(|&s| s as f32 / 32768.0).collect();
                rms2.store(rms_of(&f).to_bits(), Ordering::Relaxed);
            },
            |e| log::warn!("capture error: {e}"),
            None,
        )?,
        other => anyhow::bail!("unsupported format {other:?}"),
    };
    stream.play()?;
    // Leak intentionally: the stream must outlive the measurement.
    std::mem::forget(stream);
    Ok((rms, stop, None))
}

fn rms_of(buf: &[f32]) -> f32 {
    if buf.is_empty() {
        return 0.0;
    }
    let sum: f32 = buf.iter().map(|v| v * v).sum();
    (sum / buf.len() as f32).sqrt()
}

/// Decode AIFF (`say -o`) to mono f32 via afconvert → WAV, parse data chunk.
fn decode_aiff(path: &std::path::Path) -> anyhow::Result<Vec<f32>> {
    let wav = path.with_extension("wav");
    let status = std::process::Command::new("/usr/bin/afconvert")
        .args(["-f", "WAVE", "-d", "f32", "-c", "1", path.to_str().unwrap(), wav.to_str().unwrap()])
        .status()?;
    if !status.success() {
        anyhow::bail!("afconvert failed");
    }
    let bytes = std::fs::read(&wav)?;
    let mut i = 12usize;
    while i + 8 <= bytes.len() {
        let id = &bytes[i..i + 4];
        let sz = u32::from_le_bytes([bytes[i + 4], bytes[i + 5], bytes[i + 6], bytes[i + 7]]) as usize;
        if id == b"data" {
            let data = &bytes[i + 8..(i + 8 + sz).min(bytes.len())];
            let pcm: Vec<f32> = data
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            return Ok(pcm);
        }
        i += 8 + sz + (sz & 1);
    }
    anyhow::bail!("no data chunk in wav")
}