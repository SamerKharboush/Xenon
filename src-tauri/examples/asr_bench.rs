//! ASR evaluation harness (issue #10, spec §4.7).
//!
//! Transcribes a fixed set of English command clips with four engines and
//! reports WER, per-clip latency (p50/p95) and resident RAM:
//!   - whisper `base.en`  (current Intel default)
//!   - whisper `tiny.en`
//!   - sherpa-onnx Parakeet TDT 0.6B v3 int8
//!   - sherpa-onnx Qwen3-ASR-0.6B int8
//!
//! Clips are generated into `scripts/stress/out/asr/clips/` from known
//! ground-truth text using the installed Kokoro TTS (varied speakers) plus the
//! macOS `say` voice, so no user audio is needed. Run:
//!
//! ```text
//! cargo run --release --example asr_bench
//! ```
//!
//! Skips any engine whose model files are absent. Writes
//! `scripts/stress/out/asr/asr-summary.tsv` and per-clip `asr-<engine>.tsv`.

use std::path::{Path, PathBuf};
use std::time::Instant;

use sherpa_onnx::{
    GenerationConfig, OfflineRecognizer, OfflineRecognizerConfig, OfflineTts, OfflineTtsConfig,
    OfflineTtsKokoroModelConfig, OfflineTtsModelConfig, OfflineTransducerModelConfig, Wave,
};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

const TARGET_RATE: u32 = 16_000;

/// Command-like ground-truth clips, 3–10 words each.
const CLIPS: &[&str] = &[
    "open safari",
    "scroll down a lot",
    "what's the weather in cairo",
    "turn it down",
    "open example dot com",
    "stop the music",
    "go to sleep",
    "what time is it",
    "read this page",
    "close the window",
    "search for cats",
    "play some jazz",
];

fn out_dir() -> PathBuf {
    std::env::var_os("XENON_ASR_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/stress/out/asr"))
}

fn app_support_models() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join("Library/Application Support/com.xenon.app/models")
}

/// First file in `dir` whose name starts with `prefix` and ends with `.onnx`.
fn first_onnx(dir: &Path, prefix: &str) -> Option<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(prefix) && n.ends_with(".onnx"))
        .collect();
    names.sort();
    names
        .into_iter()
        .next()
        .map(|n| dir.join(n).to_string_lossy().to_string())
}

fn resample_linear(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || input.is_empty() {
        return input.to_vec();
    }
    let ratio = to as f64 / from as f64;
    let out_len = (input.len() as f64 * ratio).round() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src = i as f64 / ratio;
        let lo = src.floor() as usize;
        let hi = (lo + 1).min(input.len() - 1);
        let frac = (src - lo as f64) as f32;
        out.push(input[lo] * (1.0 - frac) + input[hi] * frac);
    }
    out
}

fn kokoro_lexicon(dir: &Path) -> Option<String> {
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("lexicon") && n.ends_with(".txt"))
        })
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    files.sort_by_key(|path| {
        match Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("") {
            "lexicon-us-en.txt" | "lexicon-en-us.txt" => 0,
            "lexicon-gb-en.txt" => 1,
            "lexicon-zh.txt" => 2,
            _ => 3,
        }
    });
    (!files.is_empty()).then(|| files.join(","))
}

fn load_kokoro() -> Option<OfflineTts> {
    let dir = app_support_models().join("kokoro-multi-lang-v1_0");
    if !dir.join("model.onnx").exists() || !dir.join("voices.bin").exists() {
        eprintln!("skip Kokoro generation: model absent at {}", dir.display());
        return None;
    }
    let cfg = OfflineTtsConfig {
        model: OfflineTtsModelConfig {
            num_threads: 4,
            kokoro: OfflineTtsKokoroModelConfig {
                model: Some(dir.join("model.onnx").to_string_lossy().to_string()),
                voices: Some(dir.join("voices.bin").to_string_lossy().to_string()),
                tokens: Some(dir.join("tokens.txt").to_string_lossy().to_string()),
                lexicon: kokoro_lexicon(&dir),
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    OfflineTts::create(&cfg)
}

/// `say` -> AIFF -> 16 kHz mono f32 via afconvert.
fn say_clip(text: &str, voice: &str, dst: &Path) -> bool {
    let aiff = dst.with_extension("aiff");
    let wav = dst.with_extension("wav");
    let mut ok = std::process::Command::new("/usr/bin/say")
        .args(["-v", voice, "-o"])
        .arg(&aiff)
        .arg(text)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        ok = std::process::Command::new("/usr/bin/afconvert")
            .args(["-f", "WAVE", "-d", "LEF32@16000", "-c", "1"])
            .arg(&aiff)
            .arg(&wav)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    let _ = std::fs::remove_file(&aiff);
    if !ok {
        return false;
    }
    let samples = Wave::read(&wav.to_string_lossy()).map(|w| w.samples().to_vec());
    let _ = std::fs::remove_file(&wav);
    match samples {
        Some(s) if !s.is_empty() => {
            std::fs::write(dst, pack_f32(&s)).is_ok()
        }
        _ => false,
    }
}

fn pack_f32(samples: &[f32]) -> Vec<u8> {
    let mut v = Vec::with_capacity(samples.len() * 4);
    for &s in samples {
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

fn unpack_f32(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Generate clips (Kokoro + say) into `dir`. Returns (name, samples, text).
fn generate_clips(dir: &Path) -> Vec<(String, Vec<f32>, String)> {
    std::fs::create_dir_all(dir).unwrap();
    let kokoro = load_kokoro();
    let mut clips = Vec::new();
    for (i, text) in CLIPS.iter().enumerate() {
        // Kokoro, cycling speakers for variety.
        if let Some(tts) = &kokoro {
            let gen = GenerationConfig {
                speed: 1.0,
                sid: (i % 11) as i32,
                ..Default::default()
            };
            if let Some(audio) =
                tts.generate_with_config(text, &gen, None::<fn(&[f32], f32) -> bool>)
            {
                let pcm = resample_linear(audio.samples(), audio.sample_rate() as u32, TARGET_RATE);
                let name = format!("k{i:02}.f32");
                let _ = std::fs::write(dir.join(&name), pack_f32(&pcm));
                let _ = std::fs::write(dir.join(format!("k{i:02}.txt")), format!("{text}\n"));
                clips.push((name, pcm, text.to_string()));
            }
        }
        // macOS say, two voices alternating.
        let voice = if i % 2 == 0 { "Samantha" } else { "Daniel" };
        let name = format!("s{i:02}.f32");
        if say_clip(text, voice, &dir.join(&name)) {
            let pcm = unpack_f32(&std::fs::read(dir.join(&name)).unwrap());
            let _ = std::fs::write(dir.join(format!("s{i:02}.txt")), format!("{text}\n"));
            clips.push((name, pcm, text.to_string()));
        }
    }
    clips
}

fn rss_kb() -> u64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn word_wer(reference: &str, hypothesis: &str) -> f64 {
    let r: Vec<&str> = reference.split_whitespace().collect();
    let h: Vec<&str> = hypothesis.split_whitespace().collect();
    if r.is_empty() {
        return if h.is_empty() { 0.0 } else { 1.0 };
    }
    let mut prev: Vec<usize> = (0..=h.len()).collect();
    let mut cur = vec![0usize; h.len() + 1];
    for (i, &rw) in r.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &hw) in h.iter().enumerate() {
            let cost = if rw.eq_ignore_ascii_case(hw) { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[h.len()] as f64 / r.len() as f64
}

fn percentile(sorted: &[f64], p: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[(sorted.len() * p / 100).min(sorted.len() - 1)]
}

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

struct EngineResult {
    name: String,
    n: usize,
    wer: f64,
    p50: f64,
    p95: f64,
    rss_kb: u64,
}

fn run_whisper(name: &str, path: &Path, clips: &[(String, Vec<f32>, String)]) -> Option<EngineResult> {
    if !path.exists() {
        eprintln!("skip {name}: absent at {}", path.display());
        return None;
    }
    let mut params = WhisperContextParameters::new();
    params.use_gpu(false); // Intel Metal is broken for STT; CPU only.
    let ctx = WhisperContext::new_with_params(path, params).expect("load whisper");
    let rss = rss_kb();
    let mut times = Vec::new();
    let mut wer_sum = 0.0;
    for (_, samples, text) in clips {
        let threads = std::thread::available_parallelism().map(|n| n.get() as i32).unwrap_or(4).min(8);
        let mut fp = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        fp.set_n_threads(threads);
        fp.set_language(Some("en"));
        fp.set_translate(false);
        fp.set_no_context(true);
        fp.set_single_segment(true);
        fp.set_print_special(false);
        fp.set_print_progress(false);
        fp.set_print_realtime(false);
        fp.set_print_timestamps(false);
        let t0 = Instant::now();
        let mut hyp = String::new();
        if let Ok(mut state) = ctx.create_state() {
            if state.full(fp, samples).is_ok() {
                for seg in state.as_iter() {
                    if let Ok(s) = seg.to_str_lossy() {
                        hyp.push_str(&s);
                    }
                }
            }
        }
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
        wer_sum += word_wer(text, &normalize(&hyp));
    }
    Some(EngineResult {
        name: name.to_string(),
        n: clips.len(),
        wer: wer_sum / clips.len() as f64,
        p50: percentile(&sorted(&mut times), 50),
        p95: percentile(&sorted(&mut times), 95),
        rss_kb: rss,
    })
}

fn sorted(v: &mut [f64]) -> Vec<f64> {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v.to_vec()
}

fn run_sherpa(
    name: &str,
    cfg: OfflineRecognizerConfig,
    clips: &[(String, Vec<f32>, String)],
) -> Option<EngineResult> {
    let rec = OfflineRecognizer::create(&cfg)?;
    let rss = rss_kb();
    let mut times = Vec::new();
    let mut wer_sum = 0.0;
    for (_, samples, text) in clips {
        let stream = rec.create_stream();
        stream.accept_waveform(TARGET_RATE as i32, samples);
        let t0 = Instant::now();
        rec.decode(&stream);
        let hyp = stream.get_result().map(|r| r.text).unwrap_or_default();
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
        wer_sum += word_wer(text, &normalize(&hyp));
    }
    Some(EngineResult {
        name: name.to_string(),
        n: clips.len(),
        wer: wer_sum / clips.len() as f64,
        p50: percentile(&sorted(&mut times), 50),
        p95: percentile(&sorted(&mut times), 95),
        rss_kb: rss,
    })
}

fn parakeet_config(dir: &Path) -> Option<OfflineRecognizerConfig> {
    let encoder = first_onnx(dir, "encoder")?;
    let decoder = first_onnx(dir, "decoder")?;
    let joiner = first_onnx(dir, "joiner")?;
    let mut cfg = OfflineRecognizerConfig::default();
    cfg.model_config.transducer = OfflineTransducerModelConfig {
        encoder: Some(encoder),
        decoder: Some(decoder),
        joiner: Some(joiner),
    };
    cfg.model_config.tokens = Some(dir.join("tokens.txt").to_string_lossy().to_string());
    cfg.model_config.model_type = Some("nemo_transducer".into());
    Some(cfg)
}

fn qwen3_config(dir: &Path) -> Option<OfflineRecognizerConfig> {
    let conv = first_onnx(dir, "conv_frontend")?;
    let encoder = first_onnx(dir, "encoder")?;
    let decoder = first_onnx(dir, "decoder")?;
    let tokenizer = if dir.join("tokenizer").is_dir() {
        Some(dir.join("tokenizer").to_string_lossy().to_string())
    } else {
        first_onnx(dir, "tokenizer")
            .or_else(|| Some(dir.join("tokens.txt").to_string_lossy().to_string()))
    };
    let mut cfg = OfflineRecognizerConfig::default();
    cfg.model_config.qwen3_asr = sherpa_onnx::OfflineQwen3ASRModelConfig {
        conv_frontend: Some(conv),
        encoder: Some(encoder),
        decoder: Some(decoder),
        tokenizer,
        ..Default::default()
    };
    Some(cfg)
}

fn main() {
    let out = out_dir();
    std::fs::create_dir_all(&out).unwrap();
    let clip_dir = out.join("clips");
    let clips = generate_clips(&clip_dir);
    if clips.is_empty() {
        eprintln!("no clips generated (Kokoro and say both unavailable)");
        return;
    }
    eprintln!("generated {} clips in {}", clips.len(), clip_dir.display());

    let models = app_support_models();
    let asr = out.clone();
    let mut results: Vec<EngineResult> = Vec::new();

    if let Some(r) = run_whisper("whisper-base.en", &models.join("ggml-base.en.bin"), &clips) {
        results.push(r);
    }
    if let Some(r) = run_whisper("whisper-tiny.en", &models.join("ggml-tiny.en.bin"), &clips) {
        results.push(r);
    }
    let parakeet_dir = asr.join("sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8");
    if let Some(cfg) = parakeet_config(&parakeet_dir) {
        if let Some(r) = run_sherpa("parakeet-tdt-0.6b-v3", cfg, &clips) {
            results.push(r);
        }
    } else {
        eprintln!("skip parakeet: model files absent at {}", parakeet_dir.display());
    }
    let qwen_dir = asr.join("sherpa-onnx-qwen3-asr-0.6B-int8-2026-03-25");
    if let Some(cfg) = qwen3_config(&qwen_dir) {
        if let Some(r) = run_sherpa("qwen3-asr-0.6B", cfg, &clips) {
            results.push(r);
        }
    } else {
        eprintln!("skip qwen3: model files absent at {}", qwen_dir.display());
    }

    let summary = out.join("asr-summary.tsv");
    use std::io::Write;
    let mut f = std::fs::File::create(&summary).unwrap();
    writeln!(f, "engine\tn\tWER\tp50_ms\tp95_ms\tRSS_KB").unwrap();
    println!("\n{:<22} {:>3} {:>7} {:>9} {:>9} {:>10}", "engine", "n", "WER", "p50_ms", "p95_ms", "RSS_KB");
    for r in &results {
        writeln!(
            f,
            "{}\t{}\t{:.4}\t{:.0}\t{:.0}\t{}",
            r.name, r.n, r.wer, r.p50, r.p95, r.rss_kb
        )
        .unwrap();
        println!(
            "{:<22} {:>3} {:>7.3} {:>9.0} {:>9.0} {:>10}",
            r.name, r.n, r.wer, r.p50, r.p95, r.rss_kb
        );
    }
    eprintln!("wrote {}", summary.display());
}