//! Kyutai Pocket-TTS vs Kokoro evaluation harness (scratch; not part of app).
//!
//! Builds ONE sherpa-onnx OfflineTts per model, synthesizes a fixed sentence
//! set twice (warm-up + measured), reports first-chunk ms + total ms + output
//! audio seconds + a WAV per sentence per model for offline quality review.
//!
//!   cargo build --release --example pocket_bench
//!   POCKET_DIR=<pocket model dir> KOKORO_DIR=<kokoro model dir> \
//!     OUT=scripts/stress/out/pocket target/release/examples/pocket_bench

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use sherpa_onnx::{
    GenerationConfig, OfflineTts, OfflineTtsConfig, OfflineTtsKokoroModelConfig,
    OfflineTtsModelConfig, OfflineTtsPocketModelConfig,
};

fn physical_cores() -> i32 {
    std::process::Command::new("sysctl")
        .args(["-n", "hw.physicalcpu"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(4)
}

fn opt_file(dir: &std::path::Path, name: &str) -> Option<String> {
    let p = dir.join(name);
    p.exists().then(|| p.to_string_lossy().to_string())
}

fn first_with_prefix(dir: &std::path::Path, prefix: &str) -> Option<String> {
    let entries = dir.read_dir().ok()?;
    let mut names: Vec<_> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(prefix) && n.ends_with(".onnx"))
        .collect();
    names.sort();
    names.into_iter().next().map(|n| dir.join(n).to_string_lossy().to_string())
}

const SENTENCES: &[&str] = &[
    "ok, opening Safari",
    "Done. The report is on your desktop.",
    "Alright, opening Safari and switching to Mail now",
    "Sure, one moment while I check that for you.",
    "I found three unread messages in your inbox.",
    "Opening Xenon preferences, then switching to Mail.",
    "Hmm, I'm not sure I understood; could you say that again?",
    "Note: the meeting moved to noon tomorrow.",
    "Switching to Terminal, waiting for it to come forward.",
    "Your timer is set for five minutes.",
];

fn synth(model: &OfflineTts, text: &str, reference: &Option<(Vec<f32>, i32)>) -> (f64, f64, usize, u32, Vec<f32>) {
    let first_ns = Arc::new(AtomicU64::new(0));
    let f = first_ns.clone();
    let start = Instant::now();
    let cb = move |_pcm: &[f32], _sr: f32| -> bool {
        f.fetch_max(start.elapsed().as_nanos() as u64, Ordering::SeqCst);
        true
    };
    let mut gen = GenerationConfig::default();
    if let Some((audio, rate)) = reference {
        gen.reference_audio = Some(audio.clone());
        gen.reference_sample_rate = *rate;
    }
    let audio = model
        .generate_with_config(text, &gen, Some(cb))
        .expect("synth");
    let total_ms = start.elapsed().as_secs_f64() * 1000.0;
    let fns = first_ns.load(Ordering::SeqCst);
    let first_ms = if fns == 0 { total_ms } else { fns as f64 / 1e6 };
    (first_ms, total_ms, audio.samples().len(), audio.sample_rate() as u32, audio.samples().to_vec())
}

fn write_wav(path: &std::path::Path, samples: &[f32], rate: u32) {
    let mut buf = Vec::with_capacity(44 + samples.len() * 2);
    let n = (samples.len() * 2) as u32;
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + n).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&(rate * 2).to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&n.to_le_bytes());
    for s in samples {
        buf.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    let _ = std::fs::write(path, buf);
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if v.is_empty() { return 0.0; }
    let idx = ((v.len() - 1) as f64 * p).round() as usize;
    v[idx.min(v.len() - 1)]
}

fn bench(name: &str, model: &OfflineTts, out: &std::path::Path, reference: &Option<(Vec<f32>, i32)>) {
    // warm-up (also proves the session loads + first synth works)
    let _ = synth(model, "Warm up.", reference);
    let mut firsts = Vec::new();
    let mut totals = Vec::new();
    let mut rtfs = Vec::new();
    for (i, s) in SENTENCES.iter().enumerate() {
        let (first_ms, total_ms, n, rate, pcm) = synth(model, s, reference);
        let audio_s = n as f64 / rate.max(1) as f64;
        println!(
            "{name}\t{i}\tfirst_ms={first_ms:.1}\ttotal_ms={total_ms:.1}\taudio_s={audio_s:.2}\trate={rate}"
        );
        write_wav(&out.join(format!("{name}-{i:02}.wav")), &pcm, rate);
        firsts.push(first_ms);
        totals.push(total_ms);
        rtfs.push(total_ms / 1000.0 / audio_s.max(1e-9));
    }
    println!(
        "{name}: n={} first p50={:.1} p95={:.1} total p50={:.1} p95={:.1} rtf p50={:.2}",
        SENTENCES.len(),
        pct(&mut firsts.clone(), 0.5),
        pct(&mut firsts.clone(), 0.95),
        pct(&mut totals.clone(), 0.5),
        pct(&mut totals.clone(), 0.95),
        pct(&mut rtfs.clone(), 0.5),
    );
}

fn main() {
    let out = std::env::var("OUT").unwrap_or_else(|_| "scripts/stress/out/pocket".into());
    std::fs::create_dir_all(&out).unwrap();
    let threads = physical_cores();

    if let Ok(dir) = std::env::var("KOKORO_DIR") {
        let d = std::path::Path::new(&dir);
        let lexicon = match (
            opt_file(d, "lexicon-us-en.txt"),
            opt_file(d, "lexicon-gb-en.txt"),
        ) {
            (Some(a), Some(b)) => format!("{a},{b}").into(),
            (Some(a), None) => a.into(),
            (None, Some(b)) => b.into(),
            (None, None) => None,
        };
        let cfg = OfflineTtsConfig {
            model: OfflineTtsModelConfig {
                kokoro: OfflineTtsKokoroModelConfig {
                    model: opt_file(d, "model.onnx"),
                    voices: opt_file(d, "voices.bin"),
                    tokens: opt_file(d, "tokens.txt"),
                    lexicon,
                    ..Default::default()
                },
                num_threads: threads,
                ..Default::default()
            },
            ..Default::default()
        };
        let model = OfflineTts::create(&cfg).expect("kokoro load");
        bench("kokoro", &model, std::path::Path::new(&out), &None);
    }

    if let Ok(dir) = std::env::var("POCKET_DIR") {
        let d = std::path::Path::new(&dir);
        let cfg = OfflineTtsConfig {
            model: OfflineTtsModelConfig {
                pocket: OfflineTtsPocketModelConfig {
                    lm_flow: first_with_prefix(d, "lm_flow"),
                    lm_main: first_with_prefix(d, "lm_main"),
                    encoder: first_with_prefix(d, "encoder"),
                    decoder: first_with_prefix(d, "decoder"),
                    text_conditioner: first_with_prefix(d, "text_conditioner"),
                    vocab_json: opt_file(d, "vocab.json"),
                    token_scores_json: opt_file(d, "token_scores.json"),
                    voice_embedding_cache_capacity: 8,
                },
                num_threads: threads,
                ..Default::default()
            },
            ..Default::default()
        };
        let model = OfflineTts::create(&cfg).expect("pocket load");
        let reference = std::env::var("POCKET_REF").ok().map(|p| {
            let w = sherpa_onnx::Wave::read(&p).expect("read reference wav");
            (w.samples().to_vec(), w.sample_rate())
        });
        bench("pocket", &model, std::path::Path::new(&out), &reference);
    }
}
