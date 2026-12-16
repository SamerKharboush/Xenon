//! AmphionLive-1.0 full-duplex protocol, delegate and persistent memory.
//!
//! The runtime pack itself is an optional Apple Silicon MLX server. Everything
//! in this module that can be checked without a model stays pure and tested:
//! wire events, PCM framing helpers, contract validation, result formatting,
//! delegate validation, serialization and memory edits.

// Contract/protocol helpers are intentionally kept complete for tests and embedders.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_channel::Sender;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::agent::Agent;
use crate::events::{AgentAction, PetState};
use crate::provider::Provider;

pub const FRAME_SAMPLES: usize = 1280;
pub const FRAME_DURATION_MS: u32 = 80;
pub const FRAME_MS: u32 = FRAME_DURATION_MS;
pub const INPUT_SAMPLE_RATE_HZ: u32 = 16_000;
pub const PCM16_BYTES_PER_SAMPLE: usize = 2;
pub const PCM16_SCALE: f32 = 32_768.0;
pub const RESULT_LIMIT_CHARS: usize = 4_000;
pub const RESULT_MIDDLE_OMITTED: &str = "...[middle omitted]...";

pub const PROGRESS_HEAD: &str = "progress";
pub const RESULT_DONE_HEAD: &str = "result done";
pub const RESULT_FAILED_EVENT: &str = "result failed";
pub const RESULT_STOPPED_EVENT: &str = "result stopped";
pub const RESULT_STOPPED: &str = RESULT_STOPPED_EVENT;
pub const EVENT_HEAD: &str =
    r"^(?:progress|result (?:done|failed|stopped)|\[USER TEXT #\d+ SUMMARY\])$";
pub const DONE_FALLBACK: &str = "Done.";

pub const DELEGATE_TOOL: &str = "delegate";
pub const MEMORY_TOOL: &str = "memory";
pub const PROTOCOL_DUPLEX_V5_1: &str = "duplex_v5_1";
pub const VOICE_SERENA: &str = "serena";
pub const WS_AMPHIONLIVE_PATH: &str = "/ws/amphionlive";

pub const AMPHION_RUNTIME_COMPONENT: &str = "amphion-rt";
pub const AMPHION_TALKER_COMPONENT: &str = "amphion-talker-qwen3tts";

/// Relative path of the pinned upstream commit recorded inside the runtime
/// pack by `scripts/build-amphion-runtime.sh` (the release tag is the pack
/// revision, never derived from this SHA).
pub const AMPHION_RUNTIME_UPSTREAM_REV: &str = "UPSTREAM_REV";

/// `python -m amphionlive_mlx.server` — the module the pack's own CPython runs.
pub const AMPHION_SERVER_MODULE: &str = "amphionlive_mlx.server";

// ------------------------------------------------------------ result shaping

pub fn squash_ws(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// Clip on Unicode scalar values, preserving both ends. `half` leaves room
/// for the marker + two newlines; output is at most [`RESULT_LIMIT_CHARS`].
pub fn clip_result(text: &str) -> String {
    let len = text.chars().count();
    if len <= RESULT_LIMIT_CHARS {
        return text.to_string();
    }
    let half = RESULT_LIMIT_CHARS / 2 - 20;
    let first: String = text.chars().take(half).collect();
    let mut tail_chars: Vec<char> = text.chars().rev().take(half).collect();
    tail_chars.reverse();
    let last: String = tail_chars.into_iter().collect();
    format!("{first}\n{RESULT_MIDDLE_OMITTED}\n{last}")
}

#[allow(non_snake_case)]
pub fn clipResult(text: &str) -> String {
    clip_result(text)
}

pub fn progress_event(text: &str) -> String {
    format!("{PROGRESS_HEAD}\n{text}")
}

pub fn result_done(text: &str) -> String {
    result_done_event(text)
}

pub fn result_done_event(text: &str) -> String {
    let body = if text.trim().is_empty() {
        DONE_FALLBACK
    } else {
        text
    };
    format!("{RESULT_DONE_HEAD}\n{}", clip_result(body))
}

#[allow(non_snake_case)]
pub fn resultDoneEvent(text: &str) -> String {
    result_done_event(text)
}

pub fn result_done_event_with_fallback(text: &str) -> String {
    result_done_event(text)
}

pub fn result_failed(details: &str) -> String {
    if details.trim().is_empty() {
        RESULT_FAILED_EVENT.to_string()
    } else {
        format!("{RESULT_FAILED_EVENT}\n{details}")
    }
}

pub const fn result_stopped() -> &'static str {
    RESULT_STOPPED_EVENT
}

pub fn event_head(line: &str) -> bool {
    // No regex dependency: implement the tiny `EVENT_HEAD` contract directly.
    if matches!(
        line,
        "progress" | "result done" | "result failed" | "result stopped"
    ) {
        return true;
    }
    let Some(rest) = line.strip_prefix("[USER TEXT #") else {
        return false;
    };
    let Some(rest) = rest.strip_suffix(" SUMMARY]") else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

// ------------------------------------------------------------------- events

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AmphionEvent {
    ReplyStarted,
    ReplyText {
        delta: String,
    },
    ToolCall {
        name: String,
        arguments: Value,
        text: String,
    },
    Yield {
        prob: f64,
    },
    ReplyDone {
        reason: String,
        text: String,
    },
    Stats {
        raw: Value,
    },
    Error {
        message: String,
    },
}

pub fn parse_event(raw: Value) -> Option<AmphionEvent> {
    let obj = raw.as_object()?;
    let kind = obj.get("type")?.as_str()?;
    match kind {
        "reply.started" => Some(AmphionEvent::ReplyStarted),
        "reply.text" => Some(AmphionEvent::ReplyText {
            delta: obj
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        "tool_call" => {
            let name = obj.get("name")?.as_str()?.to_string();
            // Invalid arguments are retained on the event only when they are a
            // valid object or JSON-string object. Tool dispatch revalidates.
            let arguments = obj.get("arguments").cloned().unwrap_or(Value::Null);
            let text = obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(AmphionEvent::ToolCall {
                name,
                arguments,
                text,
            })
        }
        "yield" => Some(AmphionEvent::Yield {
            prob: obj.get("prob").and_then(Value::as_f64).unwrap_or(0.0),
        }),
        "reply.done" => Some(AmphionEvent::ReplyDone {
            reason: obj
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            text: obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        "stats" => Some(AmphionEvent::Stats { raw }),
        "error" => Some(AmphionEvent::Error {
            message: obj
                .get("message")
                .or_else(|| obj.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("AmphionLive error")
                .to_string(),
        }),
        _ => None, // unknown events are ignored
    }
}

pub fn parse_arguments(value: &Value) -> Option<Value> {
    match value {
        Value::Object(_) => Some(value.clone()),
        Value::String(s) => {
            let parsed: Value = serde_json::from_str(s).ok()?;
            if parsed.is_object() {
                Some(parsed)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn arguments_object(value: &Value) -> Option<Map<String, Value>> {
    parse_arguments(value)?.as_object().cloned()
}

fn required_string<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)?.as_str()
}

// ------------------------------------------------------------------- delegate

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DelegateKind {
    Task,
    Interrupt,
    Cancel,
}

impl DelegateKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "task" => Some(Self::Task),
            "interrupt" => Some(Self::Interrupt),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateRequest {
    pub text: String,
    pub kind: DelegateKind,
}

pub fn parse_delegate(value: &Value) -> Option<DelegateRequest> {
    let args = arguments_object(value)?;
    // Built-in `additionalProperties=false`; contract overrides cannot loosen
    // Xenon's schema. Required `text` + `kind`, no unknown fields.
    if args.len() != 2 || !args.contains_key("text") || !args.contains_key("kind") {
        return None;
    }
    let text = required_string(&args, "text")?;
    if text.trim().is_empty() {
        return None;
    }
    let kind = DelegateKind::parse(required_string(&args, "kind")?)?;
    Some(DelegateRequest {
        text: text.to_string(),
        kind,
    })
}

pub fn has_escalation_provider(agent: &Agent) -> bool {
    agent
        .thinker_provider()
        .map(|p| p.has_providers())
        .unwrap_or(false)
}

async fn wait_abort(abort: Arc<AtomicBool>) {
    while !abort.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn send_progress(progress: &Sender<String>, text: &str) {
    let _ = progress.send(progress_event(text)).await;
}

/// Run one serialized inner `delegate` task on `Role::Thinker`.
///
/// Every inner `AgentAction::Speak` (including `make_plan`, terminal `done` /
/// `fail`, and ordinary streamed replies) becomes `progress\n...`. It is never
/// forwarded to Kokoro. Inner `PetState` / tool events stay inside this inner
/// agent; the outer Amphion session owns its pet state.
pub async fn run_delegate(
    agent: Arc<Agent>,
    abort: Arc<AtomicBool>,
    text: &str,
    progress: Sender<String>,
) -> String {
    let provider: Arc<dyn Provider> = match agent.thinker_provider() {
        Some(p) if p.has_providers() => p.clone(),
        _ => return result_failed("no escalation provider"),
    };

    let (inner_tx, inner_rx) = async_channel::unbounded::<AgentAction>();
    let progress_tx = progress.clone();
    let combined = async {
        let run_tx = inner_tx.clone();
        drop(inner_tx);
        let run = agent.run_utterance_with(&provider, text, run_tx);
        let collect = async {
            let mut spoken: Vec<String> = Vec::new();
            let mut saw_tool = false;
            let mut saw_progress = false;
            while let Ok(action) = inner_rx.recv().await {
                match action {
                    AgentAction::Speak(chunk) => {
                        if chunk.trim().is_empty() {
                            continue;
                        }
                        saw_progress = true;
                        spoken.push(chunk.clone());
                        send_progress(&progress_tx, &chunk).await;
                    }
                    AgentAction::ExecuteTool(_) | AgentAction::ToolResult(_) => saw_tool = true,
                    AgentAction::SetPetState(PetState::Thinking) => {}
                    AgentAction::SetPetState(_)
                    | AgentAction::Escalated { .. }
                    | AgentAction::TurnFinished => {}
                }
            }
            let _ = (saw_tool, saw_progress);
            spoken.join(" ")
        };
        let (run_result, collected) = futures_util::future::join(run, collect).await;
        (run_result, collected)
    };

    tokio::select! {
        biased;
        (run_result, collected) = combined => {
            if abort.load(Ordering::SeqCst) {
                RESULT_STOPPED_EVENT.to_string()
            } else {
                match run_result {
                    Ok(()) => result_done_event(&collected),
                    Err(e) => result_failed(&e.to_string()),
                }
            }
        }
        _ = wait_abort(abort.clone()) => RESULT_STOPPED_EVENT.to_string(),
    }
}

#[derive(Clone)]
pub struct DelegateManager {
    lock: Arc<tokio::sync::Mutex<()>>,
    abort: Arc<AtomicBool>,
}

impl Default for DelegateManager {
    fn default() -> Self {
        Self::new(Arc::new(AtomicBool::new(false)))
    }
}

impl DelegateManager {
    pub fn new(abort: Arc<AtomicBool>) -> Self {
        Self {
            lock: Arc::new(tokio::sync::Mutex::new(())),
            abort,
        }
    }

    pub fn abort_flag(&self) -> Arc<AtomicBool> {
        self.abort.clone()
    }

    pub async fn handle(
        &self,
        agent: Arc<Agent>,
        request: DelegateRequest,
        progress: Sender<String>,
    ) -> String {
        match request.kind {
            DelegateKind::Cancel => {
                self.abort.store(true, Ordering::SeqCst);
                // Serialized: a cancelled in-flight `run_delegate` has left
                // before this lock is acquired. No new task is started.
                let _guard = self.lock.lock().await;
                RESULT_STOPPED_EVENT.to_string()
            }
            DelegateKind::Interrupt => {
                self.abort.store(true, Ordering::SeqCst);
                let _guard = self.lock.lock().await;
                self.abort.store(false, Ordering::SeqCst);
                self.run_locked(agent, &request.text, progress).await
            }
            DelegateKind::Task => {
                let _guard = self.lock.lock().await;
                self.abort.store(false, Ordering::SeqCst);
                self.run_locked(agent, &request.text, progress).await
            }
        }
    }

    async fn run_locked(&self, agent: Arc<Agent>, text: &str, progress: Sender<String>) -> String {
        run_delegate(agent, self.abort.clone(), text, progress).await
    }
}

pub async fn handle_delegate_args(
    manager: &DelegateManager,
    agent: Arc<Agent>,
    args: &Value,
    progress: Sender<String>,
) -> String {
    match parse_delegate(args) {
        Some(req) => manager.handle(agent, req, progress).await,
        None => result_failed("invalid arguments"), // no execution
    }
}

// -------------------------------------------------------------------- memory

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryOp {
    Add,
    Remove,
}

impl MemoryOp {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "add" => Some(Self::Add),
            "remove" => Some(Self::Remove),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRequest {
    pub op: MemoryOp,
    pub text: String,
}

pub fn parse_memory(value: &Value) -> Option<MemoryRequest> {
    let args = arguments_object(value)?;
    // Built-in `additionalProperties=false`; require exactly `op` + `text`.
    if args.len() != 2 || !args.contains_key("op") || !args.contains_key("text") {
        return None;
    }
    let op = MemoryOp::parse(required_string(&args, "op")?)?;
    let text = required_string(&args, "text")?;
    if text.is_empty() {
        return None;
    }
    match op {
        MemoryOp::Add if squash_ws(text).is_empty() => None,
        _ => Some(MemoryRequest {
            op,
            text: text.to_string(),
        }),
    }
}

pub fn memory_add(memories: &mut Vec<String>, text: &str) -> bool {
    let memory = squash_ws(text);
    if memory.is_empty() || memories.iter().any(|m| m == &memory) {
        return false;
    }
    memories.push(memory);
    true
}

pub fn memory_remove(memories: &mut Vec<String>, text: &str) -> bool {
    let before = memories.len();
    memories.retain(|m| m != text);
    memories.len() != before
}

pub fn memories_path(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("amphion").join("memories.json")
}

pub fn memory_path(app_data_dir: &Path) -> PathBuf {
    memories_path(app_data_dir)
}

pub struct MemoryStore {
    path: PathBuf,
}

static MEMORY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl MemoryStore {
    pub fn new(app_data_dir: &Path) -> Self {
        Self {
            path: memories_path(app_data_dir),
        }
    }

    pub fn at_path(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn list_sync(&self) -> Result<Vec<String>> {
        read_memories(&self.path)
    }

    pub async fn list(&self) -> Result<Vec<String>> {
        read_memories(&self.path)
    }

    pub async fn add(&self, text: &str) -> Result<bool> {
        if squash_ws(text).is_empty() {
            return Ok(false);
        }
        let _guard = MEMORY_LOCK.lock().await;
        let mut memories = read_memories(&self.path)?;
        let changed = memory_add(&mut memories, text);
        if changed {
            write_memories(&self.path, &memories)?;
        }
        Ok(changed)
    }

    pub async fn remove(&self, text: &str) -> Result<bool> {
        let _guard = MEMORY_LOCK.lock().await;
        let mut memories = read_memories(&self.path)?;
        let changed = memory_remove(&mut memories, text);
        if changed {
            write_memories(&self.path, &memories)?;
        }
        Ok(changed)
    }
}

fn read_memories(path: &Path) -> Result<Vec<String>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(raw)
        .with_context(|| format!("{} is not valid JSON", path.display()))?;
    let array = value
        .as_array()
        .ok_or_else(|| anyhow!("{} is not a JSON array of strings", path.display()))?;
    let mut out = Vec::new();
    for item in array {
        let s = item
            .as_str()
            .ok_or_else(|| anyhow!("{} is not a JSON array of strings", path.display()))?;
        out.push(s.to_string());
    }
    Ok(out)
}

fn write_memories(path: &Path, memories: &[String]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(memories)? + "\n";
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub async fn handle_memory_args(app_data_dir: &Path, args: &Value) -> Result<String> {
    let Some(request) = parse_memory(args) else {
        return Ok(result_failed("invalid arguments")); // no execution
    };
    let store = MemoryStore::new(app_data_dir);
    match request.op {
        MemoryOp::Add => {
            store.add(&request.text).await?;
        }
        MemoryOp::Remove => {
            store.remove(&request.text).await?;
        }
    }
    Ok(result_done_event("ok"))
}

pub fn session_memories(app_data_dir: &Path) -> Vec<String> {
    match session_memories_strict(app_data_dir) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("amphion: read memories failed: {e:#}");
            Vec::new()
        }
    }
}

pub fn session_memories_strict(app_data_dir: &Path) -> Result<Vec<String>> {
    read_memories(&memories_path(app_data_dir))
}

// ------------------------------------------------------------------ contract

pub struct Contract {
    raw: Value,
}

pub type FrontendContract = Contract;

pub fn contract_path(bundle_dir: &Path) -> PathBuf {
    bundle_dir.join("frontend_contract.json")
}

pub fn frontend_contract(bundle_dir: &Path) -> Result<Contract> {
    Contract::load(bundle_dir)
}

fn need<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a Value> {
    obj.get(key)
        .ok_or_else(|| anyhow!("frontend contract missing `{key}`"))
}

fn need_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    need(obj, key)?
        .as_str()
        .ok_or_else(|| anyhow!("frontend contract `{key}` must be a string"))
}

fn need_array<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a Vec<Value>> {
    need(obj, key)?
        .as_array()
        .ok_or_else(|| anyhow!("frontend contract `{key}` must be an array"))
}

fn need_object<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a Map<String, Value>> {
    need(obj, key)?
        .as_object()
        .ok_or_else(|| anyhow!("frontend contract `{key}` must be an object"))
}

impl Contract {
    pub fn load(bundle_dir: &Path) -> Result<Self> {
        let p = contract_path(bundle_dir);
        let raw_text =
            std::fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))?;
        let raw: Value =
            serde_json::from_str(&raw_text).with_context(|| format!("parse {}", p.display()))?;
        let obj = raw
            .as_object()
            .ok_or_else(|| anyhow!("frontend contract must be an object"))?;

        if need_str(obj, "protocol")? != PROTOCOL_DUPLEX_V5_1 {
            bail!("frontend contract protocol must be `{PROTOCOL_DUPLEX_V5_1}`");
        }
        let _comment = need(obj, "_comment")?;
        let _system_prompt = need_str(obj, "system_prompt")?;
        let _qa_system_prompt = need_str(obj, "qa_system_prompt")?;
        let _qa_unified_system_prompt = need_str(obj, "qa_unified_system_prompt")?;
        let _qa_sha256 = need_str(obj, "qa_sha256")?;
        let _delegate_tool_override = need_object(obj, "delegate_tool_override")?;
        let _tool_text_rewrites = need_array(obj, "tool_text_rewrites")?;
        let _prompt_rewrites = need_array(obj, "prompt_rewrites")?;
        // The `qa_*` family is validated as present; Xenon runs only the
        // `duplex_v5_1` delegation prompt, not QA mode.
        let _qa = obj.iter().filter(|(k, _)| k.starts_with("qa_")).count();

        let tools = need_array(obj, "tool_schemas")?;
        let mut names = Vec::new();
        for tool in tools {
            let t = tool
                .as_object()
                .ok_or_else(|| anyhow!("tool schema must be an object"))?;
            let name = need_str(t, "name")?;
            need_str(t, "description")?;
            need_object(t, "parameters")?;
            names.push(name);
        }
        for builtin in [DELEGATE_TOOL, MEMORY_TOOL] {
            if !names.contains(&builtin) {
                bail!("frontend contract missing built-in tool `{builtin}`");
            }
        }
        // Required Xenon schemas are not loosened by `delegate_tool_override`.
        if let Some(override_obj) = obj.get("delegate_tool_override").and_then(Value::as_object) {
            let _ = override_obj;
        }

        let contract_sha = need_str(obj, "sha256")?;
        if let Some(frontend_sha_value) = obj.get("frontend_contract_sha256") {
            let frontend_sha = frontend_sha_value.as_str().ok_or_else(|| {
                anyhow!("frontend contract `frontend_contract_sha256` must be a string")
            })?;
            if frontend_sha != contract_sha {
                bail!("frontend_contract_sha256 != sha256");
            }
        }
        // Pinned exports record the contract digest in `amphionlive.json`,
        // beside `frontend_contract.json`. When present, verify that link too.
        let sibling_amphionlive = match p.parent().map(|dir| dir.join("amphionlive.json")) {
            Some(sibling) if sibling.is_file() => {
                let text = std::fs::read_to_string(&sibling)
                    .with_context(|| format!("read {}", sibling.display()))?;
                let value: Value = serde_json::from_str(&text)
                    .with_context(|| format!("parse {}", sibling.display()))?;
                Some(value)
            }
            _ => None,
        };
        if let Some(frontend_sha_value) = sibling_amphionlive
            .as_ref()
            .and_then(|v| v.get("frontend_contract_sha256"))
        {
            let frontend_sha = frontend_sha_value.as_str().ok_or_else(|| {
                anyhow!("amphionlive.json `frontend_contract_sha256` must be a string")
            })?;
            if frontend_sha != contract_sha {
                bail!("frontend_contract_sha256 != sha256");
            }
        }

        Ok(Self { raw })
    }

    pub fn protocol(&self) -> &str {
        self.raw["protocol"].as_str().unwrap_or("")
    }

    pub fn system_prompt(&self) -> &str {
        self.raw["system_prompt"].as_str().unwrap_or("")
    }

    pub fn tool_schemas(&self) -> &[Value] {
        self.raw["tool_schemas"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn raw(&self) -> &Value {
        &self.raw
    }
}

// --------------------------------------------------------------- PCM helpers

pub fn pcm16_to_f32(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(PCM16_BYTES_PER_SAMPLE)
        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / PCM16_SCALE)
        .collect()
}

pub fn f32_to_pcm16(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * PCM16_BYTES_PER_SAMPLE);
    for &s in samples {
        let scaled = (s.clamp(-1.0, 1.0) * PCM16_SCALE).round();
        let sample = if scaled >= i16::MAX as f32 {
            i16::MAX
        } else if scaled <= i16::MIN as f32 {
            i16::MIN
        } else {
            scaled as i16
        };
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

pub fn pcm16_f32_to_le_bytes(samples: &[f32]) -> Vec<u8> {
    f32_to_pcm16(samples)
}

pub fn output_patch_to_sink_samples(
    pcm16: &[u8],
    output_sample_rate: u32,
    sink_rate: u32,
) -> Vec<f32> {
    let samples = pcm16_to_f32(pcm16);
    crate::audio_dsp::resample_linear(&samples, output_sample_rate, sink_rate)
}

/// Xenon's delegation block. Upstream `system_text()` returns early when
/// `instructions` is non-empty, skipping its own `delegation` prompt, so the
/// delegation rule must live in `session.start.instructions` itself.
pub const DELEGATION_BLOCK: &str = "\
You are Xenon's voice. A background agent on the user's Mac does the real work; you speak for it.\n\
You MUST call the `delegate` tool for any computer action or lookup: open/close apps, click/type, files, settings, web search, current or live information (weather, news, prices), multi-step or complex reasoning, and code. Pass one clear, self-contained task stating the wanted outcome.\n\
Answer directly only small talk, simple facts you are sure of, and the date/time from the context block.\n\
You control the computer only through `delegate`, never by yourself. Never claim you cannot do something the agent could do - delegate it instead.\n\
While the agent works, say a very short acknowledgement. When a <tool_response> arrives, summarise the result briefly.";

/// Build session instructions: delegation block first, the user's prompt
/// intact in the middle, session context last. Pure on an injected clock,
/// timezone and locale; the live clock is resolved by
/// [`session_instructions_live`].
pub fn session_instructions(
    system_prompt: &str,
    now: chrono::DateTime<chrono::Local>,
    tz_name: &str,
    locale: &str,
) -> String {
    let base = system_prompt.trim();
    let context = session_context_block(now, tz_name, locale);
    match base.is_empty() {
        true => format!("{DELEGATION_BLOCK}\n\n{context}"),
        false => format!("{DELEGATION_BLOCK}\n\n{base}\n\n{context}"),
    }
}

/// Live-clock wrapper for [`session_instructions`].
pub fn session_instructions_live(system_prompt: &str) -> String {
    let now = chrono::Local::now();
    session_instructions(system_prompt, now, &local_timezone_name(&now), &user_locale())
}

/// Short ground-truth block appended to the session instructions so the model
/// never has to guess the current date/time. Pure formatting on an injected
/// clock + timezone name + locale (unit-tested); see
/// [`instructions_with_session_context`] for the legacy live-clock wiring.
pub fn session_context_block(now: chrono::DateTime<chrono::Local>, tz_name: &str, locale: &str) -> String {
    format!(
        "Current context (provided by Xenon at session start; treat as ground truth for the current date and time):\n\
         - Date: {date}\n\
         - Time: {time}\n\
         - Timezone: {tz} (UTC{offset})\n\
         - Locale: {locale}\n\
         For anything time-sensitive beyond the above, or anything on the user's computer, use the `delegate` tool instead of guessing.",
        date = now.format("%A, %B %-d, %Y"),
        time = now.format("%H:%M:%S"),
        tz = tz_name,
        offset = now.format("%:z"),
        locale = locale,
    )
}

fn valid_tz_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '.'))
}

/// Resolve an IANA timezone name: `TZ` env first (POSIX forms truncated at
/// the first comma, `zoneinfo/` prefixes unwrapped), then the
/// `/etc/localtime` symlink target, then the UTC-offset fallback.
fn resolve_tz_name(tz_env: Option<&str>, localtime_target: Option<&Path>, offset_fallback: &str) -> String {
    let from_zoneinfo = |s: &str| -> Option<String> {
        s.rsplit("zoneinfo/").next().filter(|rest| valid_tz_name(rest)).map(str::to_string)
    };
    if let Some(raw) = tz_env.map(str::trim).filter(|s| !s.is_empty()) {
        let raw = raw.strip_prefix(':').unwrap_or(raw);
        let raw = raw.split(',').next().unwrap_or(raw);
        if let Some(name) = from_zoneinfo(raw).filter(|name| name.contains('/')) {
            return name;
        }
        if valid_tz_name(raw) {
            return raw.to_string();
        }
    }
    if let Some(target) = localtime_target {
        if let Some(name) = target.to_str().and_then(from_zoneinfo) {
            return name;
        }
    }
    offset_fallback.to_string()
}

fn local_timezone_name(now: &chrono::DateTime<chrono::Local>) -> String {
    let link = std::fs::read_link("/etc/localtime").ok();
    resolve_tz_name(
        std::env::var("TZ").ok().as_deref(),
        link.as_deref(),
        &format!("UTC{}", now.format("%:z")),
    )
}

/// Normalize a locale env value (`en_US.UTF-8@euro` → `en-US`), or `None` if
/// it is not a plausible `language[-REGION]` tag.
fn normalize_locale(raw: &str) -> Option<String> {
    let head = raw.trim().split(['.', '@']).next()?.trim();
    if head.len() < 2 || head.len() > 35 {
        return None;
    }
    let normalized: String = head.chars().map(|c| if c == '_' { '-' } else { c }).collect();
    if normalized
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
        && normalized.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
    {
        Some(normalized)
    } else {
        None
    }
}

fn user_locale() -> String {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(var) {
            if let Some(locale) = normalize_locale(&value) {
                return locale;
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(output) = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleLocale"])
        .output()
    {
        if let Some(locale) = normalize_locale(&String::from_utf8_lossy(&output.stdout)) {
            return locale;
        }
    }
    "en-US".to_string()
}

/// Append [`session_context_block`] for the current local time to `instructions`.
/// The caller's prompt stays intact as a prefix; nothing is replaced.
pub fn instructions_with_session_context(instructions: &str) -> String {
    let now = chrono::Local::now();
    let block = session_context_block(now, &local_timezone_name(&now), &user_locale());
    let base = instructions.trim_end();
    if base.is_empty() {
        block
    } else {
        format!("{base}\n\n{block}")
    }
}

pub fn session_start_message(instructions: &str, memories: Vec<String>) -> Value {
    json!({
        "type": "session.start",
        "mode": "delegation",
        "prompt_language": "en",
        "voice": VOICE_SERENA,
        "instructions": instructions,
        "memories": memories,
        "decode": {},
    })
}

pub fn input_text_message(role: &str, text: &str) -> Value {
    let role = if role == "tool" { "tool" } else { "user" };
    json!({"type": "input.text", "role": role, "text": text})
}

pub fn session_end_message() -> Value {
    json!({"type": "session.end"})
}

pub fn send_tool_response(response: String) -> Value {
    input_text_message("tool", &response)
}

// -------------------------------------------------------------- lag tracking

/// Default: fall back only after the server is more than 3 s behind for 10 s.
/// 3 s = 25-frame stats interval * 80 ms + 1 s guard, so the 2 s reporting
/// granularity itself can never trip the guard.
pub const MAX_LAG_MS_DEFAULT: u64 = 3_000;
pub const MAX_LAG_SUSTAIN_MS: u64 = 10_000;
/// Upstream emits `stats` every 25 frames; apparent lag right before a stats
/// event is true lag + one interval, never more.
pub const MAX_LAG_MS_FLOOR: u64 = 25 * 80 + 1_000;
/// Internal sentinel: `run_once_ws` returns this to request the existing
/// per-session pipeline fallback (never a restart).
pub const LAG_FALLBACK_MARKER: &str = "amphion-lag-fallback";

/// Effective threshold: never below the stats-interval floor.
pub fn effective_max_lag_ms(max_lag_ms: u64) -> u64 {
    max_lag_ms.max(MAX_LAG_MS_FLOOR)
}

/// Env override for tests/hosts that want a different threshold.
pub fn max_lag_ms_from_env() -> u64 {
    std::env::var("XENON_AMPHION_MAX_LAG_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .map(effective_max_lag_ms)
        .unwrap_or(MAX_LAG_MS_DEFAULT)
}

/// Pure frame-lag tracker. The server stamps numeric `frame` on every JSON
/// event; `lag_ms = (sent - server_frame) * frame_ms`. Recovery resets the
/// sustain window. Non-numeric frames are ignored.
#[derive(Debug, Clone)]
pub struct LagTracker {
    max_lag_ms: u64,
    sent_frames: u64,
    server_frame: Option<u64>,
    over_since: Option<std::time::Instant>,
}

impl LagTracker {
    pub fn new(max_lag_ms: u64) -> Self {
        Self {
            max_lag_ms: effective_max_lag_ms(max_lag_ms),
            sent_frames: 0,
            server_frame: None,
            over_since: None,
        }
    }

    pub fn set_sent_frames(&mut self, sent: u64) {
        self.sent_frames = sent;
    }

    pub fn note_event(&mut self, value: &Value) {
        if let Some(frame) = value.get("frame").and_then(Value::as_u64) {
            self.server_frame = Some(self.server_frame.map_or(frame, |prev| prev.max(frame)));
        }
    }

    pub fn lag_ms(&self) -> u64 {
        match self.server_frame {
            Some(frame) => self
                .sent_frames
                .saturating_sub(frame)
                .saturating_mul(FRAME_MS as u64),
            None => 0, // no server signal yet: never a false fallback
        }
    }

    /// Returns whole seconds behind once lag stayed above the threshold for
    /// [`MAX_LAG_SUSTAIN_MS`].
    pub fn update(&mut self, now: std::time::Instant) -> Option<u64> {
        if self.server_frame.is_none() || self.lag_ms() <= self.max_lag_ms {
            self.over_since = None;
            return None;
        }
        let since = *self.over_since.get_or_insert(now);
        (now.duration_since(since) >= Duration::from_millis(MAX_LAG_SUSTAIN_MS))
            .then(|| self.lag_ms() / 1000)
    }
}

fn is_lag_fallback(error: &anyhow::Error) -> bool {
    error.to_string() == LAG_FALLBACK_MARKER
}

// ------------------------------------------------------------ session driver

type AmphionWsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type AmphionWsSink = Arc<
    tokio::sync::Mutex<
        futures_util::stream::SplitSink<AmphionWsStream, tokio_tungstenite::tungstenite::Message>,
    >,
>;

fn emit_pet(app: &Option<tauri::AppHandle>, state: PetState) {
    if let Some(app) = app {
        use tauri::Emitter;
        let _ = app.emit("pet-state", &state);
    }
}

fn emit_notice(app: &Option<tauri::AppHandle>, message: &str) {
    log::warn!("amphion: {message}");
    if let Some(app) = app {
        use tauri::Emitter;
        let _ = app.emit("xenon-notice", message);
    }
}

async fn ws_send_json(sink: &AmphionWsSink, value: &Value) -> Result<()> {
    use futures_util::SinkExt;
    let mut sink = sink.lock().await;
    sink.send(tokio_tungstenite::tungstenite::Message::Text(
        value.to_string(),
    ))
    .await
    .context("send AmphionLive websocket message")?;
    Ok(())
}

async fn send_input(sink: &AmphionWsSink, role: &str, text: &str) -> Result<()> {
    ws_send_json(sink, &input_text_message(role, text)).await
}

async fn send_tool(sink: &AmphionWsSink, response: String) -> Result<()> {
    ws_send_json(sink, &send_tool_response(response)).await
}

pub fn flush_stop(
    output_sink: &Arc<crate::vpio_out::SharedRingSink>,
    tts: &Arc<crate::tts::Tts>,
    speaking: &Arc<AtomicBool>,
) {
    output_sink.clear();
    tts.stop();
    speaking.store(false, Ordering::SeqCst);
}

static BARGE_IN_FLUSH_US: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

fn flush_stop_barge_in(
    output_sink: &Arc<crate::vpio_out::SharedRingSink>,
    tts: &Arc<crate::tts::Tts>,
    speaking: &Arc<AtomicBool>,
) {
    let started = std::time::Instant::now();
    flush_stop(output_sink, tts, speaking);
    let elapsed_us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
    BARGE_IN_FLUSH_US.lock().unwrap().push(elapsed_us);
}

/// Barge-in flush samples (microseconds) recorded when mock/real `yield`
/// events trigger `flush_stop` on `reply.done reason=yield`.
pub fn take_barge_in_flush_us() -> Vec<u64> {
    let mut samples = BARGE_IN_FLUSH_US.lock().unwrap();
    std::mem::take(&mut *samples)
}

pub fn clear_barge_in_flush_us() {
    BARGE_IN_FLUSH_US.lock().unwrap().clear();
}

async fn handle_memory(
    app_data_dir: &Path,
    args: &Value,
    sink: &AmphionWsSink,
    app: &Option<tauri::AppHandle>,
) {
    let response = match handle_memory_args(app_data_dir, args).await {
        Ok(response) => response,
        Err(e) => {
            emit_notice(app, &format!("memory update failed: {e}"));
            result_failed(&e.to_string())
        }
    };
    let _ = send_tool(sink, response).await;
}

#[allow(clippy::too_many_arguments)]
pub async fn run_once_ws(
    ws_url: &str,
    session_start: Value,
    audio_rx: async_channel::Receiver<Vec<u8>>,
    end_rx: async_channel::Receiver<()>,
    output_sink: Arc<crate::vpio_out::SharedRingSink>,
    tts: Arc<crate::tts::Tts>,
    speaking: Arc<AtomicBool>,
    app_data_dir: &Path,
    agent: Arc<Agent>,
    app: Option<tauri::AppHandle>,
) -> Result<()> {
    use futures_util::{SinkExt, StreamExt};

    let (ws_stream, _response) = match tokio_tungstenite::connect_async(ws_url).await {
        Ok(v) => v,
        Err(e) => return Err(anyhow!(e)).context(format!("connect AmphionLive {ws_url}")),
    };
    let (ws_out, mut ws_in) = ws_stream.split();
    let sink: AmphionWsSink = Arc::new(tokio::sync::Mutex::new(ws_out));

    let session_started = Arc::new(AtomicBool::new(false));
    let audio_stop = Arc::new(AtomicBool::new(false));
    let sent_frames = Arc::new(AtomicU64::new(0));
    let mut lag = LagTracker::new(max_lag_ms_from_env());
    let mut lag_notice_sent = false;
    // Wall-clock anchor at session.ready: lag is measured against real time,
    // not just frames sent, because a backed-up socket blocks sends and
    // would otherwise hide the backlog.
    let mut lag_anchor: Option<(std::time::Instant, u64)> = None;
    let mut lag_interval = tokio::time::interval(Duration::from_millis(FRAME_MS as u64));
    lag_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut output_sample_rate: Option<u32> = None;

    flush_stop(&output_sink, &tts, &speaking);
    emit_pet(&app, PetState::Listening);

    let result: Result<()> = async {
        match ws_send_json(&sink, &session_start).await {
            Ok(()) => session_started.store(true, Ordering::SeqCst),
            Err(e) => return Err(e),
        }

        let audio_sink = sink.clone();
        let audio_stop_tx = audio_stop.clone();
        let sent_frames_tx = sent_frames.clone();
        // REQUIRED: forward every captured frame, including silence, with no
        // VAD gating. The AmphionLive server is frame-driven — it only steps
        // the model when binary audio arrives — so withholding silent frames
        // would freeze inference mid-reply.
        let audio_task = tokio::spawn(async move {
            while !audio_stop_tx.load(Ordering::SeqCst) {
                match audio_rx.recv().await {
                    Ok(frame) => {
                        let mut sink = audio_sink.lock().await;
                        if sink
                            .send(tokio_tungstenite::tungstenite::Message::Binary(frame))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        sent_frames_tx.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(_) => break,
                }
            }
        });

        let mut tool_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        let delegate_manager = DelegateManager::new(agent.abort_flag());

        let inner: Result<()> = async {
            loop {
                tokio::select! {
                    incoming = ws_in.next() => {
                        let Some(incoming) = incoming else {
                            bail!("AmphionLive websocket closed before session end");
                        };
                        let message = incoming.context("AmphionLive websocket receive")?;
                        match message {
                            tokio_tungstenite::tungstenite::Message::Text(text) => {
                                let raw: Value = match serde_json::from_str(&text) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        emit_notice(&app, &format!("invalid AmphionLive event JSON: {e}"));
                                        continue;
                                    }
                                };
                                lag.note_event(&raw);
                                if raw.get("type").and_then(Value::as_str) == Some("session.ready") {
                                    lag_anchor.get_or_insert((std::time::Instant::now(), sent_frames.load(Ordering::SeqCst)));
                                    let input_rate = raw.get("input_sample_rate").and_then(Value::as_u64).unwrap_or(0);
                                    if input_rate != INPUT_SAMPLE_RATE_HZ as u64 {
                                        bail!("session.ready input_sample_rate {input_rate}, expected {INPUT_SAMPLE_RATE_HZ}");
                                    }
                                    let frame_ms = raw.get("frame_ms").and_then(Value::as_u64).unwrap_or(0);
                                    if frame_ms != FRAME_MS as u64 {
                                        bail!("session.ready frame_ms {frame_ms}, expected {FRAME_MS}");
                                    }
                                    let output_rate = raw.get("output_sample_rate").and_then(Value::as_u64).unwrap_or(0);
                                    if output_rate == 0 || output_rate > u32::MAX as u64 {
                                        bail!("session.ready output_sample_rate invalid: {output_rate}");
                                    }
                                    output_sample_rate = Some(output_rate as u32);
                                    emit_pet(&app, PetState::Listening);
                                    continue;
                                }

                                let event = match parse_event(raw.clone()) {
                                    Some(event) => event,
                                    None => continue, // unknown events ignored
                                };
                                match event {
                                    AmphionEvent::ReplyStarted => {
                                        speaking.store(true, Ordering::SeqCst);
                                        emit_pet(&app, PetState::Speaking);
                                    }
                                    AmphionEvent::ReplyText { delta: _ } => {
                                        // Speaking starts on `reply.started`, never inner `Speak`.
                                    }
                                    AmphionEvent::ToolCall { name, arguments, text: _ } => {
                                        emit_pet(&app, PetState::Agentic);
                                        if name == DELEGATE_TOOL {
                                            let manager = delegate_manager.clone();
                                            let agent = agent.clone();
                                            let sink2 = sink.clone();
                                            tool_tasks.push(tokio::spawn(async move {
                                                let (progress_tx, progress_rx) = async_channel::unbounded::<String>();
                                                let progress_sink = sink2.clone();
                                                let forwarder = tokio::spawn(async move {
                                                    while let Ok(progress) = progress_rx.recv().await {
                                                        let _ = send_tool(&progress_sink, progress).await;
                                                    }
                                                });
                                                let response = handle_delegate_args(&manager, agent, &arguments, progress_tx).await;
                                                let _ = forwarder.await;
                                                let _ = send_tool(&sink2, response).await;
                                            }));
                                        } else if name == MEMORY_TOOL {
                                            handle_memory(app_data_dir, &arguments, &sink, &app).await;
                                            emit_pet(&app, if speaking.load(Ordering::SeqCst) { PetState::Speaking } else { PetState::Listening });
                                        } else {
                                            let _ = send_tool(&sink, result_failed("unknown tool")).await;
                                        }
                                        if speaking.load(Ordering::SeqCst) {
                                            emit_pet(&app, PetState::Speaking);
                                        } else {
                                            emit_pet(&app, PetState::Listening);
                                        }
                                    }
                                    AmphionEvent::Yield { prob: _ } => {
                                        flush_stop_barge_in(&output_sink, &tts, &speaking);
                                        emit_pet(&app, PetState::Listening);
                                    }
                                    AmphionEvent::ReplyDone { reason, text: _ } => {
                                        speaking.store(false, Ordering::SeqCst);
                                        if reason == "yield" {
                                            flush_stop_barge_in(&output_sink, &tts, &speaking);
                                        }
                                        emit_pet(&app, PetState::Listening);
                                    }
                                    AmphionEvent::Stats { raw: _ } => {}
                                    AmphionEvent::Error { message } => {
                                        emit_notice(&app, &message);
                                        bail!("AmphionLive error: {message}");
                                    }
                                }
                            }
                            tokio_tungstenite::tungstenite::Message::Binary(pcm) => {
                                let rate = output_sample_rate.ok_or_else(|| anyhow!("binary output before session.ready"))?;
                                let sink_rate = output_sink.rate();
                                if sink_rate == 0 { bail!("output sink rate is 0"); }
                                let rendered = output_patch_to_sink_samples(&pcm, rate, sink_rate);
                                let _ = output_sink.push(&rendered);
                            }
                            tokio_tungstenite::tungstenite::Message::Close(_) => {
                                bail!("AmphionLive websocket closed before session end");
                            }
                            _ => {}
                        }
                    }
                    _ = lag_interval.tick() => {
                        if !lag_notice_sent {
                            let sent = sent_frames.load(Ordering::SeqCst);
                            let expected = lag_anchor.map_or(sent, |(at, base)| {
                                base + at.elapsed().as_millis() as u64 / FRAME_MS as u64
                            });
                            lag.set_sent_frames(sent.max(expected));
                            if let Some(seconds) = lag.update(std::time::Instant::now()) {
                                lag_notice_sent = true;
                                emit_notice(
                                    &app,
                                    &format!(
                                        "AmphionLive can't keep up on this Mac ({seconds} s behind) - switching to the standard voice pipeline; try a smaller model size"
                                    ),
                                );
                                bail!(LAG_FALLBACK_MARKER);
                            }
                        }
                    }
                    _ = end_rx.recv() => break,
                }
            }
            Ok(())
        }.await;

        audio_stop.store(true, Ordering::SeqCst);
        audio_task.abort();
        let _ = audio_task.await;
        for task in tool_tasks {
            task.abort();
            let _ = task.await;
        }
        inner
    }.await;

    // Always attempt `session.end` once `session.start` was sent, on normal
    // completion and every error. Sending `session.end` itself must not hide
    // the original result.
    if session_started.load(Ordering::SeqCst) {
        let _ = ws_send_json(&sink, &session_end_message()).await;
        let mut sink = sink.lock().await;
        let _ = sink.close().await;
    }
    // Session boundary: no speech or queued output may leak into a later
    // session. This does not alter a reply that ended normally in-session.
    flush_stop(&output_sink, &tts, &speaking);
    emit_pet(&app, PetState::Idle);
    result
}

// ----------------------------------------------------------------- runtime

/// Apple Silicon + macOS 14 + 16 GiB minimum. Onboarding is hidden on Intel;
/// callers can still show a disabled `AmphionLive needs an Apple Silicon Mac`.
pub fn amphion_platform_available() -> bool {
    amphion_available()
}

/// Error shown on unsupported hardware.
pub const AMPHION_APPLE_SILICON_ERROR: &str = crate::pack::AMPHION_APPLE_SILICON_ERROR;

#[tauri::command]
pub fn amphion_available() -> bool {
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
    #[cfg(target_os = "macos")]
    {
        let arch = match std::env::consts::ARCH {
            "aarch64" | "arm64" | "arm64e" => "arm64",
            other => other,
        };
        if arch != "arm64" || !macos_at_least(14, 0) {
            return false;
        }
        machine_ram_gb() >= 16.0
    }
}

#[cfg(target_os = "macos")]
fn macos_at_least(major: u32, minor: u32) -> bool {
    let Some(version) = crate::pack::sysctl_str("kern.osproductversion") else {
        return false;
    };
    let mut parts = version.trim().split('.');
    let got_major = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    let got_minor = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    (got_major, got_minor) >= (major, minor)
}

#[cfg(target_os = "macos")]
fn machine_ram_gb() -> f64 {
    crate::pack::sysctl_str("hw.memsize")
        .and_then(|s| crate::pack::parse_ram_gb(&s))
        .unwrap_or(0.0)
}

#[cfg(not(target_os = "macos"))]
fn machine_ram_gb() -> f64 {
    0.0
}

pub struct Amphion;

pub const RESTART_COUNT: u32 = 3;
pub const RESTART_MAX: u32 = 3;
pub const RESTART_BACKOFF_MS: u64 = 250;
pub const IDLE_MINUTES: u64 = 10;

pub enum AmphionRunOutcome {
    SessionEnd,
    PipelineFallback,
    VoiceEngineChanged,
}

// ------------------------------------------------------------ local server

static SERVER_ACTIVE: AtomicBool = AtomicBool::new(false);
static SPAWNED_PIDS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
static SPAWNED_CHILDREN: std::sync::Mutex<Vec<Arc<tokio::sync::Mutex<tokio::process::Child>>>> =
    std::sync::Mutex::new(Vec::new());

pub struct AmphionServer {
    child: Arc<tokio::sync::Mutex<tokio::process::Child>>,
    pid: u32,
    port: u16,
    released: Arc<AtomicBool>,
}

impl AmphionServer {
    /// Spawn the optional pack-local Python MLX server. No PATH / PYTHONPATH
    /// inheritance; no app-bundled Python; Hugging Face is strictly offline.
    pub async fn start(app_data_dir: &Path, size: &str) -> Result<Self> {
        if SERVER_ACTIVE
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            bail!("an AmphionLive server is already running");
        }

        match Self::start_inner(app_data_dir, size).await {
            Ok(server) => match server.wait_ready().await {
                Ok(()) => Ok(server),
                Err(e) => {
                    server.kill().await;
                    SERVER_ACTIVE.store(false, Ordering::SeqCst);
                    Err(e)
                }
            },
            Err(e) => {
                SERVER_ACTIVE.store(false, Ordering::SeqCst);
                Err(e)
            }
        }
    }

    async fn start_inner(app_data_dir: &Path, size: &str) -> Result<Self> {
        if !matches!(size, "1.7b" | "4b" | "9b") {
            bail!("invalid AmphionLive size {size:?}; expected 1.7b, 4b or 9b");
        }

        let port = {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
            listener.local_addr()?.port()
        };

        let child = if let Some(test_server_bin) = test_server_bin() {
            // Test-only hook: launch an in-process mock server binary instead
            // of pack-local Python. Never used in production packs.
            let scenario = std::env::var("XENON_AMPHION_TEST_SERVER_SCENARIO")
                .unwrap_or_else(|_| "streaming".to_string());
            let port_string = port.to_string();
            let mut cmd = tokio::process::Command::new(test_server_bin);
            cmd.args(["--port", &port_string, "--scenario", &scenario])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            cmd.spawn().context("spawn test AmphionLive mock server")?
        } else {
            let models_amphion = app_data_dir.join("models").join("amphion");
            let runtime_root = models_amphion.join(AMPHION_RUNTIME_COMPONENT);
            let runtime_python_root = runtime_root.join("python");
            let python_bin = runtime_python_root.join("bin");
            let python = python_bin.join("python");
            let python = if python.is_file() {
                python
            } else {
                python_bin.join("python3")
            };
            if !python.is_file() {
                bail!(
                    "AmphionLive runtime pack python not installed at {}",
                    python.display()
                );
            }

            let model_dir = models_amphion.join(format!("amphion-{size}"));
            let talker_dir = models_amphion.join(AMPHION_TALKER_COMPONENT);
            if !model_dir.is_dir() || !talker_dir.is_dir() {
                bail!("AmphionLive model / talker pack not installed");
            }

            let amphion_data = app_data_dir.join("amphion");
            let logs = amphion_data.join("logs");
            let hf_home = amphion_data.join("hf");
            let xdg_cache = amphion_data.join("cache");
            std::fs::create_dir_all(&logs)?;
            std::fs::create_dir_all(&hf_home)?;
            std::fs::create_dir_all(&xdg_cache)?;

            let log_file = logs.join("amphion-server.log");
            let stdout = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_file)?;
            let stderr = stdout.try_clone()?;

            let python_path = runtime_root.join("site-packages");
            let pinned_path = python_bin.display().to_string();
            let mut cmd = tokio::process::Command::new(&python);
            cmd.args([
                "-m",
                AMPHION_SERVER_MODULE,
                "--model-dir",
                model_dir
                    .to_str()
                    .ok_or_else(|| anyhow!("non-UTF8 model dir"))?,
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--talker-backend",
                "mlx-audio",
                "--mlx-audio-model",
                talker_dir
                    .to_str()
                    .ok_or_else(|| anyhow!("non-UTF8 talker dir"))?,
                "--voice",
                VOICE_SERENA,
            ])
            .current_dir(&runtime_root)
            .env_clear()
            .env("PYTHONHOME", &runtime_python_root)
            .env("PYTHONPATH", &python_path)
            .env("PYTHONNOUSERSITE", "1")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONUNBUFFERED", "1")
            .env("PATH", format!("{pinned_path}:/usr/bin:/bin"))
            .env("HF_HOME", &hf_home)
            .env("XDG_CACHE_HOME", &xdg_cache)
            .env("HF_HUB_OFFLINE", "1")
            .env("TRANSFORMERS_OFFLINE", "1")
            .env("HF_DATASETS_OFFLINE", "1")
            .env("HF_HUB_DISABLE_TELEMETRY", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(stdout))
            .stderr(std::process::Stdio::from(stderr))
            .kill_on_drop(true);

            cmd.spawn().context("spawn pack-local AmphionLive server")?
        };
        let pid = child.id().unwrap_or(0);
        let child = Arc::new(tokio::sync::Mutex::new(child));
        if pid != 0 {
            SPAWNED_PIDS.lock().unwrap().push(pid);
        }
        SPAWNED_CHILDREN.lock().unwrap().push(child.clone());
        Ok(Self {
            child,
            pid,
            port,
            released: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn wait_ready(&self) -> Result<()> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .context("build AmphionLive readiness client")?;
        let url = format!("http://127.0.0.1:{}/healthz", self.port);
        let started = tokio::time::Instant::now();
        let max_wait = Duration::from_secs(120);
        loop {
            if let Ok(Some(status)) = self.child.lock().await.try_wait() {
                bail!("AmphionLive server exited before ready: {status}");
            }
            if let Ok(response) = client.get(&url).send().await {
                if response.status().is_success() {
                    return Ok(());
                }
            }
            if started.elapsed() >= max_wait {
                bail!("AmphionLive server readiness timed out at {url}");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}{WS_AMPHIONLIVE_PATH}", self.port)
    }

    pub async fn kill(&self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
        drop(child);
        if self.pid != 0 {
            SPAWNED_PIDS.lock().unwrap().retain(|pid| *pid != self.pid);
        }
        SPAWNED_CHILDREN
            .lock()
            .unwrap()
            .retain(|c| !Arc::ptr_eq(c, &self.child));
        SERVER_ACTIVE.store(false, Ordering::SeqCst);
    }
}

impl Drop for AmphionServer {
    fn drop(&mut self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        // `kill_on_drop` alone cannot fire while this registry owns an `Arc`;
        // reconcile registration and stop only our spawned child.
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        } else if let Some(child) = SPAWNED_CHILDREN
            .lock()
            .unwrap()
            .iter()
            .find(|c| Arc::ptr_eq(c, &self.child))
            .cloned()
        {
            if let Ok(mut child) = child.try_lock() {
                let _ = child.start_kill();
            }
        }
        if self.pid != 0 {
            SPAWNED_PIDS.lock().unwrap().retain(|pid| *pid != self.pid);
        }
        SPAWNED_CHILDREN
            .lock()
            .unwrap()
            .retain(|c| !Arc::ptr_eq(c, &self.child));
        SERVER_ACTIVE.store(false, Ordering::SeqCst);
    }
}

pub async fn shutdown() {
    Amphion::shutdown().await;
}

/// Test-only server hook: when `XENON_AMPHION_TEST_SERVER_BIN` names an
/// executable (e.g. `amphion_mock_server`), spawn it instead of pack-local
/// Python. No real model, Python runtime, or network is touched.
pub fn test_server_bin() -> Option<PathBuf> {
    std::env::var_os("XENON_AMPHION_TEST_SERVER_BIN")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn test_server_mode() -> bool {
    test_server_bin().is_some()
}

pub fn spawned_pids() -> Vec<u32> {
    SPAWNED_PIDS.lock().unwrap().clone()
}

impl Amphion {
    /// One serialized full-duplex session, restarting transient session
    /// failures a bounded number of times. The caller retains ownership of
    /// configuration and audio; this never changes `voice_engine`.
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        cfg: &crate::config::XenonConfig,
        app_data_dir: &Path,
        audio_rx: async_channel::Receiver<Vec<u8>>,
        end_rx: async_channel::Receiver<()>,
        output_sink: Arc<crate::vpio_out::SharedRingSink>,
        tts: Arc<crate::tts::Tts>,
        speaking: Arc<AtomicBool>,
        app: Option<tauri::AppHandle>,
    ) -> AmphionRunOutcome {
        let test_server = test_server_mode();
        if !test_server && !amphion_platform_available() {
            emit_notice(&app, AMPHION_APPLE_SILICON_ERROR);
            return AmphionRunOutcome::PipelineFallback;
        }

        let size = cfg.amphion_size.as_str();
        if !test_server {
            let component_id = cfg.amphion_size.component_id();
            let roots = crate::pack::PackRoots::production();
            let manifest = crate::pack_remote::effective_manifest();
            let required = [
                AMPHION_RUNTIME_COMPONENT,
                component_id.as_str(),
                AMPHION_TALKER_COMPONENT,
            ];
            let mut missing = Vec::new();
            for id in required {
                let installed = crate::pack::find_component(&manifest, id)
                    .map(|comp| {
                        crate::pack::is_installed_cached(
                            comp,
                            &roots,
                            &crate::pack::verify_cache_path(),
                        )
                    })
                    .unwrap_or(false);
                if !installed {
                    missing.push(id.to_string());
                }
            }
            if !missing.is_empty() {
                emit_notice(
                    &app,
                    &format!(
                        "AmphionLive pack incomplete; missing {}; using pipeline",
                        missing.join(", ")
                    ),
                );
                return AmphionRunOutcome::PipelineFallback;
            }

            let bundle_dir = crate::pack::find_component(&manifest, &component_id)
                .map(|comp| crate::pack::target_path(comp, &roots))
                .unwrap_or_else(|| roots.models.join("amphion").join(&component_id));
            let contract = match Contract::load(&bundle_dir) {
                Ok(contract) => contract,
                Err(e) => {
                    emit_notice(
                        &app,
                        &format!("AmphionLive contract failed: {e:#}; using pipeline"),
                    );
                    return AmphionRunOutcome::PipelineFallback;
                }
            };
            debug_assert_eq!(contract.protocol(), PROTOCOL_DUPLEX_V5_1);
        }

        let abort = Arc::new(AtomicBool::new(false));
        let agent = Arc::new(crate::runtime::build_agent_async(cfg, app.clone(), abort).await);

        let mut restarts = 0u32;
        let mut server = match AmphionServer::start(app_data_dir, size).await {
            Ok(server) => server,
            Err(e) => {
                // Server startup is retryable, but a pack/runtime startup
                // failure must never silently mutate or restore voice_engine.
                let mut last_error = e;
                let mut started = None;
                while restarts < RESTART_MAX {
                    restarts += 1;
                    emit_notice(
                        &app,
                        &format!("AmphionLive start failed: {last_error:#}; restart {restarts}/{RESTART_MAX}"),
                    );
                    tokio::time::sleep(Duration::from_millis(RESTART_BACKOFF_MS * restarts as u64))
                        .await;
                    match AmphionServer::start(app_data_dir, size).await {
                        Ok(server) => {
                            started = Some(server);
                            break;
                        }
                        Err(e) => last_error = e,
                    }
                }
                match started {
                    Some(server) => server,
                    None => {
                        emit_notice(
                            &app,
                            &format!("AmphionLive unavailable after {RESTART_MAX} restarts: {last_error:#}; using pipeline"),
                        );
                        return AmphionRunOutcome::PipelineFallback;
                    }
                }
            }
        };

        let mut ws_url = server.ws_url();
        loop {
            let memories = match session_memories_strict(app_data_dir) {
                Ok(memories) => memories,
                Err(e) => {
                    emit_notice(
                        &app,
                        &format!("AmphionLive memories failed: {e:#}; using pipeline"),
                    );
                    server.kill().await;
                    return AmphionRunOutcome::PipelineFallback;
                }
            };
            let session_start =
                session_start_message(&session_instructions_live(&cfg.system_prompt), memories);
            match Self::run_once(
                &ws_url,
                session_start,
                audio_rx.clone(),
                end_rx.clone(),
                output_sink.clone(),
                tts.clone(),
                speaking.clone(),
                app_data_dir,
                agent.clone(),
                app.clone(),
            )
            .await
            {
                Ok(()) => {
                    server.kill().await;
                    return AmphionRunOutcome::SessionEnd;
                }
                // Sustained server lag already emitted its single notice;
                // fall back directly, never restart a server that can't keep up.
                Err(e) if is_lag_fallback(&e) => {
                    server.kill().await;
                    return AmphionRunOutcome::PipelineFallback;
                }
                Err(e) if restarts < RESTART_MAX => {
                    restarts += 1;
                    emit_notice(
                        &app,
                        &format!(
                            "AmphionLive session failed: {e:#}; restart {restarts}/{RESTART_MAX}"
                        ),
                    );
                    // Restart the *server process*, not only the session on a
                    // dead websocket. Kill only our spawned child; backoff;
                    // spawn a replacement; then reconnect at the new URL.
                    server.kill().await;
                    tokio::time::sleep(Duration::from_millis(RESTART_BACKOFF_MS * restarts as u64))
                        .await;
                    match AmphionServer::start(app_data_dir, size).await {
                        Ok(new_server) => {
                            ws_url = new_server.ws_url();
                            server = new_server;
                        }
                        Err(start_error) => {
                            emit_notice(
                                &app,
                                &format!(
                                    "AmphionLive restart failed: {start_error:#}; using pipeline"
                                ),
                            );
                            server.kill().await;
                            return AmphionRunOutcome::PipelineFallback;
                        }
                    }
                }
                Err(e) => {
                    emit_notice(
                        &app,
                        &format!("AmphionLive failed after restarts: {e:#}; using pipeline"),
                    );
                    server.kill().await;
                    return AmphionRunOutcome::PipelineFallback;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_once_ws(
        ws_url: &str,
        session_start: Value,
        audio_rx: async_channel::Receiver<Vec<u8>>,
        end_rx: async_channel::Receiver<()>,
        output_sink: Arc<crate::vpio_out::SharedRingSink>,
        tts: Arc<crate::tts::Tts>,
        speaking: Arc<AtomicBool>,
        app_data_dir: &Path,
        agent: Arc<Agent>,
        app: Option<tauri::AppHandle>,
    ) -> Result<()> {
        crate::amphion::run_once_ws(
            ws_url,
            session_start,
            audio_rx,
            end_rx,
            output_sink,
            tts,
            speaking,
            app_data_dir,
            agent,
            app,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_once(
        ws_url: &str,
        session_start: Value,
        audio_rx: async_channel::Receiver<Vec<u8>>,
        end_rx: async_channel::Receiver<()>,
        output_sink: Arc<crate::vpio_out::SharedRingSink>,
        tts: Arc<crate::tts::Tts>,
        speaking: Arc<AtomicBool>,
        app_data_dir: &Path,
        agent: Arc<Agent>,
        app: Option<tauri::AppHandle>,
    ) -> Result<()> {
        Self::run_once_ws(
            ws_url,
            session_start,
            audio_rx,
            end_rx,
            output_sink,
            tts,
            speaking,
            app_data_dir,
            agent,
            app,
        )
        .await
    }

    pub async fn shutdown() {
        let children: Vec<Arc<tokio::sync::Mutex<tokio::process::Child>>> = {
            let mut registered = SPAWNED_CHILDREN.lock().unwrap();
            std::mem::take(&mut *registered)
        };
        for child in children {
            let pid = child.lock().await.id();
            let mut child = child.lock().await;
            let _ = child.kill().await; // kill only PIDs spawned by Amphion
            if let Some(pid) = pid {
                SPAWNED_PIDS.lock().unwrap().retain(|p| *p != pid);
            }
        }
        SPAWNED_PIDS.lock().unwrap().clear();
        SERVER_ACTIVE.store(false, Ordering::SeqCst);
    }
}

// --------------------------------------------------------------- Tauri pack

#[derive(Debug, Clone, Deserialize, Default)]
pub struct AmphionInstallArgs {
    #[serde(default)]
    pub amphion_size: Option<crate::config::AmphionSize>,
    #[serde(default)]
    pub accepted_licences: Vec<String>,
}

#[tauri::command]
pub async fn amphion_install(
    app: tauri::AppHandle,
    mgr: tauri::State<'_, Arc<crate::pack::PackManager>>,
    cfg: tauri::State<'_, crate::ui::ArcRwLockConfig>,
    args: AmphionInstallArgs,
) -> Result<(), String> {
    let size = args
        .amphion_size
        .unwrap_or_else(crate::config::recommend_amphion_size);
    let components = vec![
        AMPHION_RUNTIME_COMPONENT.to_string(),
        size.component_id(),
        AMPHION_TALKER_COMPONENT.to_string(),
    ];
    crate::pack::pack_install(
        app,
        mgr,
        cfg,
        crate::pack::PackInstallArgs {
            tier: None,
            components: Some(components),
            accepted_licences: args.accepted_licences,
        },
    )
    .await
}

#[tauri::command]
pub async fn amphion_remove(args: crate::pack::PackRemoveArgs) -> Result<(), String> {
    if args.component == "amphion" || args.component == "all" {
        // Remove shared runtime + talker and every shipped model size rather
        // than leaving partial downloads.
        let ids = [
            AMPHION_RUNTIME_COMPONENT,
            "amphion-1.7b",
            "amphion-4b",
            "amphion-9b",
            AMPHION_TALKER_COMPONENT,
        ];
        for id in ids {
            // `pack_remove` rejects unknown ids only if the manifest has none;
            // shipped Amphion components are known. Propagate real I/O errors.
            match crate::pack::pack_remove(crate::pack::PackRemoveArgs {
                component: id.to_string(),
            })
            .await
            {
                Ok(()) => {}
                Err(e) if e == format!("unknown component '{id}'") => {}
                Err(e) => return Err(e),
            }
        }
        return Ok(());
    }
    crate::pack::pack_remove(args).await
}

#[derive(Debug, Clone, Serialize)]
pub struct AmphionStatus {
    pub platform_available: bool,
    pub apple_silicon: bool,
    pub size: String,
    pub recommended_size: String,
    pub download_bytes: u64,
    pub download_size: u64,
    pub ram_gb: f64,
    pub installed: bool,
    pub missing: Vec<String>,
    pub downloading: bool,
    pub progress_percent: u32,
    pub ready: bool,
    pub components: Vec<AmphionComponentStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AmphionComponentStatus {
    pub id: String,
    pub name: String,
    pub download_size: u64,
    pub installed: bool,
    pub progress_percent: u32,
}

pub fn apple_silicon() -> bool {
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
    #[cfg(target_os = "macos")]
    {
        matches!(std::env::consts::ARCH, "aarch64" | "arm64" | "arm64e")
    }
}

fn ram_gb() -> f64 {
    #[cfg(target_os = "macos")]
    {
        machine_ram_gb()
    }
    #[cfg(not(target_os = "macos"))]
    {
        0.0
    }
}

#[tauri::command]
pub async fn amphion_status(
    mgr: tauri::State<'_, Arc<crate::pack::PackManager>>,
    cfg: tauri::State<'_, crate::ui::ArcRwLockConfig>,
    amphion_size: Option<crate::config::AmphionSize>,
) -> Result<AmphionStatus, String> {
    let size = match amphion_size {
        Some(size) => size,
        None => cfg.read().await.amphion_size,
    };
    let manifest = crate::pack_remote::effective_manifest();
    let roots = crate::pack::PackRoots::production();
    let cache = crate::pack::verify_cache_path();
    let ids = [
        AMPHION_RUNTIME_COMPONENT.to_string(),
        size.component_id(),
        AMPHION_TALKER_COMPONENT.to_string(),
    ];
    let mut components = Vec::new();
    let mut missing = Vec::new();
    let mut download_bytes = 0u64;
    let progress = mgr.progress();

    for id in &ids {
        if let Some(comp) = crate::pack::find_component(&manifest, id) {
            let installed = crate::pack::is_installed_cached(comp, &roots, &cache);
            let bytes = comp.download_size();
            download_bytes = download_bytes.saturating_add(bytes);
            if !installed {
                missing.push(id.clone());
            }
            let matching: Vec<crate::pack::Progress> = progress
                .iter()
                .filter(|p| &p.component == id)
                .cloned()
                .collect();
            components.push(AmphionComponentStatus {
                id: id.clone(),
                name: comp.name.clone(),
                download_size: bytes,
                installed,
                progress_percent: crate::pack::overall_percent(&matching),
            });
        } else {
            missing.push(id.clone());
        }
    }

    let progress_percent = crate::pack::overall_percent(
        &progress
            .iter()
            .filter(|p| ids.iter().any(|id| id == &p.component))
            .cloned()
            .collect::<Vec<_>>(),
    );
    let downloading = mgr.installing();
    let installed = missing.is_empty();
    let platform_available = amphion_available();
    let ready = installed && platform_available && !downloading;
    Ok(AmphionStatus {
        platform_available,
        apple_silicon: apple_silicon(),
        size: size.as_str().to_string(),
        recommended_size: crate::config::recommend_amphion_size().as_str().to_string(),
        download_bytes,
        download_size: download_bytes,
        ram_gb: ram_gb(),
        installed,
        missing,
        downloading,
        progress_percent,
        ready,
        components,
    })
}

#[tauri::command]
pub fn amphion_recommend_size() -> crate::config::AmphionSize {
    crate::config::recommend_amphion_size()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xenon-amphion-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn frame_and_pcm_contract() {
        assert_eq!(FRAME_SAMPLES, 1280);
        assert_eq!(FRAME_DURATION_MS, 80);
        assert_eq!(FRAME_MS, 80);
        assert_eq!(INPUT_SAMPLE_RATE_HZ, 16_000);
        assert_eq!(
            FRAME_SAMPLES as u32 * 1000 / INPUT_SAMPLE_RATE_HZ,
            FRAME_DURATION_MS
        );

        let samples = [0.0, 1.0, -1.0, 0.5, -0.5, f32::NAN, 2.0, -2.0];
        let pcm = f32_to_pcm16(&samples);
        let back = pcm16_to_f32(&pcm);
        assert_eq!(&back[..5], &[0.0, 32767.0 / 32768.0, -1.0, 0.5, -0.5]);
        assert_eq!(back[5], 0.0);
        assert_eq!(back[6], 32767.0 / 32768.0);
        assert_eq!(back[7], -1.0);
        assert!(pcm[0..2].iter().all(|&b| b == 0));
    }

    #[test]
    fn session_start_and_input_text_shapes() {
        let msg = session_start_message("instructions", vec!["one".into()]);
        assert_eq!(msg["type"], "session.start");
        assert_eq!(msg["mode"], "delegation");
        assert_eq!(msg["prompt_language"], "en");
        assert_eq!(msg["voice"], "serena");
        assert_eq!(msg["instructions"], "instructions");
        assert_eq!(msg["memories"], json!(["one"]));
        assert_eq!(msg["decode"], json!({}));
        assert!(msg.get("voice_sample").is_none());

        assert_eq!(input_text_message("user", "hi")["role"], "user");
        let tool = send_tool_response(result_done_event("x"));
        assert_eq!(tool["type"], "input.text");
        assert_eq!(tool["role"], "tool");
        assert!(tool["text"].as_str().unwrap().starts_with("result done\n"));
        assert_eq!(session_end_message(), json!({"type":"session.end"}));
    }

    #[test]
    fn session_context_block_formatting_injected_clock() {
        use chrono::TimeZone;
        // 2026-12-09 was a Wednesday. Naive local time keeps the test
        // independent of the host timezone; the name/locale are injected.
        let naive = chrono::NaiveDateTime::parse_from_str("2026-12-09T14:32:05", "%Y-%m-%dT%H:%M:%S")
            .unwrap();
        let now = chrono::Local
            .from_local_datetime(&naive)
            .single()
            .expect("unambiguous local time");
        let block = session_context_block(now, "Europe/London", "en-GB");
        assert!(block.contains("Wednesday, December 9, 2026"), "{block}");
        assert!(block.contains("14:32:05"), "{block}");
        assert!(block.contains("Europe/London"), "{block}");
        assert!(block.contains("en-GB"), "{block}");
        assert!(block.contains("`delegate`"), "{block}");
        assert!(block.contains("user's computer"), "{block}");
    }

    #[test]
    fn session_context_appends_without_replacing_prompt() {
        // `instructions_with_session_context` uses the live clock; only the
        // append/preserve contract is clock-independent.
        let combined = instructions_with_session_context("BASE PROMPT");
        assert!(combined.starts_with("BASE PROMPT\n\nCurrent context"), "{combined}");
        assert!(instructions_with_session_context("  ").starts_with("Current context"));
    }

    #[test]
    fn session_instructions_delegation_first_prompt_intact_context_last() {
        use chrono::TimeZone;
        let naive = chrono::NaiveDateTime::parse_from_str("2026-12-09T14:32:05", "%Y-%m-%dT%H:%M:%S")
            .unwrap();
        let now = chrono::Local.from_local_datetime(&naive).single().unwrap();
        let out = session_instructions("BASE PROMPT", now, "Europe/London", "en-GB");
        assert!(out.starts_with(DELEGATION_BLOCK), "{out}");
        assert!(out.contains("\n\nBASE PROMPT\n\n"), "{out}");
        assert!(out.ends_with(&session_context_block(now, "Europe/London", "en-GB")), "{out}");
        assert!(out.find(DELEGATION_BLOCK).unwrap() < out.find("BASE PROMPT").unwrap());
        assert!(out.find("BASE PROMPT").unwrap() < out.find("Current context").unwrap());
        assert!(out.contains("`delegate`"), "{out}");
        assert!(out.contains("You control the computer only through `delegate`"), "{out}");
        let empty = session_instructions("", now, "UTC", "en-US");
        assert!(empty.starts_with(DELEGATION_BLOCK));
        assert!(empty.contains("Current context"));
    }

    #[test]
    fn session_instructions_delegation_block_length_and_tool_name() {
        assert!(DELEGATION_BLOCK.len() <= 900, "{}", DELEGATION_BLOCK.len());
        assert!(DELEGATION_BLOCK.contains("MUST call the `delegate` tool"));
        assert!(DELEGATION_BLOCK.contains("<tool_response>"));
        assert!(DELEGATION_BLOCK.contains("background agent"));
        assert!(DELEGATION_BLOCK.contains("small talk"));
        assert!(DELEGATION_BLOCK.contains("Never claim"));
        assert!(DELEGATION_BLOCK.lines().count() <= 6);
    }

    #[test]
    fn lag_tracker_sustain_window_recovery_and_ignore_non_numeric() {
        use std::time::Instant;
        let t0 = Instant::now();
        let mut tracker = LagTracker::new(2_000);
        // No server frame yet: never a false fallback.
        tracker.set_sent_frames(100);
        assert_eq!(tracker.lag_ms(), 0);
        assert!(tracker.update(t0).is_none());

        for bad in [
            json!({"frame":"12"}),
            json!({"frame":12.5}),
            json!({"frame":null}),
            json!({"frame":true}),
            json!({"type":"stats"}),
        ] {
            tracker.note_event(&bad);
        }
        assert_eq!(tracker.lag_ms(), 0, "non-numeric frame accepted");

        tracker.note_event(&json!({"type":"stats","frame":0}));
        assert_eq!(tracker.lag_ms(), 8_000);
        assert!(tracker.update(t0).is_none());
        assert!(tracker.update(t0 + Duration::from_secs(9)).is_none());
        assert_eq!(tracker.update(t0 + Duration::from_secs(10)), Some(8));

        // Recovery: server catches up, sustain window resets.
        tracker.note_event(&json!({"frame":100}));
        assert_eq!(tracker.lag_ms(), 0);
        assert!(tracker.update(t0 + Duration::from_secs(11)).is_none());
        tracker.set_sent_frames(200);
        tracker.note_event(&json!({"frame":101}));
        assert_eq!(tracker.lag_ms(), 7_920);
        assert!(tracker.update(t0 + Duration::from_secs(20)).is_none());
        assert_eq!(tracker.update(t0 + Duration::from_secs(30)), Some(7));
    }

    #[test]
    fn lag_tracker_real_time_stats_interval_never_falls_back() {
        use std::time::Instant;
        let t0 = Instant::now();
        // A deliberately low configured threshold is still floored to the
        // 25-frame stats interval (25 * 80 ms + 1 s = 3 s).
        let mut tracker = LagTracker::new(2_000);
        for sent in 1..=750u64 {
            tracker.set_sent_frames(sent);
            let now = t0 + Duration::from_millis(sent * 80);
            if sent % 25 == 0 {
                tracker.note_event(&json!({"type":"stats","frame":sent}));
            }
            assert!(
                tracker.update(now).is_none(),
                "false fallback at sent={sent} frame={sent}"
            );
        }
        assert_eq!(tracker.lag_ms(), 0);
    }

    #[test]
    fn lag_tracker_two_x_slow_server_falls_back_after_sustain() {
        use std::time::Instant;
        let t0 = Instant::now();
        let mut tracker = LagTracker::new(2_000);
        let mut reported = 0u64;
        for sent in 1..=400u64 {
            tracker.set_sent_frames(sent);
            let now = t0 + Duration::from_millis(sent * 80);
            // Server processes one frame every 160 ms, reports every 25.
            let processed = sent / 2;
            let report_at = processed / 25 * 25;
            if report_at > reported {
                reported = report_at;
                tracker.note_event(&json!({"type":"stats","frame":reported}));
            }
            if let Some(seconds) = tracker.update(now) {
                let after_secs = now.duration_since(t0).as_secs();
                assert!(
                    (14..=18).contains(&after_secs),
                    "fell back at the wrong time: {after_secs}s"
                );
                assert!(seconds > 0, "lag seconds must be whole and positive");
                return;
            }
        }
        panic!("2x slow server never triggered the lag fallback");
    }

    #[test]
    fn tz_and_locale_resolution() {
        let link = Path::new("/var/db/timezone/zoneinfo/Europe/Paris");
        assert_eq!(
            resolve_tz_name(Some("America/New_York"), Some(link), "UTC+01:00"),
            "America/New_York"
        );
        assert_eq!(
            resolve_tz_name(Some(":/usr/share/zoneinfo/Asia/Tokyo"), None, "UTC+09:00"),
            "Asia/Tokyo"
        );
        assert_eq!(resolve_tz_name(None, Some(link), "UTC+01:00"), "Europe/Paris");
        assert_eq!(
            resolve_tz_name(Some("bogus tz!"), None, "UTC-05:00"),
            "UTC-05:00"
        );
        assert_eq!(normalize_locale("en_US.UTF-8").as_deref(), Some("en-US"));
        assert_eq!(normalize_locale("de_DE@euro").as_deref(), Some("de-DE"));
        assert_eq!(normalize_locale(""), None);
        assert_eq!(normalize_locale("x"), None);
    }

    #[test]
    fn events_required_fields_and_unknown_ignored() {
        assert_eq!(
            parse_event(json!({"type":"reply.started"})),
            Some(AmphionEvent::ReplyStarted)
        );
        assert_eq!(
            parse_event(json!({"type":"reply.text","delta":"hel"})),
            Some(AmphionEvent::ReplyText {
                delta: "hel".into()
            })
        );
        assert_eq!(
            parse_event(json!({"type":"reply.done","reason":"yield","text":"x"})),
            Some(AmphionEvent::ReplyDone {
                reason: "yield".into(),
                text: "x".into()
            })
        );
        assert_eq!(
            parse_event(json!({"type":"yield","prob":0.25})),
            Some(AmphionEvent::Yield { prob: 0.25 })
        );
        assert_eq!(
            parse_event(json!({"type":"tool_call","name":"memory","arguments":{},"text":"x"})),
            Some(AmphionEvent::ToolCall {
                name: "memory".into(),
                arguments: json!({}),
                text: "x".into()
            })
        );
        assert!(matches!(
            parse_event(json!({"type":"stats"})),
            Some(AmphionEvent::Stats { .. })
        ));
        assert!(matches!(
            parse_event(json!({"type":"error","message":"x"})),
            Some(AmphionEvent::Error { .. })
        ));
        assert_eq!(parse_event(json!({"type":"wat"})), None);
        assert_eq!(
            parse_event(json!({"type":"reply.text","text":"x"})).unwrap(),
            AmphionEvent::ReplyText { delta: "".into() }
        );
    }

    #[test]
    fn arguments_accept_object_or_json_string_invalid_never_parses() {
        assert_eq!(parse_arguments(&json!({"a":1})), Some(json!({"a":1})));
        assert_eq!(parse_arguments(&json!(r#"{"a":1}"#)), Some(json!({"a":1})));
        assert_eq!(parse_arguments(&json!(r#"{"a":1"#)), None);
        assert_eq!(parse_arguments(&json!(r#"[1]"#)), None);
        assert_eq!(parse_arguments(&json!(r#""x""#)), None);
        assert_eq!(parse_arguments(&json!("[]")), None);
        assert_eq!(parse_arguments(&json!(1)), None);
        assert_eq!(parse_arguments(&json!(null)), None);
    }

    #[test]
    fn delegate_schema_strict_task_interrupt_cancel() {
        let ok = json!({"text":"do this","kind":"task"});
        assert_eq!(
            parse_delegate(&ok),
            Some(DelegateRequest {
                text: "do this".into(),
                kind: DelegateKind::Task
            })
        );
        let as_string = json!(r#"{"text":"x","kind":"interrupt"}"#);
        assert_eq!(
            parse_delegate(&as_string).unwrap().kind,
            DelegateKind::Interrupt
        );
        assert_eq!(
            parse_delegate(&json!(r#"{"text":"x","kind":"cancel"}"#))
                .unwrap()
                .kind,
            DelegateKind::Cancel
        );
        for bad in [
            json!({}),
            json!({"text":"","kind":"task"}),
            json!({"text":"   ","kind":"task"}),
            json!({"text":"x"}),
            json!({"text":"x","kind":"bogus"}),
            json!({"kind":"task"}),
            json!({"text":"x","kind":1}),
            json!({"text":1,"kind":"task"}),
            json!({"text":"x","kind":"task","extra":true}),
        ] {
            assert!(
                parse_delegate(&bad).is_none(),
                "invalid args accepted: {bad}"
            );
        }
        // JSON-string object with invalid kind rejected.
        assert!(parse_delegate(&json!(r#"{"text":"x","kind":"bogus"}"#)).is_none());
        assert!(parse_delegate(&json!(r#"not json"#)).is_none());
    }

    #[test]
    fn memory_schema_strict_add_remove_squash_exact_match() {
        assert_eq!(
            parse_memory(&json!({"op":"add","text":"  hello \n world  "})),
            Some(MemoryRequest {
                op: MemoryOp::Add,
                text: "  hello \n world  ".into()
            })
        );
        assert_eq!(squash_ws("  hello \n\t world  "), "hello world");
        assert!(parse_memory(&json!({"op":"add","text":"   "})).is_none());
        assert!(parse_memory(&json!({"op":"remove","text":""})).is_none());
        assert!(parse_memory(&json!({"op":"remove","text":"   "})).is_some()); // remove matches exactly listed
        assert!(parse_memory(&json!({"op":"forget","text":"x"})).is_none());
        assert!(parse_memory(&json!({"op":"add","text":1})).is_none());
        assert!(parse_memory(&json!({"op":"add","text":"x","extra":true})).is_none());
        assert!(parse_memory(&json!(r#"{"op":"add","text":"x"}"#)).is_some());

        let mut memories = vec!["keep".to_string()];
        assert!(memory_add(&mut memories, "  hello \n world "));
        assert_eq!(memories, vec!["keep", "hello world"]);
        let mut memories = vec!["hello world".to_string()];
        assert!(!memory_add(&mut memories, " hello   world ")); // duplicate after squashing
        assert!(memory_remove(&mut memories, "hello world"));
        assert!(!memory_remove(&mut memories, "hello world"));
    }

    #[test]
    fn memory_add_squash_remove_exactly_listed_persistent_json() {
        let dir = tempdir();
        let store = MemoryStore::new(&dir);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert!(store.add("  hello \n world  ").await.unwrap());
            assert!(!store.add("hello world").await.unwrap()); // already listed squashed
            assert_eq!(store.list().await.unwrap(), vec!["hello world"]);
            assert!(!store.remove("hello").await.unwrap());
            assert!(!store.remove("hello world ").await.unwrap());
            assert!(!store.remove(" hello world").await.unwrap());
            assert!(store.remove("hello world").await.unwrap());
            assert!(store.list().await.unwrap().is_empty());
        });
        assert_eq!(
            memories_path(&dir),
            dir.join("amphion").join("memories.json")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clip_result_chars_keeps_both_ends_middle_omitted() {
        let short = "x".repeat(RESULT_LIMIT_CHARS);
        assert_eq!(clip_result(&short), short);
        let long = format!(
            "{}MIDDLE{}",
            "a".repeat(RESULT_LIMIT_CHARS),
            "z".repeat(RESULT_LIMIT_CHARS)
        );
        let clipped = clip_result(&long);
        assert!(
            clipped.chars().count() <= RESULT_LIMIT_CHARS,
            "{}",
            clipped.chars().count()
        );
        assert!(clipped.contains(RESULT_MIDDLE_OMITTED));
        assert!(clipped.starts_with("aaa"));
        assert!(clipped.ends_with("zzz"));
        assert!(!clipped.contains("MIDDLE"));
        let unicode = "é".repeat(RESULT_LIMIT_CHARS + 10);
        let clipped_unicode = clip_result(&unicode);
        assert!(clipped_unicode.chars().count() <= RESULT_LIMIT_CHARS);
        // no byte slicing panic / mojibake
        assert!(clipped_unicode.is_char_boundary(clipped_unicode.len()));
        assert_eq!(clipResult(&long), clipped);
    }

    #[test]
    fn result_events_exact_forms_and_done_fallback() {
        assert_eq!(progress_event("working"), "progress\nworking");
        assert_eq!(result_done(""), "result done\nDone.");
        assert_eq!(result_done("   \n"), "result done\nDone.");
        assert_eq!(result_done("answer"), "result done\nanswer");
        assert_eq!(result_done_event("answer"), "result done\nanswer");
        assert_eq!(resultDoneEvent("answer"), "result done\nanswer");
    }

    #[test]
    fn result_done_fallback_literal() {
        assert_eq!(result_done(""), "result done\nDone.");
        assert_eq!(result_done_event(""), "result done\nDone.");
    }

    #[test]
    fn result_failed_and_stopped_exact_forms() {
        assert_eq!(RESULT_FAILED_EVENT, "result failed");
        assert_eq!(result_failed(""), RESULT_FAILED_EVENT);
        assert_eq!(result_failed("   "), RESULT_FAILED_EVENT);
        assert_eq!(result_failed("no provider"), "result failed\nno provider");
        assert_eq!(RESULT_STOPPED_EVENT, "result stopped");
        assert_eq!(result_stopped(), "result stopped");
    }

    #[test]
    fn event_head_matches_contract_lines() {
        assert!(event_head("progress"));
        assert!(event_head("result done"));
        assert!(event_head("result failed"));
        assert!(event_head("result stopped"));
        assert!(event_head("[USER TEXT #1 SUMMARY]"));
        assert!(event_head("[USER TEXT #123 SUMMARY]"));
        assert!(!event_head("progress\nx"));
        assert!(!event_head("result done\nx"));
        assert!(!event_head("[USER TEXT #x SUMMARY]"));
        assert_eq!(
            EVENT_HEAD,
            r"^(?:progress|result (?:done|failed|stopped)|\[USER TEXT #\d+ SUMMARY\])$"
        );
    }

    #[test]
    fn contract_required_protocol_builtins_and_pinned_v5_1() {
        use sha2::{Digest, Sha256};
        // Pinned fixture committed in-repo; missing/drifted fixture fails,
        // never silently skips.
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/amphion/frontend_contract.json");
        let bytes = std::fs::read(&source)
            .unwrap_or_else(|e| panic!("pinned frontend_contract fixture {}: {e}", source.display()));
        let included = include_str!("../tests/fixtures/amphion/frontend_contract.json");
        assert_eq!(included.as_bytes(), bytes.as_slice());
        assert_eq!(
            format!("{:x}", Sha256::digest(&bytes)),
            "53f92ba03c80a2eb273121f01ee0045940c95e520ea894e04bcaca3014ddd952",
            "pinned frontend_contract.json file sha256 drifted"
        );
        let dir = tempdir();
        std::fs::copy(&source, contract_path(&dir)).unwrap();
        let contract = Contract::load(&dir).unwrap();
        assert_eq!(contract.protocol(), PROTOCOL_DUPLEX_V5_1);
        assert_eq!(
            contract.raw()["sha256"].as_str().unwrap_or(""),
            "2d66759e17302a24a1e2e49dd340a1fed9862adac5d4de259932c68c8ecd57ab"
        );
        let names: Vec<&str> = contract
            .tool_schemas()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&DELEGATE_TOOL));
        assert!(names.contains(&MEMORY_TOOL));
        assert!(contract.system_prompt().len() > 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "requires Apple Silicon and full AmphionLive packs"]
    fn amphion_live_real_pack_smoke() {
        assert!(
            amphion_platform_available(),
            "AmphionLive needs an Apple Silicon Mac"
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let app_data_dir = crate::config::app_data_dir();
            let cfg = crate::config::XenonConfig::default();
            let size = cfg.amphion_size.as_str();
            let component_id = cfg.amphion_size.component_id();
            let roots = crate::pack::PackRoots::production();
            let manifest = crate::pack_remote::effective_manifest();
            for id in [
                AMPHION_RUNTIME_COMPONENT,
                component_id.as_str(),
                AMPHION_TALKER_COMPONENT,
            ] {
                let comp = crate::pack::find_component(&manifest, id)
                    .unwrap_or_else(|| panic!("missing {id}"));
                let installed = crate::pack::is_installed_cached(
                    comp,
                    &roots,
                    &crate::pack::verify_cache_path(),
                );
                assert!(installed, "{id} not installed");
            }

            let models_amphion = app_data_dir.join("models").join("amphion");
            let runtime_root = models_amphion.join(AMPHION_RUNTIME_COMPONENT);
            let python_bin = runtime_root.join("python").join("bin");
            let python = python_bin.join("python");
            let run_wav = runtime_root.join("mac").join("run_wav.py");
            assert!(run_wav.is_file(), "mac/run_wav.py missing from amphion-rt");

            let bundle_dir = crate::pack::find_component(&manifest, &component_id)
                .map(|comp| crate::pack::target_path(comp, &roots))
                .unwrap_or_else(|| models_amphion.join(&component_id));
            let _contract = Contract::load(&bundle_dir).unwrap();

            let python_bin = runtime_root.join("python").join("bin");
            assert!(
                python_bin.join("python").is_file() || python_bin.join("python3").is_file(),
                "{} missing python/bin/python",
                AMPHION_RUNTIME_COMPONENT
            );
            assert!(
                runtime_root.join("site-packages").is_dir(),
                "amphion-rt/site-packages missing"
            );
            assert!(
                runtime_root.join("mac").is_dir(),
                "amphion-rt/mac missing"
            );
            assert!(
                runtime_root
                    .join(AMPHION_RUNTIME_UPSTREAM_REV)
                    .is_file(),
                "amphion-rt/{} missing (pinned upstream commit)",
                AMPHION_RUNTIME_UPSTREAM_REV
            );
            assert_eq!(
                std::fs::read_to_string(runtime_root.join(AMPHION_RUNTIME_UPSTREAM_REV))
                    .unwrap_or_default()
                    .trim(),
                "7899b258321d95526f1df1a522b6e7b46c6a081d",
                "pinned upstream rev drifted inside amphion-rt"
            );
            let mx_check = tokio::process::Command::new(&python)
                .args(["-c", "import mlx.core as mx; print(mx.default_device())"])
                .current_dir(&runtime_root)
                .env_clear()
                .env("PYTHONHOME", runtime_root.join("python"))
                .env("PYTHONPATH", runtime_root.join("site-packages"))
                .env("PYTHONNOUSERSITE", "1")
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .env("PATH", format!("{}:/usr/bin:/bin", python_bin.display()))
                .env("HF_HUB_OFFLINE", "1")
                .env("TRANSFORMERS_OFFLINE", "1")
                .output()
                .await
                .unwrap();
            let stderr = String::from_utf8_lossy(&mx_check.stderr);
            assert!(
                mx_check.status.success(),
                "mx.default_device failed: {stderr}"
            );
            println!(
                "mx.default_device={}",
                String::from_utf8_lossy(&mx_check.stdout).trim()
            );

            let server = AmphionServer::start(&app_data_dir, size).await.unwrap();
            server.kill().await;
        });
    }

    /// Pack layout pin: the relative paths spawned against, so
    /// `scripts/build-amphion-runtime.sh` cannot drift from what the app
    /// expects (`amphion-rt/python/bin/python`, `PYTHONHOME=…/python`,
    /// `PYTHONPATH=…/site-packages`, CWD `amphion-rt`, module
    /// `amphionlive_mlx.server`, `mac/run_wav.py`, `UPSTREAM_REV`).
    #[test]
    fn amphion_rt_pack_layout_relative_paths_pinned() {
        let runtime_root = Path::new("models").join("amphion").join(AMPHION_RUNTIME_COMPONENT);
        assert_eq!(
            runtime_root.join("python").join("bin").join("python"),
            Path::new("models/amphion/amphion-rt/python/bin/python")
        );
        assert_eq!(
            runtime_root.join("python").join("bin").join("python3"),
            Path::new("models/amphion/amphion-rt/python/bin/python3")
        );
        assert_eq!(
            runtime_root.join("python"),
            Path::new("models/amphion/amphion-rt/python")
        );
        assert_eq!(
            runtime_root.join("site-packages"),
            Path::new("models/amphion/amphion-rt/site-packages")
        );
        assert_eq!(
            runtime_root.join("mac").join("run_wav.py"),
            Path::new("models/amphion/amphion-rt/mac/run_wav.py")
        );
        assert_eq!(
            runtime_root.join(AMPHION_RUNTIME_UPSTREAM_REV),
            Path::new("models/amphion/amphion-rt/UPSTREAM_REV")
        );
        assert_eq!(AMPHION_SERVER_MODULE, "amphionlive_mlx.server");
        assert_eq!(AMPHION_RUNTIME_COMPONENT, "amphion-rt");
    }

    #[test]
    fn output_pcm_resampled_to_sink_rate_actual_output_sample_rate() {
        // Stereo? PCM patches are mono PCM16. Use a short sine-ish patch.
        let pcm = f32_to_pcm16(&[0.0, 0.5, -0.5, 0.0]);
        let samples = output_patch_to_sink_samples(&pcm, 24_000, 48_000);
        assert!(!samples.is_empty());
        assert!(samples.iter().all(|v| v.is_finite()));
        let same = output_patch_to_sink_samples(&pcm, 48_000, 48_000);
        assert_eq!(same.len(), pcm.len() / 2);
    }
}
