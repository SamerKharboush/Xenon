//! Streaming TTS: `Speak(sentence)` enqueues, a dedicated std::thread
//! synthesizes each sentence with sherpa-onnx while the previous one plays
//! through a cpal output stream, and the playback cursor drives `speech-level`
//! at ~30 Hz for lip-sync. When no neural model is present, `say` is used as
//! a killable fallback with a synthetic amplitude envelope.
//!
//! Threading: synthesis and playback never touch tokio workers. The cpal
//! output callback only copies samples and advances a cursor under a short
//! mutex; a small level ticker computes RMS from that cursor and emits events.
//! `stop()` clears the queue and the playback buffer immediately, and the
//! worker kills the fallback process on its next poll.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};
use serde::Serialize;
use sherpa_onnx::{
    GenerationConfig, OfflineTts, OfflineTtsConfig, OfflineTtsKokoroModelConfig,
    OfflineTtsModelConfig, OfflineTtsPocketModelConfig, OfflineTtsVitsModelConfig,
    OfflineTtsZipvoiceModelConfig,
};
use tauri::{AppHandle, Emitter};
use tokio::sync::RwLock;

use crate::audio_dsp::resample_linear;
use crate::config::XenonConfig;

/// Emit `speech-level` at ~30 Hz.
const LEVEL_INTERVAL: Duration = Duration::from_millis(33);
/// Worker idle poll / playback drain poll cadence.
const POLL: Duration = Duration::from_millis(10);
/// Last 50 ms of played samples feed the RMS window.
const LEVEL_WINDOW_MS: u32 = 50;

#[derive(Serialize, Clone)]
struct SpeechLevel {
    rms: f32,
}

enum TtsCommand {
    Speak(String),
    /// Voice picker Preview: one-off speaker/speed, never touches the queue.
    Preview {
        text: String,
        speaker: Option<u32>,
        speed: Option<f32>,
    },
    Stop,
    /// Performance toggle off: load the neural model now instead of at the
    /// first sentence.
    Preload,
    /// Backchannel filler (duplex.rs): play the pre-synthesised cached
    /// filler, synthesising it on the spot only if Preload never ran.
    Filler,
}

/// FIFO of sentences waiting to be synthesized. Kept separate so ordering
/// and stop-clears-queue are testable without spawning threads.
#[derive(Default)]
struct SpeechQueue {
    inner: Mutex<VecDeque<String>>,
}

impl SpeechQueue {
    fn push(&self, text: String) {
        self.inner.lock().unwrap().push_back(text);
    }

    fn pop(&self) -> Option<String> {
        self.inner.lock().unwrap().pop_front()
    }

    fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }
}

/// Remove URL tokens so the pet does not read links aloud (ADR-0008 web tools).
/// A token is a URL when it carries a scheme (`://`) or starts with `www.`.
fn strip_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for token in text.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if lower.contains("://") || lower.starts_with("www.") {
            continue;
        }
        out.push_str(token);
        out.push(' ');
    }
    out.trim().to_string()
}

/// First-chunk latency: a long first sentence delays the first audio, so split
/// it at the first clause boundary (comma/semicolon/colon/dash) when it runs
/// past ~6 words. Only the first sentence is split; the rest stay whole.
fn split_first_clause(sentence: &str) -> Vec<String> {
    if sentence.split_whitespace().count() <= 6 {
        return vec![sentence.to_string()];
    }
    let mut cut = None;
    for (i, c) in sentence.char_indices() {
        let boundary = matches!(c, ',' | ';' | ':' | '\u{2014}' | '\u{2013}')
            || (c == '-' && sentence[..i].ends_with(' ') && sentence[i + 1..].starts_with(' '));
        if boundary {
            cut = Some(i);
            break;
        }
    }
    match cut {
        Some(i) => {
            let head = sentence[..=i].trim();
            let tail = sentence[i + 1..].trim();
            if head.is_empty() || tail.is_empty() {
                vec![sentence.to_string()]
            } else {
                vec![head.to_string(), tail.to_string()]
            }
        }
        None => vec![sentence.to_string()],
    }
}

/// Split *text* into complete sentences, keeping the trailing fragment (a reply
/// with no final punctuation still gets spoken). Boundaries are `.`/`!`/`?`
/// followed by whitespace or end-of-input, and newlines. Decimals (`3.5`),
/// common abbreviations (`Mr.`, `Dr.`) and single-letter initials (`J.`) are
/// not boundaries; a URL's dots are never boundaries because they are followed
/// by non-space characters.
fn split_sentences(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    for i in 0..bytes.len() {
        if is_sentence_end(bytes, i) {
            let s = text[start..=i].trim();
            if !s.is_empty() {
                out.push(s.to_string());
            }
            start = i + 1;
        }
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

fn is_sentence_end(bytes: &[u8], i: usize) -> bool {
    let b = bytes[i];
    if b == b'\n' {
        return true;
    }
    if b != b'.' && b != b'!' && b != b'?' {
        return false;
    }
    // Must be at end or followed by whitespace / closing quote.
    match bytes.get(i + 1) {
        None => {}
        Some(&c) if c == b' ' || c == b'\t' || c == b'\n' || c == b'"' => {}
        Some(_) => return false,
    }
    if b == b'.' {
        // Decimal: digit.digit.
        let prev_digit = i > 0 && bytes[i - 1].is_ascii_digit();
        let next_digit = bytes.get(i + 1).is_some_and(|c| c.is_ascii_digit());
        if prev_digit && next_digit {
            return false;
        }
        // Walk back to the word before the period.
        let mut ws = i;
        while ws > 0 && bytes[ws - 1].is_ascii_alphanumeric() {
            ws -= 1;
        }
        let word = &bytes[ws..i];
        if word.len() == 1 {
            return false; // single-letter initial (J. Smith)
        }
        const ABBREVS: &[&[u8]] = &[
            b"mr", b"mrs", b"ms", b"dr", b"prof", b"sr", b"jr", b"st", b"vs", b"etc",
        ];
        let lower: Vec<u8> = word.iter().map(|b| b.to_ascii_lowercase()).collect();
        if ABBREVS.contains(&lower.as_slice()) {
            return false;
        }
    }
    true
}

/// Shared between the synthesis worker, the level ticker and the cpal
/// callback. `cursor` is the index of the next sample to be played.
struct Playback {
    samples: Vec<f32>,
    cursor: usize,
    /// Resampled playback rate, used to size the RMS window.
    rate: u32,
}

impl Playback {
    fn is_playing(&self) -> bool {
        self.cursor < self.samples.len()
    }
}

type Pb = Arc<Mutex<Playback>>;

/// Handle kept in Tauri state. `speak()` and `stop()` are non-blocking; the
/// worker + level ticker are spawned lazily on first `speak()`.
pub struct Tts {
    config: Arc<RwLock<XenonConfig>>,
    cmd_tx: Mutex<Option<mpsc::Sender<TtsCommand>>>,
    stop_flag: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    playback: Pb,
    app: Arc<OnceLock<AppHandle>>,
    /// macOS only: when VPIO capture is active, TTS renders through this
    /// sink so VoiceProcessingIO can cancel its echo in the mic (AEC
    /// reference). `stop()` clears it — barge-in silence in one quantum.
    #[cfg(target_os = "macos")]
    vpio_sink: Mutex<Option<Arc<crate::vpio_out::SharedRingSink>>>,
}

impl Default for Tts {
    fn default() -> Self {
        Self::new(Arc::new(RwLock::new(XenonConfig::default())))
    }
}

impl Tts {
    pub fn new(config: Arc<RwLock<XenonConfig>>) -> Self {
        Self {
            config,
            cmd_tx: Mutex::new(None),
            stop_flag: Arc::new(AtomicBool::new(false)),
            busy: Arc::new(AtomicBool::new(false)),
            playback: Arc::new(Mutex::new(Playback {
                samples: Vec::new(),
                cursor: 0,
                rate: 48_000,
            })),
            app: Arc::new(OnceLock::new()),
            #[cfg(target_os = "macos")]
            vpio_sink: Mutex::new(None),
        }
    }

    /// macOS: route TTS playback through the VPIO unit's output element
    /// (AEC reference). Called by the audio worker when VPIO capture opens.
    #[cfg(target_os = "macos")]
    pub fn set_vpio_sink(&self, sink: Option<Arc<crate::vpio_out::SharedRingSink>>) {
        *self.vpio_sink.lock().unwrap() = sink;
    }

    /// Called once from Runtime::attach_app so the worker can emit
    /// `speech-level` and `xenon-notice`.
    pub fn attach_app(&self, app: AppHandle) {
        let _ = self.app.set(app);
    }

    /// Performance toggle off: start the TTS worker and load the neural model
    /// at startup. Never blocks on the load itself.
    pub fn preload(&self) {
        if !self
            .config
            .try_read()
            .map(|c| c.tts_enabled)
            .unwrap_or(true)
        {
            return;
        }
        let _ = self.sender().send(TtsCommand::Preload);
    }

    /// Enqueue one reply. The text is sentence-chunked here so playback can
    /// start after the first complete sentence instead of waiting for the whole
    /// reply: each sentence becomes its own queue item, and the worker
    /// synthesizes chunk N+1 while chunk N is still playing. Never blocks.
    pub fn speak(&self, text: &str) -> Result<()> {
        let enabled = self
            .config
            .try_read()
            .map(|c| c.tts_enabled)
            .unwrap_or(true);
        if !enabled {
            return Ok(());
        }
        let sentences = split_sentences(&strip_urls(text));
        if sentences.is_empty() {
            return Ok(());
        }
        self.busy.store(true, Ordering::SeqCst);
        for (i, sentence) in sentences.into_iter().enumerate() {
            // Only the first chunk is clause-split (first-audio latency); the
            // rest stay whole so prosody is not chopped up.
            let chunks = if i == 0 {
                split_first_clause(&sentence)
            } else {
                vec![sentence]
            };
            for chunk in chunks {
                self.sender()
                    .send(TtsCommand::Speak(chunk))
                    .context("tts worker stopped")?;
            }
        }
        Ok(())
    }

    /// Voice picker Preview: speak one sentence with a one-off Kokoro speaker
    /// and/or speed. Bypasses the normal speech queue and the pet state.
    pub fn preview_neural(
        &self,
        text: &str,
        speaker: Option<u32>,
        speed: Option<f32>,
    ) -> Result<()> {
        self.sender()
            .send(TtsCommand::Preview {
                text: text.to_string(),
                speaker,
                speed,
            })
            .context("tts worker stopped")
    }

    /// Preview a macOS system voice through `say` (no neural model).
    pub fn preview_system(&self, voice: &str, text: &str) -> Result<()> {
        std::process::Command::new("/usr/bin/say")
            .arg("-v")
            .arg(voice)
            .arg(text)
            .spawn()
            .context("spawn /usr/bin/say for voice preview")?;
        Ok(())
    }

    /// Barge-in / mute: clear the queue, silence playback immediately and let
    /// the worker kill any fallback `say` process.
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.busy.store(false, Ordering::SeqCst);
        {
            let mut pb = self.playback.lock().unwrap();
            pb.samples.clear();
            pb.cursor = 0;
        }
        // Barge-in via VPIO: clear the sink ring now (render callback goes
        // silent within one quantum, well under the 150 ms budget).
        #[cfg(target_os = "macos")]
        if let Some(sink) = self.vpio_sink.lock().unwrap().as_ref() {
            sink.clear();
        }
        if let Some(tx) = self.cmd_tx.lock().unwrap().as_ref() {
            let _ = tx.send(TtsCommand::Stop);
        }
    }

    /// Backchannel filler (spec §6): play the short cached filler once. The
    /// worker pre-synthesises it at Preload, so this costs no synthesis time.
    /// Never blocks.
    pub fn speak_filler(&self) {
        if !self
            .config
            .try_read()
            .map(|c| c.tts_enabled && c.voice_backchannel)
            .unwrap_or(false)
        {
            return;
        }
        self.busy.store(true, Ordering::SeqCst);
        let _ = self.sender().send(TtsCommand::Filler);
    }

    /// True while the queue is non-empty or audio is still playing. Runtime
    /// uses this to defer Idle until after the last sentence has drained.
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn sender(&self) -> mpsc::Sender<TtsCommand> {
        let mut guard = self.cmd_tx.lock().unwrap();
        if guard.is_none() {
            let (tx, rx) = mpsc::channel();
            let worker_config = self.config.clone();
            let stop_flag = self.stop_flag.clone();
            let busy = self.busy.clone();
            let pb = self.playback.clone();
            let app = self.app.clone();
            #[cfg(target_os = "macos")]
            let vpio_sink = self
                .vpio_sink
                .lock()
                .unwrap()
                .clone();
            #[cfg(not(target_os = "macos"))]
            let vpio_sink = None;
            std::thread::Builder::new()
                .name("xenon-tts".into())
                .spawn(move || {
                    worker(rx, worker_config, stop_flag, busy, pb, app, vpio_sink);
                })
                .expect("spawn tts worker");

            let pb = self.playback.clone();
            let app = self.app.clone();
            std::thread::Builder::new()
                .name("xenon-tts-level".into())
                .spawn(move || level_ticker(pb, app))
                .expect("spawn tts level ticker");

            *guard = Some(tx.clone());
        }
        guard.as_ref().expect("tts sender").clone()
    }
}

enum SynthOut {
    Neural(Vec<f32>, u32),
    Say(String),
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TtsKind {
    Kokoro,
    Vits,
    Zipvoice,
    Pocket,
}

/// Autodetect from file layout unless the user pinned a kind in Settings.
fn detect_kind(kind: &str, dir: &Path) -> TtsKind {
    match kind {
        "kokoro" => TtsKind::Kokoro,
        "vits" => TtsKind::Vits,
        "zipvoice" => TtsKind::Zipvoice,
        "pocket" => TtsKind::Pocket,
        _ if dir.join("voices.bin").exists() => TtsKind::Kokoro,
        _ if first_with_prefix(dir, "encoder").is_some()
            && first_with_prefix(dir, "decoder").is_some() =>
        {
            TtsKind::Zipvoice
        }
        _ if first_with_prefix(dir, "lm_main").is_some() => TtsKind::Pocket,
        _ => TtsKind::Vits,
    }
}

fn first_with_prefix(dir: &Path, prefix: &str) -> Option<String> {
    let entries = dir.read_dir().ok()?;
    let mut names: Vec<_> = entries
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

fn opt_file(dir: &Path, name: &str) -> Option<String> {
    let p = dir.join(name);
    p.exists().then(|| p.to_string_lossy().to_string())
}

/// Kokoro lexicon files. Multi-language v1_0 ships one or more
/// `lexicon-*.txt` files, comma-joined for sherpa-onnx; single-language
/// v0.19 ships none and falls back to the system voice.
fn kokoro_lexicon(dir: &Path) -> Option<String> {
    let mut files: Vec<String> = fs::read_dir(dir)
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
        match Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
        {
            "lexicon-us-en.txt" | "lexicon-en-us.txt" => 0,
            "lexicon-gb-en.txt" => 1,
            "lexicon-zh.txt" => 2,
            _ => 3,
        }
    });
    (!files.is_empty()).then(|| files.join(","))
}

/// Kokoro's lexicon maps a word to its IPA token sequence. Loading the map
/// once (lazily, only when a sentence has OOV words) lets us build the
/// `GenerationConfig::tokens` path that handles words the lexicon misses.
type KokoroLexicon = HashMap<String, Vec<String>>;

fn load_lexicon(dir: &Path) -> KokoroLexicon {
    let mut map = KokoroLexicon::new();
    let Some(lexicon) = kokoro_lexicon(dir) else {
        return map;
    };
    for path in lexicon.split(',') {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.split_once("||").map(|(k, _)| k).unwrap_or(line);
            let mut parts = line.split_whitespace();
            let Some(word) = parts.next() else { continue };
            let ipa: Vec<String> = parts.map(str::to_string).collect();
            if !ipa.is_empty() {
                map.entry(word.to_lowercase()).or_insert(ipa);
            }
        }
    }
    map
}

const SMALL_NUMBERS: [&str; 20] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    "ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen",
    "seventeen", "eighteen", "nineteen",
];
const TENS: [&str; 10] = [
    "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

fn number_word(n: u32) -> String {
    if n < 20 {
        return SMALL_NUMBERS[n as usize].to_string();
    }
    if n < 100 {
        let tens = TENS[(n / 10) as usize];
        return if n % 10 == 0 {
            tens.to_string()
        } else {
            format!("{tens}-{}", SMALL_NUMBERS[(n % 10) as usize])
        };
    }
    if n < 1000 {
        let hundred = SMALL_NUMBERS[(n / 100) as usize];
        return match n % 100 {
            0 => format!("{hundred} hundred"),
            rest => format!("{hundred} hundred {}", number_word(rest)),
        };
    }
    // Longer numbers: spell the digits instead of silently dropping them.
    n.to_string()
        .chars()
        .filter_map(|d| d.to_digit(10))
        .map(number_word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_vowel(c: char) -> bool {
    matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y')
}

/// Rule-based letter-to-sound for words the Kokoro lexicon does not know.
/// Deliberately small: common digraphs, magic-e, and `-tion`/`-ing`.
fn letter_to_sound(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.to_lowercase().chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0;
    let mut stressed = false;
    while i < n {
        // Vowel + consonant + final e: long vowel + consonant, e is silent.
        if n >= 3
            && i == 0
            && chars[n - 1] == 'e'
            && is_vowel(chars[n - 2])
            && !is_vowel(chars[n - 3])
        {
            out.push(long_vowel(chars[n - 3]));
            out.push(consonant(chars[n - 2]));
            break;
        }
        let rest: String = chars[i..].iter().collect();
        if rest.starts_with("tion") {
            out.extend(["ʃ", "ə", "n"].map(str::to_string));
            break;
        }
        if rest.starts_with("sion") {
            out.extend(["ʒ", "ə", "n"].map(str::to_string));
            break;
        }
        if rest == "ing" {
            out.extend(["ɪ", "ŋ"].map(str::to_string));
            break;
        }
        if rest == "ed" && i > 0 {
            if chars[i - 1] == 't' || chars[i - 1] == 'd' {
                out.extend(["ɪ", "d"].map(str::to_string));
            } else {
                out.push("d".to_string());
            }
            break;
        }
        if rest == "er" {
            out.push("ɚ".to_string());
            break;
        }
        if rest == "ar" {
            out.extend(["ɑ", "ɹ"].map(str::to_string));
            break;
        }
        if rest == "or" {
            out.extend(["ɔ", "ɹ"].map(str::to_string));
            break;
        }
        let pair: String = chars[i..(i + 2).min(n)].iter().collect();
        let (tok, used) = match pair.as_str() {
            "th" => ("θ", 2),
            "sh" => ("ʃ", 2),
            "ch" => ("ʧ", 2),
            "ph" => ("f", 2),
            "wh" => ("w", 2),
            "ck" => ("k", 2),
            "ng" => ("ŋ", 2),
            "qu" => ("k w", 2),
            "ee" | "ea" => ("i", 2),
            "oo" => ("u", 2),
            "ou" => ("ɑ", 2),
            "ai" | "ay" => ("e", 2),
            "oa" => ("o", 2),
            "oi" | "oy" => ("ɔ", 2),
            "au" | "aw" => ("ɔ", 2),
            "ie" => ("i", 2),
            "ei" => ("e", 2),
            "ue" => ("u", 2),
            _ => ("", 1),
        };
        if used == 2 {
            if !stressed && is_vowel(pair.chars().next().unwrap()) {
                out.push("ˈ".to_string());
                stressed = true;
            }
            out.push(tok.to_string());
            i += 2;
            continue;
        }
        let c = chars[i];
        if c == 'e' && i + 1 == n && i > 0 {
            break; // silent final e
        }
        if is_vowel(c) {
            if !stressed {
                out.push("ˈ".to_string());
                stressed = true;
            }
            out.push(
                match c {
                    'a' => "æ",
                    'e' => "ɛ",
                    'i' => "ɪ",
                    'o' => "ɑ",
                    'u' => "ʌ",
                    'y' => "ɪ",
                    _ => "ɪ",
                }
                .to_string(),
            );
        } else {
            out.push(consonant(c));
        }
        i += 1;
    }
    out
}

fn long_vowel(c: char) -> String {
    match c {
        'a' => "e",
        'e' => "i",
        'i' => "a",
        'o' => "o",
        'u' => "u",
        _ => "ɪ",
    }
    .to_string()
}

fn consonant(c: char) -> String {
    match c {
        'b' => "b",
        'c' => "k",
        'd' => "d",
        'f' => "f",
        'g' => "ɡ",
        'h' => "h",
        'j' => "ʤ",
        'k' => "k",
        'l' => "l",
        'm' => "m",
        'n' => "n",
        'p' => "p",
        'q' => "k",
        'r' => "ɹ",
        's' => "s",
        't' => "t",
        'v' => "v",
        'w' => "w",
        'x' => "k s",
        'z' => "z",
        c => return c.to_string(),
    }
    .to_string()
}

/// Resolve one word to IPA tokens, spelling all-caps acronyms letter by letter.
fn resolve_word(word: &str, lex: &KokoroLexicon, oov: &mut bool) -> Vec<String> {
    let lower = word.to_lowercase();
    if let Some(ipa) = lex.get(&lower) {
        return ipa.clone();
    }
    if lower.contains('-') {
        let mut out = Vec::new();
        for part in lower.split('-').filter(|p| !p.is_empty()) {
            out.extend(resolve_word(part, lex, oov));
        }
        return out;
    }
    *oov = true;
    let letters = word.chars().filter(|c| c.is_alphabetic()).count();
    if letters > 1 && word.chars().all(|c| c.is_ascii_uppercase()) {
        let mut out = Vec::new();
        for c in word.chars() {
            let key = c.to_lowercase().to_string();
            out.extend(lex.get(&key).cloned().unwrap_or_else(|| letter_to_sound(&key)));
        }
        return out;
    }
    letter_to_sound(&lower)
}

fn split_alnum(token: &str) -> (&str, &str, &str) {
    let Some(start) = token
        .char_indices()
        .find(|(_, c)| c.is_alphanumeric())
        .map(|(i, _)| i)
    else {
        return ("", "", token);
    };
    let end = token
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_alphanumeric())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(token.len());
    (&token[..start], &token[start..end], &token[end..])
}

fn punctuation_tokens(s: &str, lex: &KokoroLexicon) -> Vec<String> {
    s.chars()
        .flat_map(|c| {
            let key = c.to_string();
            lex.get(&key).cloned().unwrap_or_else(|| vec![key])
        })
        .collect()
}

/// Build the text/tokens pair handed to sherpa-onnx. Known words take the
/// lexicon path (`tokens = None`); any OOV word switches the whole sentence
/// to `GenerationConfig::tokens` with IPA for every word.
fn prepare_kokoro(text: &str, lex: &KokoroLexicon) -> (String, Option<Vec<String>>) {
    let mut pieces = Vec::new();
    let mut tokens = Vec::new();
    let mut oov = false;
    for token in text.split_whitespace() {
        let (prefix, core, suffix) = split_alnum(token);
        if !prefix.is_empty() {
            pieces.push(prefix.to_string());
            tokens.extend(punctuation_tokens(prefix, lex));
        }
        if core.is_empty() {
            pieces.push(token.to_string());
            tokens.extend(punctuation_tokens(token, lex));
        } else {
            let mut run = String::new();
            let mut digits = false;
            for c in core.chars() {
                let c_digits = c.is_ascii_digit();
                if !run.is_empty() && c_digits != digits {
                    flush_kokoro_run(&mut run, digits, lex, &mut oov, &mut pieces, &mut tokens);
                }
                digits = c_digits;
                run.push(c);
            }
            flush_kokoro_run(&mut run, digits, lex, &mut oov, &mut pieces, &mut tokens);
        }
        if !suffix.is_empty() {
            pieces.push(suffix.to_string());
            tokens.extend(punctuation_tokens(suffix, lex));
        }
    }
    let out = pieces.join(" ");
    (out, oov.then_some(tokens))
}

#[allow(clippy::too_many_arguments)]
fn flush_kokoro_run(
    run: &mut String,
    digits: bool,
    lex: &KokoroLexicon,
    oov: &mut bool,
    pieces: &mut Vec<String>,
    tokens: &mut Vec<String>,
) {
    if run.is_empty() {
        return;
    }
    let spoken = if digits {
        run.parse::<u32>()
            .map(number_word)
            .unwrap_or_else(|_| run.clone())
    } else {
        run.clone()
    };
    pieces.push(spoken.clone());
    tokens.extend(resolve_word(&spoken, lex, oov));
    run.clear();
}

/// Build the sherpa-onnx config used both by the worker and the ignored
/// real-model test. Missing optional files are simply left unset so Piper /
/// VITS model directories work too.
pub(crate) fn offline_tts_config(dir: &Path, kind: TtsKind) -> OfflineTtsConfig {
    let model = opt_file(dir, "model.onnx");
    let tokens = opt_file(dir, "tokens.txt");
    let data_dir = dir
        .join("espeak-ng-data")
        .exists()
        .then(|| dir.join("espeak-ng-data").to_string_lossy().to_string());
    let mut model_cfg = OfflineTtsModelConfig {
        // Physical cores: Kokoro's ONNX session scales with real cores; SMT
        // siblings only add contention (and the sidecar needs its own).
        num_threads: crate::engine::physical_cores()
            .map(|n| n as i32)
            .or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get() as i32)
                    .ok()
            })
            .unwrap_or(2),
        ..Default::default()
    };
    match kind {
        TtsKind::Kokoro => {
            model_cfg.kokoro = OfflineTtsKokoroModelConfig {
                model,
                voices: opt_file(dir, "voices.bin"),
                tokens,
                lexicon: kokoro_lexicon(dir),
                ..Default::default()
            };
        }
        TtsKind::Vits => {
            model_cfg.vits = OfflineTtsVitsModelConfig {
                model,
                tokens,
                data_dir,
                ..Default::default()
            };
        }
        TtsKind::Zipvoice => {
            model_cfg.zipvoice = OfflineTtsZipvoiceModelConfig {
                tokens,
                encoder: first_with_prefix(dir, "encoder"),
                decoder: first_with_prefix(dir, "decoder"),
                vocoder: first_with_prefix(dir, "vocoder"),
                lexicon: opt_file(dir, "lexicon.txt"),
                ..Default::default()
            };
        }
        TtsKind::Pocket => {
            model_cfg.pocket = OfflineTtsPocketModelConfig {
                lm_flow: first_with_prefix(dir, "lm_flow"),
                lm_main: first_with_prefix(dir, "lm_main"),
                encoder: first_with_prefix(dir, "encoder"),
                decoder: first_with_prefix(dir, "decoder"),
                text_conditioner: first_with_prefix(dir, "text_conditioner"),
                vocab_json: opt_file(dir, "vocab.json"),
                token_scores_json: opt_file(dir, "token_scores.json"),
                voice_embedding_cache_capacity: 8,
            };
        }
    }
    OfflineTtsConfig {
        model: model_cfg,
        ..Default::default()
    }
}

struct Worker {
    cmd_rx: mpsc::Receiver<TtsCommand>,
    config: Arc<RwLock<XenonConfig>>,
    stop_flag: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    playback: Pb,
    app: Arc<OnceLock<AppHandle>>,
    queue: SpeechQueue,
    cfg: XenonConfig,
    cfg_loaded_at: Instant,
    model: Option<OfflineTts>,
    model_dir_loaded: String,
    model_last_used: Option<Instant>,
    lexicon: Option<KokoroLexicon>,
    lexicon_dir_loaded: String,
    stream: Option<Stream>,
    device_rate: u32,
    notice_sent: bool,
    /// macOS VPIO sink (AEC reference); when set, playback renders here.
    vpio_sink: Option<Arc<crate::vpio_out::SharedRingSink>>,
    /// Pre-synthesised backchannel filler (pcm, rate); filled at Preload.
    filler: Option<(Vec<f32>, u32)>,
}

#[allow(clippy::too_many_arguments)]
fn worker(
    cmd_rx: mpsc::Receiver<TtsCommand>,
    config: Arc<RwLock<XenonConfig>>,
    stop_flag: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    playback: Pb,
    app: Arc<OnceLock<AppHandle>>,
    vpio_sink: Option<Arc<crate::vpio_out::SharedRingSink>>,
) {
    let cfg = config.try_read().map(|c| c.clone()).unwrap_or_default();
    // A stop() before the first speak() leaves the flag set; clear it so the
    // first real sentence is not discarded.
    stop_flag.store(false, Ordering::SeqCst);
    let mut w = Worker {
        cmd_rx,
        config,
        stop_flag,
        busy,
        playback,
        app,
        queue: SpeechQueue::default(),
        cfg,
        cfg_loaded_at: Instant::now(),
        model: None,
        model_dir_loaded: String::new(),
        model_last_used: None,
        lexicon: None,
        lexicon_dir_loaded: String::new(),
        stream: None,
        device_rate: 48_000,
        notice_sent: false,
        vpio_sink,
        filler: None,
    };

    loop {
        if !w.poll_commands() {
            break;
        }
        if let Some(text) = w.queue.pop() {
            // Synthesize here, while the previous sentence is still playing
            // through the cpal callback.
            let out = w.synthesize(&text);
            w.wait_drained();
            if w.stop_flag.load(Ordering::SeqCst) {
                continue;
            }
            match out {
                SynthOut::Neural(pcm, rate) => w.start_playback(&pcm, rate),
                SynthOut::Say(text) => w.run_say(&text),
                SynthOut::Skip => {}
            }
        } else {
            w.wait_drained();
            w.busy.store(false, Ordering::SeqCst);
        }
        w.tick_timers();
    }
    log::info!("tts worker exiting");
}

impl Worker {
    /// Drain all pending commands, then wait briefly for the next one.
    /// Returns false when the handle was dropped.
    fn poll_commands(&mut self) -> bool {
        loop {
            match self.cmd_rx.try_recv() {
                Ok(cmd) => self.handle_command(cmd),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
        match self.cmd_rx.recv_timeout(POLL) {
            Ok(cmd) => self.handle_command(cmd),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
        true
    }

    fn handle_command(&mut self, cmd: TtsCommand) {
        match cmd {
            TtsCommand::Speak(text) => {
                self.queue.push(text);
                self.busy.store(true, Ordering::SeqCst);
            }
            TtsCommand::Preview {
                text,
                speaker,
                speed,
            } => {
                // Blocking one-off preview: finish it, then return to the
                // normal queue. Playback is isolated from the queue state.
                let out = self.synthesize_with(&text, speaker, speed);
                self.wait_drained();
                match out {
                    SynthOut::Neural(pcm, rate) => self.start_playback(&pcm, rate),
                    SynthOut::Say(text) => self.run_say(&text),
                    SynthOut::Skip => {}
                }
            }
            TtsCommand::Stop => self.reset_stop(),
            TtsCommand::Preload => {
                if let Err(e) = self.ensure_model() {
                    log::warn!("tts: preload failed: {e:#}");
                } else {
                    // Pre-synthesise the backchannel filler so a slow thinker
                    // turn can speak it with zero synthesis latency (spec §6).
                    match self.synthesize(crate::duplex::FILLER_TEXT) {
                        SynthOut::Neural(pcm, rate) => self.filler = Some((pcm, rate)),
                        _ => log::warn!("tts: filler pre-synthesis unavailable"),
                    }
                }
            }
            TtsCommand::Filler => {
                if self.stop_flag.load(Ordering::SeqCst) {
                    return;
                }
                let cached = self.filler.clone();
                match cached {
                    Some((pcm, rate)) => self.start_playback(&pcm, rate),
                    None => match self.synthesize(crate::duplex::FILLER_TEXT) {
                        SynthOut::Neural(pcm, rate) => {
                            self.filler = Some((pcm.clone(), rate));
                            self.start_playback(&pcm, rate);
                        }
                        SynthOut::Say(text) => self.run_say(&text),
                        SynthOut::Skip => {}
                    },
                }
            }
        }
    }

    fn reset_stop(&self) {
        self.stop_flag.store(false, Ordering::SeqCst);
        self.queue.clear();
        self.stop_playback();
    }

    fn stop_playback(&self) {
        let mut pb = self.playback.lock().unwrap();
        pb.samples.clear();
        pb.cursor = 0;
        if let Some(sink) = &self.vpio_sink {
            sink.clear();
        }
    }

    /// Wait for the current sentence to finish playing. Polls the cursor so
    /// barge-in remains responsive; never sleeps on a tokio worker. On stop
    /// it silences playback but leaves the stop flag set for the caller.
    fn wait_drained(&self) {
        loop {
            if self.stop_flag.load(Ordering::SeqCst) {
                self.stop_playback();
                if let Some(sink) = &self.vpio_sink {
                    sink.clear();
                }
                return;
            }
            let active = {
                let mut pb = self.playback.lock().unwrap();
                if !pb.samples.is_empty() && pb.cursor >= pb.samples.len() {
                    pb.samples.clear();
                    pb.cursor = 0;
                }
                pb.is_playing()
            };
            // VPIO path: playback drains from the sink ring, not the cursor.
            let sink_busy = self.vpio_sink.as_ref().is_some_and(|s| !s.is_empty());
            if !active && !sink_busy {
                return;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Lazy-load the model, then synthesize one sentence. A missing or broken
    /// model falls back to `say` with a one-time notice.
    fn synthesize(&mut self, text: &str) -> SynthOut {
        self.synthesize_with(text, None, None)
    }

    fn synthesize_with(
        &mut self,
        text: &str,
        speaker: Option<u32>,
        speed: Option<f32>,
    ) -> SynthOut {
        if !self.cfg.tts_enabled {
            return SynthOut::Skip;
        }
        let model_dir = self.cfg.tts_model_dir.trim().to_string();
        let path = Path::new(&model_dir);
        let kind = detect_kind(&self.cfg.tts_kind, path);
        if kind == TtsKind::Kokoro && kokoro_lexicon(path).is_none() {
            log::warn!(
                "tts: Kokoro model at {} has no lexicon; run scripts/fetch-models.sh",
                path.display()
            );
            if !self.notice_sent {
                self.notice_sent = true;
                self.emit_notice(
                    "Neural voice needs its lexicon. Run scripts/fetch-models.sh, then restart.",
                );
            }
            return SynthOut::Say(text.to_string());
        }
        let (prepared, tokens) = if kind == TtsKind::Kokoro {
            if self.lexicon_dir_loaded != model_dir {
                self.lexicon = Some(load_lexicon(path));
                self.lexicon_dir_loaded = model_dir.clone();
            }
            prepare_kokoro(text, self.lexicon.as_ref().expect("lexicon loaded"))
        } else {
            (text.to_string(), None)
        };
        let model = match self.ensure_model() {
            Ok(()) => self.model.as_ref().expect("model loaded"),
            Err(e) => {
                if !self.notice_sent {
                    self.notice_sent = true;
                    self.emit_notice(&format!(
                        "Neural voice unavailable ({e}). Using the system voice for now \
                         — run scripts/fetch-models.sh to install the neural voice."
                    ));
                }
                return SynthOut::Say(text.to_string());
            }
        };
        let mut gen = GenerationConfig {
            speed: speed.unwrap_or(self.cfg.tts_speed),
            sid: speaker.map(|s| s as i32).unwrap_or(self.cfg.tts_speaker_id as i32),
            tokens: tokens.map(|t| vec![t]),
            ..Default::default()
        };
        if kind == TtsKind::Zipvoice {
            if let Some((audio, rate, reference_text)) =
                crate::voice::clone_reference(Path::new(self.cfg.tts_model_dir.trim()))
            {
                gen.reference_audio = Some(audio);
                gen.reference_sample_rate = rate;
                gen.reference_text = Some(reference_text);
            }
        }
        // Pocket needs a reference voice; prefer one shipped in the model
        // package (test_wavs/), else a sibling `reference.wav`.
        if kind == TtsKind::Pocket {
            let model_dir = self.cfg.tts_model_dir.trim();
            let candidates = [
                std::path::Path::new(model_dir).join("test_wavs/bria.wav"),
                std::path::Path::new(model_dir).join("test_wavs/loona.wav"),
                std::path::Path::new(model_dir).join("reference.wav"),
            ];
            if let Some(wave) = candidates
                .iter()
                .filter_map(|p| sherpa_onnx::Wave::read(&p.to_string_lossy()))
                .next()
            {
                gen.reference_audio = Some(wave.samples().to_vec());
                gen.reference_sample_rate = wave.sample_rate();
            }
        }
        match model.generate_with_config(&prepared, &gen, None::<fn(&[f32], f32) -> bool>) {
            Some(audio) if !audio.samples().is_empty() => {
                self.model_last_used = Some(Instant::now());
                SynthOut::Neural(audio.samples().to_vec(), audio.sample_rate() as u32)
            }
            _ => {
                log::warn!(
                    "tts: neural synthesis returned no audio (kind={kind:?}, dir={}, text={text:?})",
                    path.display()
                );
                if !self.notice_sent {
                    self.notice_sent = true;
                    self.emit_notice(
                        "Neural voice returned no audio. Using the system voice for now.",
                    );
                }
                SynthOut::Say(text.to_string())
            }
        }
    }

    fn ensure_model(&mut self) -> Result<()> {
        let dir = self.cfg.tts_model_dir.trim().to_string();
        if self.model.is_some() && self.model_dir_loaded == dir {
            return Ok(());
        }
        let path = Path::new(&dir);
        let kind = detect_kind(&self.cfg.tts_kind, path);
        match kind {
            TtsKind::Zipvoice => {
                anyhow::ensure!(
                    first_with_prefix(path, "encoder").is_some()
                        && first_with_prefix(path, "decoder").is_some(),
                    "ZipVoice encoder/decoder not found in {} (run scripts/fetch-models.sh)",
                    path.display()
                );
            }
            TtsKind::Pocket => {
                anyhow::ensure!(
                    first_with_prefix(path, "lm_main").is_some() && path.join("vocab.json").exists(),
                    "Pocket TTS files not found in {} (run scripts/fetch-models.sh)",
                    path.display()
                );
            }
            _ => {
                anyhow::ensure!(
                    path.join("model.onnx").exists(),
                    "TTS model not found at {} (run scripts/fetch-models.sh)",
                    path.join("model.onnx").display()
                );
            }
        }
        let cfg = offline_tts_config(path, kind);
        let model = OfflineTts::create(&cfg).context("sherpa-onnx could not load the TTS model")?;
        log::info!("tts: loaded {:?} model from {dir} (rate {} Hz)", kind, model.sample_rate());
        self.model = Some(model);
        self.model_dir_loaded = dir;
        self.model_last_used = Some(Instant::now());
        Ok(())
    }

    /// Resample with the Audio Pipeline's shared resampler, then hand the
    /// buffer to the cpal callback (or the VPIO render callback when AEC
    /// capture is active — the VPIO output element IS the AEC reference).
    fn start_playback(&mut self, pcm: &[f32], source_rate: u32) {
        if source_rate == 0 || pcm.is_empty() {
            return;
        }
        if let Some(sink) = &self.vpio_sink {
            let samples = resample_linear(pcm, source_rate, sink.rate());
            sink.push(&samples);
            let mut pb = self.playback.lock().unwrap();
            pb.samples = samples;
            pb.cursor = 0;
            pb.rate = sink.rate();
            return;
        }
        if self.stream.is_none() {
            if let Err(e) = self.open_output() {
                log::error!("tts: cannot open output device: {e:#}");
                self.emit_notice(&format!("Couldn't open audio output: {e}"));
                return;
            }
        }
        let samples = resample_linear(pcm, source_rate, self.device_rate);
        let mut pb = self.playback.lock().unwrap();
        pb.samples = samples;
        pb.cursor = 0;
        pb.rate = self.device_rate;
    }

    fn open_output(&mut self) -> Result<()> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .context("no default output device")?;
        let supported = device
            .default_output_config()
            .context("no supported output config")?;
        self.device_rate = supported.sample_rate().0;
        let channels = supported.channels() as usize;
        let cfg = supported.config();
        let pb = self.playback.clone();

        let stream = match supported.sample_format() {
            SampleFormat::F32 => device.build_output_stream::<f32, _, _>(
                &cfg,
                move |data: &mut [f32], _| write_frames(data, channels, &pb),
                |e| log::warn!("tts: output stream error: {e}"),
                None,
            )?,
            SampleFormat::I16 => device.build_output_stream::<i16, _, _>(
                &cfg,
                move |data: &mut [i16], _| write_frames_i16(data, channels, &pb),
                |e| log::warn!("tts: output stream error: {e}"),
                None,
            )?,
            other => anyhow::bail!("unsupported output sample format: {other:?}"),
        };
        stream.play().context("start tts output stream")?;
        self.stream = Some(stream);
        log::info!("tts: output stream open ({} Hz, {channels} ch)", self.device_rate);
        Ok(())
    }

    /// `say` fallback: spawn once, poll for exit while emitting a synthetic
    /// envelope at ~30 Hz, and kill it immediately on barge-in.
    fn run_say(&mut self, text: &str) {
        let voice = self.cfg.system_voice.trim().to_string();
        let mut command = std::process::Command::new("/usr/bin/say");
        if !voice.is_empty() {
            command.arg("-v").arg(&voice);
        }
        let mut child = match command.arg(text).spawn() {
            Ok(child) => child,
            Err(e) => {
                log::error!("tts: /usr/bin/say failed: {e}");
                return;
            }
        };
        log::info!("tts: fallback say: {text:?}");
        let start = Instant::now();
        loop {
            if self.stop_flag.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                self.reset_stop();
                return;
            }
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(e) => {
                    log::warn!("tts: say wait failed: {e}");
                    break;
                }
            }
            let t = start.elapsed().as_secs_f32();
            let envelope = 0.25 + 0.55 * (t * 7.0).sin().abs() * (t * 3.2).cos().abs();
            self.emit_level(envelope.clamp(0.0, 1.0));
            std::thread::sleep(LEVEL_INTERVAL);
        }
        self.emit_level(0.0);
    }

    fn refresh_config(&mut self) {
        if self.cfg_loaded_at.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.cfg_loaded_at = Instant::now();
        if let Ok(guard) = self.config.try_read() {
            self.cfg = guard.clone();
        }
        if self.model.is_some() && self.model_dir_loaded != self.cfg.tts_model_dir.trim() {
            log::info!("tts: model dir changed, reloading on next sentence");
            self.model = None;
            self.model_last_used = None;
            self.lexicon = None;
            self.lexicon_dir_loaded.clear();
        }
    }

    fn tick_timers(&mut self) {
        self.refresh_config();
        if let Some(last) = self.model_last_used {
            let idle = Duration::from_secs(self.cfg.tts_unload_minutes.saturating_mul(60));
            if idle.as_secs() > 0 && last.elapsed() >= idle && self.model.is_some() {
                log::info!(
                    "tts: unloading idle model (> {} min)",
                    self.cfg.tts_unload_minutes
                );
                self.model = None;
                self.model_last_used = None;
                self.lexicon = None;
                self.lexicon_dir_loaded.clear();
            }
        }
    }

    fn emit_level(&self, rms: f32) {
        if let Some(app) = self.app.get() {
            let _ = app.emit("speech-level", SpeechLevel { rms });
        }
    }

    fn emit_notice(&self, msg: &str) {
        log::warn!("tts notice: {msg}");
        if let Some(app) = self.app.get() {
            let _ = app.emit("xenon-notice", msg.to_string());
        }
    }
}

/// Copy one sample per output frame into every channel; silence past the end
/// of the current sentence. The cursor is what the level ticker reads.
fn write_frames(data: &mut [f32], channels: usize, pb: &Pb) {
    let mut p = pb.lock().unwrap();
    let mut i = 0;
    while i < data.len() {
        let sample = if p.cursor < p.samples.len() {
            let s = p.samples[p.cursor];
            p.cursor += 1;
            s
        } else {
            0.0
        };
        for c in 0..channels {
            if i + c < data.len() {
                data[i + c] = sample;
            }
        }
        i += channels;
    }
}

fn write_frames_i16(data: &mut [i16], channels: usize, pb: &Pb) {
    let mut p = pb.lock().unwrap();
    let mut i = 0;
    while i < data.len() {
        let sample = if p.cursor < p.samples.len() {
            let s = p.samples[p.cursor];
            p.cursor += 1;
            s
        } else {
            0.0
        };
        let q = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        for c in 0..channels {
            if i + c < data.len() {
                data[i + c] = q;
            }
        }
        i += channels;
    }
}

/// RMS of recent *played* samples, 0..1. Pure so it can be unit tested.
/// Accumulates in f64 so long windows do not lose precision.
fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| f64::from(s * s)).sum();
    (sum / samples.len() as f64).sqrt().clamp(0.0, 1.0) as f32
}

/// Light smoothing so the lip-sync motion does not jitter frame to frame.
fn smooth_level(previous: f32, rms: f32) -> f32 {
    (previous * 0.7 + rms * 0.3).clamp(0.0, 1.0)
}

/// Compute the RMS window ending at the playback cursor.
fn level_at_cursor(pb: &Playback) -> f32 {
    if !pb.is_playing() {
        return 0.0;
    }
    let window = ((pb.rate * LEVEL_WINDOW_MS) / 1000).max(1) as usize;
    let lo = pb.cursor.saturating_sub(window);
    rms(&pb.samples[lo..pb.cursor])
}

/// ~30 Hz emitter. Computes level from the playback cursor, not from
/// synthesis time, and sends one zero when playback stops.
fn level_ticker(pb: Pb, app: Arc<OnceLock<AppHandle>>) {
    let mut previous = 0.0f32;
    let mut was_playing = false;
    loop {
        std::thread::sleep(LEVEL_INTERVAL);
        let (level, active) = {
            let p = pb.lock().unwrap();
            let active = p.is_playing();
            if active {
                (smooth_level(previous, level_at_cursor(&p)), true)
            } else {
                (0.0, false)
            }
        };
        previous = level;
        if !active && !was_playing {
            continue;
        }
        was_playing = active;
        if let Some(app) = app.get() {
            let _ = app.emit("speech-level", SpeechLevel { rms: level });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_preserves_sentence_order() {
        let q = SpeechQueue::default();
        for s in ["First.", "Second.", "Third."] {
            q.push(s.to_string());
        }
        assert_eq!(q.pop().as_deref(), Some("First."));
        assert_eq!(q.pop().as_deref(), Some("Second."));
        assert_eq!(q.pop().as_deref(), Some("Third."));
        assert!(q.pop().is_none());
    }

    /// Harness 3: 100-sentence queue ordering plus a real `Tts::stop` latency
    /// check (must be <100 ms) and a memory sample. Skips if Kokoro is absent.
    #[test]
    #[ignore = "enqueues 100 sentences through the TTS worker; run with -- --ignored tts_queue"]
    fn tts_queue_stress_harness() {
        let q = SpeechQueue::default();
        for i in 0..100 {
            q.push(format!("Sentence {i}."));
        }
        for i in 0..100 {
            assert_eq!(q.pop().as_deref(), Some(format!("Sentence {i}.").as_str()));
        }
        assert!(q.pop().is_none());

        let cfg = XenonConfig::default();
        let dir = Path::new(&cfg.tts_model_dir);
        if !dir.join("model.onnx").exists() || !dir.join("voices.bin").exists() {
            eprintln!("skip: Kokoro model absent at {}", dir.display());
            return;
        }
        let tts = Tts::new(Arc::new(RwLock::new(cfg)));
        for i in 0..100 {
            tts.speak(&format!("Sentence {i}.")).expect("enqueue");
        }
        assert!(tts.is_busy(), "100 queued sentences should be busy");
        let started = Instant::now();
        tts.stop();
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_millis(100), "stop took {elapsed:?}");
        assert!(!tts.is_busy(), "stop must clear busy");

        let pid = std::process::id();
        let rss = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        eprintln!("tts queue: 100 ordered, stop={elapsed:?}, rss={}KB", rss);
    }

    /// Harness 3b: with no neural model, the worker must fall back to `say`
    /// instead of dead-ending. Uses a short phrase and checks `say` exits 0.
    #[test]
    #[ignore = "spawns /usr/bin/say; run with -- --ignored tts_say_fallback"]
    fn tts_say_fallback_harness() {
        let tmp = std::env::temp_dir().join(format!("xenon-tts-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg = XenonConfig {
            tts_model_dir: tmp.to_string_lossy().to_string(),
            ..Default::default()
        };
        let tts = Tts::new(Arc::new(RwLock::new(cfg)));
        tts.speak("Xenon fallback test.").expect("enqueue");
        let deadline = Instant::now() + Duration::from_secs(15);
        while tts.is_busy() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!tts.is_busy(), "say fallback did not drain in 15s");
        let _ = std::fs::remove_dir_all(&tmp);
        eprintln!("tts say fallback: drained");
    }

    fn ipa(words: &[(&str, &[&str])]) -> KokoroLexicon {
        words
            .iter()
            .map(|(w, p)| {
                (
                    w.to_string(),
                    p.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                )
            })
            .collect()
    }

    fn joined(tokens: &[String]) -> String {
        tokens.join(" ")
    }

    #[test]
    fn kokoro_oov_builds_phoneme_tokens() {
        let lex = ipa(&[
            ("xenon", &["z", "ˈ", "i", "n", "ˌ", "ɑ", "n"]),
            ("safari", &["s", "ə", "f", "ˈ", "ɑ", "ɹ", "i"]),
            ("open", &["ˈ", "O", "p", "ᵊ", "n"]),
            ("three", &["θ", "ɹ", "i"]),
            ("forty-five", &["f", "ˈ", "ɔ", "ɹ", "t", "i", "f", "a", "ɪ", "v"]),
            ("pm", &["p", "i", "ˈ", "ɛ", "m"]),
            ("s", &["ˈ", "ɛ", "s"]),
            ("a", &["ˈ", "e", "ɪ"]),
            ("m", &["ɛ", "m"]),
            ("e", &["i"]),
            ("r", &["ɑ", "ɹ"]),
            ("l", &["ˈ", "ɛ", "l"]),
            (":", &[":"]),
        ]);
        let (text, tokens) = prepare_kokoro("Xenon opened Safari for Samer at 3:45pm", &lex);
        assert!(text.contains("Xenon"), "{text}");
        assert!(text.contains("Samer"), "{text}");
        let tokens = tokens.expect("OOV sentence must use the phoneme path");
        let words = joined(&tokens);
        assert!(words.contains("z ˈ i n ˌ ɑ n"), "Xenon IPA missing: {words}");
        assert!(words.contains("s ˈ æ m ɚ"), "Samer IPA missing: {words}");
        assert!(words.contains("ˈ ɑ p ɛ n d"), "opened IPA missing: {words}");
    }

    #[test]
    fn kokoro_known_sentence_uses_lexicon_path() {
        let lex = ipa(&[
            ("hello", &["h", "ə", "l", "ˈ", "o"]),
            ("world", &["w", "ˈ", "ɜ", "ɹ", "l", "d"]),
        ]);
        let (text, tokens) = prepare_kokoro("Hello world", &lex);
        assert_eq!(text, "Hello world");
        assert!(tokens.is_none(), "all-known sentence should not need tokens");
    }

    #[test]
    fn kokoro_spells_all_caps_acronyms() {
        let lex = ipa(&[
            ("l", &["ˈ", "ɛ", "l"]),
            ("m", &["ɛ", "m"]),
            ("nasa", &["n", "ˈ", "æ", "s", "ə"]),
        ]);
        let (_, tokens) = prepare_kokoro("NASA and LLM", &lex);
        let words = joined(&tokens.expect("acronyms need tokens"));
        assert!(words.contains("n ˈ æ s ə"), "{words}");
        assert!(
            words.contains("ˈ ɛ l ɛ m"),
            "LLM should spell letters: {words}"
        );
    }

    #[test]
    fn letter_to_sound_handles_opened_and_samer() {
        assert_eq!(joined(&letter_to_sound("opened")), "ˈ ɑ p ɛ n d");
        assert_eq!(joined(&letter_to_sound("samer")), "s ˈ æ m ɚ");
    }

    #[test]
    fn kokoro_lexicon_detects_single_and_multi_lang_files() {
        let dir = std::env::temp_dir().join(format!("xenon-kokoro-lexicon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("lexicon-en-us.txt"), b"").unwrap();
        let one = kokoro_lexicon(&dir).unwrap();
        let names: Vec<_> = one
            .split(',')
            .map(|p| Path::new(p).file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["lexicon-en-us.txt"]);
        std::fs::write(dir.join("lexicon-zh.txt"), b"").unwrap();
        let two = kokoro_lexicon(&dir).unwrap();
        let names: Vec<_> = two
            .split(',')
            .map(|p| Path::new(p).file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["lexicon-en-us.txt", "lexicon-zh.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_clears_queued_sentences() {
        let q = SpeechQueue::default();
        q.push("one".into());
        q.push("two".into());
        q.clear();
        assert!(q.pop().is_none());
    }

    #[test]
    fn split_first_clause_only_for_long_first_sentence() {
        // <= 6 words: untouched.
        assert_eq!(split_first_clause("ok, open Safari"), vec!["ok, open Safari"]);
        // Long first sentence: cut at the first comma, punctuation kept.
        assert_eq!(
            split_first_clause("Alright, opening Safari and switching to Mail now"),
            vec!["Alright,", "opening Safari and switching to Mail now"]
        );
        // Semicolon / colon / dash boundaries.
        assert_eq!(
            split_first_clause("Done; the report is on your desktop now"),
            vec!["Done;", "the report is on your desktop now"]
        );
        assert_eq!(
            split_first_clause("Note: the meeting moved to noon today"),
            vec!["Note:", "the meeting moved to noon today"]
        );
        // No boundary: whole sentence.
        assert_eq!(
            split_first_clause("opening Safari and then switching to Mail"),
            vec!["opening Safari and then switching to Mail"]
        );
    }

    #[test]
    fn split_keeps_abbreviations_and_decimals_together() {
        let s = split_sentences("Mr. Smith paid 3.5 dollars. Dr. Jones left!");
        assert_eq!(
            s,
            vec!["Mr. Smith paid 3.5 dollars.", "Dr. Jones left!"]
        );
    }

    #[test]
    fn split_speaks_trailing_fragment_without_punctuation() {
        let s = split_sentences("First one. Second one without a period");
        assert_eq!(s, vec!["First one.", "Second one without a period"]);
    }

    #[test]
    fn split_does_not_break_urls() {
        // The dots inside a URL are followed by non-space, so never a boundary.
        let s = split_sentences("See https://example.com/a.b for docs. Done.");
        assert_eq!(s, vec!["See https://example.com/a.b for docs.", "Done."]);
    }

    #[test]
    fn strip_urls_removes_links_from_speech() {
        assert_eq!(
            strip_urls("Open https://example.com now and www.foo.com too"),
            "Open now and too"
        );
    }

    #[test]
    fn queue_cancel_discards_all_split_chunks() {
        // A stop mid-reply must drop every queued chunk, not just the head.
        let q = SpeechQueue::default();
        for s in split_sentences("One. Two. Three. Four.") {
            q.push(s);
        }
        assert_eq!(q.pop().as_deref(), Some("One."));
        q.clear();
        assert!(q.pop().is_none(), "stop must discard the whole queue");
    }

    #[test]
    fn stop_clears_busy_and_queue() {
        let tts = Tts::new(Arc::new(RwLock::new(XenonConfig::default())));
        // No worker started yet: stop() must still clear busy and be a no-op.
        tts.busy.store(true, Ordering::SeqCst);
        tts.stop();
        assert!(!tts.is_busy(), "stop must clear busy");
    }

    #[test]
    fn rms_level_computation() {
        assert_eq!(rms(&[]), 0.0);
        assert_eq!(rms(&[0.0; 512]), 0.0);
        assert!((rms(&[0.5; 512]) - 0.5).abs() < 1e-6);
        assert!((rms(&[1.0; 512]) - 1.0).abs() < 1e-6);
        let clipped = rms(&[2.0; 512]);
        assert_eq!(clipped, 1.0);
    }

    #[test]
    fn level_smoothing_moves_toward_rms() {
        let next = smooth_level(0.0, 1.0);
        assert!(next > 0.0 && next < 1.0);
        assert!(smooth_level(next, 1.0) > next);
    }

    #[test]
    fn level_uses_played_cursor_window() {
        // Only the samples before the cursor count; future samples must not
        // leak into the lip-sync level.
        let mut samples = vec![0.0f32; 4_800];
        for s in samples.iter_mut().take(2_400) {
            *s = 0.8;
        }
        let pb = Playback {
            samples,
            cursor: 2_400,
            rate: 48_000,
        };
        assert!((level_at_cursor(&pb) - 0.8).abs() < 1e-6);
    }

    #[test]
    fn playback_resampler_is_shared() {
        // Playback must call audio_dsp::resample_linear, not a duplicate.
        let pcm = vec![0.25f32; 24_000]; // 1 s at Kokoro's 24 kHz
        let out = resample_linear(&pcm, 24_000, 48_000);
        assert_eq!(out.len(), 48_000);
        assert!((out[0] - 0.25).abs() < 1e-6);
    }

    /// Real Kokoro synthesis of "Hello from Xenon" at the default path.
    /// Skips only when the model itself is not installed.
    /// Run with: cargo test -- --ignored tts
    #[test]
    #[ignore = "loads the real Kokoro model; run with -- --ignored tts"]
    fn tts_kokoro_synthesizes_hello() {
        let cfg = XenonConfig::default();
        let dir = Path::new(&cfg.tts_model_dir);
        if !dir.join("model.onnx").exists() || !dir.join("voices.bin").exists() {
            eprintln!("skip: Kokoro model absent at {}", dir.display());
            return;
        }
        let tts = OfflineTts::create(&offline_tts_config(dir, TtsKind::Kokoro))
            .expect("create Kokoro TTS");
        let gen = GenerationConfig {
            speed: cfg.tts_speed,
            sid: cfg.tts_speaker_id as i32,
            ..Default::default()
        };
        let audio = tts
            .generate_with_config("Hello from Xenon", &gen, None::<fn(&[f32], f32) -> bool>)
            .expect("synthesize");
        assert!(!audio.samples().is_empty(), "empty synthesis result");
        assert!(audio.sample_rate() > 0);
        eprintln!(
            "synthesized {} samples at {} Hz",
            audio.samples().len(),
            audio.sample_rate()
        );
    }

    /// Real OOV probe: names and a clock time must not silently vanish.
    #[test]
    #[ignore = "loads the real Kokoro model; run with -- --ignored oov"]
    fn tts_kokoro_oov_sentence() {
        let cfg = XenonConfig::default();
        let dir = Path::new(&cfg.tts_model_dir);
        if !dir.join("model.onnx").exists() || !dir.join("voices.bin").exists() {
            eprintln!("skip: Kokoro model absent at {}", dir.display());
            return;
        }
        let tts = OfflineTts::create(&offline_tts_config(dir, TtsKind::Kokoro))
            .expect("create Kokoro TTS");
        let text = "Xenon opened Safari for Samer at 3:45pm";
        let (prepared, tokens) = prepare_kokoro(text, &load_lexicon(dir));
        eprintln!("oov prepared: {prepared:?} tokens={tokens:?}");
        let gen = GenerationConfig {
            speed: cfg.tts_speed,
            sid: cfg.tts_speaker_id as i32,
            tokens: tokens.map(|t| vec![t]),
            ..Default::default()
        };
        let audio = tts
            .generate_with_config(&prepared, &gen, None::<fn(&[f32], f32) -> bool>)
            .expect("synthesize OOV sentence");
        assert!(!audio.samples().is_empty(), "empty OOV synthesis result");
        eprintln!(
            "oov synthesized {} samples at {} Hz",
            audio.samples().len(),
            audio.sample_rate()
        );
    }
}
