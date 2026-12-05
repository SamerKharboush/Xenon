//! Reflex tier T1 (spec §4.4): a tiny local model proposes one tool call, and
//! a pure `decide()` accepts it or escalates to the thinker (T2).
//!
//! The request is deliberately narrow: the [`REFLEX_SET`] tools (schemas taken
//! from the real `tools.rs` registry, never duplicated here) plus a synthetic
//! `escalate`, `tool_choice = "required"`, temperature 0, 128 tokens,
//! logprobs + top_logprobs 3 — and **non-streaming**, because llama-server
//! b12977 rejects `logprobs` + `tools` + `stream` together.
//!
//! The system prompt and tool list are byte-stable across calls (and identical
//! to the engine warm-up request) so llama-server's prompt cache always hits;
//! only the utterance is new. `prefix_stable` guards that invariant.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::config::XenonConfig;
use crate::events::{ToolCall, ToolResult};
use crate::provider::{ChatMessage, ChatRequest, ChatRole, OpenAICompatProvider, Provider, TokenLogprob};
use crate::tools::{tools_to_schemas, Tool};

/// Tools the reflex model may call. Web tools and MCP are T2-only.
pub const REFLEX_SET: &[&str] = &[
    "open",
    "switch_app",
    "hotkey",
    "press_keys",
    "type_text",
    "scroll",
    "wait",
    "frontmost_app",
    "list_windows",
    "remember",
    "done",
    // Built-in Mail.app read-only check (spec §7: only `mail_unread`).
    "mail_unread",
];

/// Synthetic tool the model calls to hand the turn to the thinker.
pub const ESCALATE_TOOL: &str = "escalate";
/// Reflex step budget (E7).
pub const MAX_STEPS: usize = 2;
/// Spoken when the daily escalation cap is reached (spec §4.5).
pub const CAP_MESSAGE: &str =
    "I've hit today's limit for the big model — I'll keep it quick, or raise the limit in Settings.";

/// Speed (0) .. quality (1) → E3 confidence threshold 0.3..0.8.
pub fn quality_to_confidence(q: f32) -> f32 {
    0.3 + 0.5 * q.clamp(0.0, 1.0)
}

/// Speed (0) .. quality (1) → E5 word limit 35..15.
pub fn quality_to_word_limit(q: f32) -> usize {
    (35.0 - 20.0 * q.clamp(0.0, 1.0)).round() as usize
}

/// E3 threshold for *cfg* (the quality slider is the single knob).
pub fn confidence(cfg: &XenonConfig) -> f32 {
    quality_to_confidence(cfg.reflex_quality)
}

/// E5 word ceiling for *cfg*.
pub fn word_limit(cfg: &XenonConfig) -> usize {
    quality_to_word_limit(cfg.reflex_quality)
}

fn escalate_schema() -> Value {
    json!({
    "type": "object",
    "properties": {
        "reason": {
            "type": "string",
            "enum": ["needs_vision", "multi_step", "knowledge", "unsure", "other"],
            "description": "Why the tiny model cannot handle this."
        }
    },
    "required": ["reason"]
    })
}

/// The byte-stable system prompt. Never interpolate anything time- or
/// turn-varying into it: the prefix cache keys on these exact bytes.
pub const REFLEX_SYSTEM: &str = "You are Xenon's reflex controller, a tiny fast model.\n\
Answer with exactly one tool call and nothing else. Pick the single tool that\n\
does what the user asked. If the request needs vision, several steps, outside\n\
knowledge, or you are unsure, call escalate with a reason instead.\n\
For type_text, type into the field that already has focus; never name a target.\n\
Call done with a short summary when the task is finished.";

/// Per-model extra body. Qwen3 and LFM3 think by default, which burns the
/// 128-token budget on reasoning; both accept `enable_thinking: false`.
/// Unknown models get `None` (no extra fields).
pub fn thinking_off(model_id: &str) -> Option<Value> {
    let id = model_id.to_ascii_lowercase();
    (id.starts_with("qwen3") || id.starts_with("lfm3"))
        .then(|| json!({ "chat_template_kwargs": { "enable_thinking": false } }))
}

/// The reflex tool schemas: the real registry filtered by [`REFLEX_SET`], plus
/// `escalate`. Filtering (not re-declaring) keeps one source of truth.
pub fn schemas(tools: &[Box<dyn Tool>]) -> Vec<crate::provider::ToolSchema> {
    let mut out: Vec<crate::provider::ToolSchema> = tools_to_schemas(tools)
        .into_iter()
        .filter(|s| REFLEX_SET.contains(&s.name.as_str()))
        .collect();
    // Keep REFLEX_SET order so the serialized tool list is byte-stable even if
    // the registry order ever changes.
    out.sort_by_key(|s| REFLEX_SET.iter().position(|n| *n == s.name).unwrap_or(usize::MAX));
    out.push(crate::provider::ToolSchema {
        name: ESCALATE_TOOL.to_string(),
        description: "Hand the turn to the bigger thinker model.".to_string(),
        parameters: escalate_schema(),
    });
    out
}

/// The full non-streaming reflex request. `messages` = `[system, user]`; the
/// system message and tools are the cacheable prefix.
pub fn request(model: &str, model_id: &str, tools: &[Box<dyn Tool>], utterance: &str) -> ChatRequest {
    ChatRequest {
        model: model.to_string(),
        messages: vec![
            ChatMessage::text(ChatRole::System, REFLEX_SYSTEM),
            ChatMessage::text(ChatRole::User, utterance.to_string()),
        ],
        tools: Some(schemas(tools)),
        stream: false,
        temperature: Some(0.0),
        // Perf (issue #7): the reflex reply is one small tool call; 64 tokens
        // is plenty and halves the worst-case generation time on the Xeon.
        max_tokens: Some(64),
        tool_choice: Some(json!("required")),
        response_format: None,
        logprobs: Some(true),
        top_logprobs: Some(3),
        extra_body: thinking_off(model_id),
    }
}

/// One warm-up request: the exact reflex prefix (system + REFLEX_SET + real
/// tool schemas + chat_template_kwargs) with a fixed neutral user message and
/// max_tokens 1, so the prefix cache is filled before the first real call.
pub async fn warmup(
    provider: &dyn Provider,
    model: &str,
    model_id: &str,
    tools: &[Box<dyn Tool>],
) {
    let mut req = request(model, model_id, tools, "warm up");
    req.max_tokens = Some(1);
    let _ = provider.chat_response(req).await;
}

/// Why a turn escalates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    NeedsVision,
    MultiStep,
    Knowledge,
    Unsure,
    Other,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::NeedsVision => "needs_vision",
            Reason::MultiStep => "multi_step",
            Reason::Knowledge => "knowledge",
            Reason::Unsure => "unsure",
            Reason::Other => "other",
        }
    }

    fn from_str(s: &str) -> Reason {
        match s {
            "needs_vision" => Reason::NeedsVision,
            "multi_step" => Reason::MultiStep,
            "knowledge" => Reason::Knowledge,
            "unsure" => Reason::Unsure,
            _ => Reason::Other,
        }
    }
}

/// The verdict over one reflex step.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Accept(ToolCall),
    Escalate(Reason),
}

/// E5 lexical cues: outside knowledge or heavy reasoning the tiny model will
/// botch. Word-boundary matched, case-insensitive.
const E5_CUES: &[&str] = &[
    "think", "plan", "figure out", "research", "why", "compare", "write", "explain",
    "summarize", "summarise", "translate", "calculate", "code", "debug", "analyze",
    "analyse", "decide", "should i", "what is", "what are", "who is", "how does",
    "how do", "when did", "where is", "news", "weather", "stock", "price",
];

/// E6 vision cues: grounding needs the VLM.
const E6_CUES: &[&str] = &["click", "drag", "look", "see", "show me", "find the button"];

/// E5 word-count ceiling at the default quality (0.5). The live value comes
/// from [`word_limit`]; kept as documentation of the default.
#[allow(dead_code)]
const E5_MAX_WORDS: usize = 25;

/// One reflex step's outcome, as handed to [`decide`].
#[derive(Debug, Clone)]
pub struct Step<'a> {
    pub utterance: &'a str,
    pub response: &'a crate::provider::ChatResponse,
    /// 1-based step index for this turn.
    pub index: usize,
    /// Result of the tool this step proposed, if it was executed (E4).
    pub tool_result: Option<&'a ToolResult>,
    /// Result of the post-action `frontmost_app` check (E4), when run.
    pub verify: Option<&'a str>,
    pub cfg: &'a XenonConfig,
}

/// `decide()` — E1–E8, in order. Pure: no I/O, no clock.
pub fn decide(step: &Step<'_>) -> Decision {
    let resp = step.response;

    // E7: over budget.
    if step.index > MAX_STEPS {
        return Decision::Escalate(Reason::MultiStep);
    }

    // E1: explicit escalate, or prose instead of a tool call.
    let Some(call) = resp.tool_calls.first() else {
        return Decision::Escalate(Reason::Unsure);
    };
    if call.name == ESCALATE_TOOL {
        let reason = call
            .args
            .get("reason")
            .and_then(|v| v.as_str())
            .map(Reason::from_str)
            .unwrap_or(Reason::Unsure);
        return Decision::Escalate(reason);
    }

    // E2: unknown tool. (Unparseable args / schema-invalid never reach here:
    // the provider yields `Value::Null` and the executor rejects them, which
    // is E4; the one cheap retry lives in `attempt`.)
    if !REFLEX_SET.contains(&call.name.as_str()) {
        return Decision::Escalate(Reason::Other);
    }

    // E3: low confidence over the tool-name + enum/arg tokens.
    if !resp.logprobs.is_empty() {
        if let Some(p) = min_prob(&resp.logprobs, call) {
            if p < confidence(step.cfg) {
                return Decision::Escalate(Reason::Unsure);
            }
        }
    }

    // E4: tool error, failed verification, or a post-open frontmost mismatch.
    if let Some(r) = step.tool_result {
        if r.is_error {
            return Decision::Escalate(Reason::Other);
        }
    }
    if let Some(front) = step.verify {
        let want = call
            .args
            .get("app_or_file_or_url")
            .or_else(|| call.args.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !want.is_empty() && !fuzzy_app(want, front) {
            return Decision::Escalate(Reason::Other);
        }
    }

    // E5: lexical cues / length / chained clauses.
    if let Some(r) = e5(step.utterance, step.cfg) {
        return Decision::Escalate(r);
    }

    // E6: vision.
    if e6(step.utterance, call) {
        return Decision::Escalate(Reason::NeedsVision);
    }

    // E8: intent/tool consistency. The tiny model sometimes picks a plausible
    // but wrong tool (e.g. `type_text` for "open Safari", which would type
    // "Safari" into the focused field). Accept a tool only when the utterance
    // carries a verb/word that matches that tool's purpose; otherwise escalate.
    if !e8(step.utterance, &call.name) {
        return Decision::Escalate(Reason::Unsure);
    }

    Decision::Accept(call.clone())
}

/// Cheap lexical pre-check (perf, issue #7): E5/E6 cues BEFORE the reflex
/// model is called. `Some` = escalate immediately, no T1 call.
pub fn precheck(text: &str, cfg: &XenonConfig) -> Option<Reason> {
    if let Some(r) = e5(text, cfg) {
        return Some(r);
    }
    if e6_text(text) {
        return Some(Reason::NeedsVision);
    }
    None
}

/// E6 text-only half: vision verbs (the `type_text`-with-target half needs the
/// chosen tool and stays in `decide`).
fn e6_text(text: &str) -> bool {
    let norm = crate::voice::normalize_text(text);
    E6_CUES.iter().any(|c| contains_phrase(&norm, c))
}

/// E8: does the utterance contain a cue that matches *tool*? Word-boundary,
/// are always allowed (no lexical cue needed).
fn e8(utterance: &str, tool: &str) -> bool {
    let u = utterance.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| contains_word(&u, w));
    match tool {
        "type_text" => has(&["type", "write", "enter", "fill in", "fill", "say"]),
        "press_keys" | "hotkey" => {
            has(&["press", "hit", "hold", "shortcut", "key", "cmd", "command", "ctrl", "control", "alt", "option", "shift", "space", "enter", "escape", "tab"])
        }
        "open" => has(&["open", "launch", "start", "run", "show"]),
        "switch_app" => has(&["switch", "go to", "bring up", "focus"]),
        "scroll" => has(&["scroll", "page up", "page down", "up", "down"]),
        "remember" => has(&["remember", "note", "don't forget", "dont forget"]),
        _ => true,
    }
}

/// Word-boundary, case-insensitive substring test (phrase-friendly).
fn contains_word(hay: &str, needle: &str) -> bool {
    if needle.contains(' ') {
        return hay.contains(needle);
    }
    let mut start = 0;
    while let Some(pos) = hay[start..].find(needle) {
        let i = start + pos;
        let before = i == 0 || !hay.as_bytes()[i - 1].is_ascii_alphanumeric();
        let after = i + needle.len() == hay.len()
            || !hay.as_bytes()[i + needle.len()].is_ascii_alphanumeric();
        if before && after {
            return true;
        }
        start = i + needle.len();
    }
    false
}

/// Public p_min for the routing log (spec §4.6): the E3 confidence value that
/// `decide()` used for the first tool call, or `None` when there were no
/// logprobs.
pub fn p_min(resp: &crate::provider::ChatResponse) -> Option<f32> {
    let call = resp.tool_calls.first()?;
    min_prob(&resp.logprobs, call)
}

/// Minimum probability over the tokens that make up the tool name and the
/// enum/argument values. `None` when nothing matches (then E3 is skipped).
fn min_prob(logprobs: &[TokenLogprob], call: &ToolCall) -> Option<f32> {
    let mut needles: Vec<String> = vec![call.name.to_ascii_lowercase()];
    collect_strings(&call.args, &mut needles);
    let mut min: Option<f32> = None;
    for lp in logprobs {
        let tok = lp.token.trim().to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        let hit = needles.iter().any(|n| n.contains(&tok) || tok.contains(n.as_str()));
        if hit {
            let prob = lp.logprob.exp();
            min = Some(min.map_or(prob, |m: f32| m.min(prob)));
        }
    }
    min
}

fn collect_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.to_ascii_lowercase()),
        Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}

fn e5(text: &str, cfg: &XenonConfig) -> Option<Reason> {
    let norm = crate::voice::normalize_text(text);
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.len() > word_limit(cfg) {
        return Some(Reason::MultiStep);
    }
    if text.contains(',') || text.contains(';') {
        return Some(Reason::MultiStep);
    }
    let chained = [" and then ", " then ", " after that ", " and also "]
        .iter()
        .any(|c| norm.contains(c));
    if chained {
        return Some(Reason::MultiStep);
    }
    if E5_CUES.iter().any(|c| contains_phrase(&norm, c)) {
        return Some(Reason::Knowledge);
    }
    None
}

fn e6(text: &str, call: &ToolCall) -> bool {
    let norm = crate::voice::normalize_text(text);
    if E6_CUES.iter().any(|c| contains_phrase(&norm, c)) {
        return true;
    }
    // type_text with a target names an unknown field → grounding.
    call.name == "type_text" && call.args.get("target").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty())
}

fn contains_phrase(hay: &str, needle: &str) -> bool {
    hay.split_whitespace().collect::<Vec<_>>().join(" ").contains(needle)
}

/// Case-insensitive fuzzy app-name match (E4 verification).
fn fuzzy_app(want: &str, got: &str) -> bool {
    let w = want.trim().to_ascii_lowercase();
    let g = got.trim().to_ascii_lowercase();
    if w.is_empty() || g.is_empty() {
        return false;
    }
    if w == g || g.contains(&w) || w.contains(&g) {
        return true;
    }
    let budget = if w.chars().count() >= 5 { 2 } else { 1 };
    crate::voice::levenshtein(&w, &g) <= budget
}

/// One T1 round: call the model, and on an E2-shaped failure (no tool call, or
/// an unknown tool) retry once while the step budget allows. Returns the
/// response plus the 1-based step index that produced it.
pub async fn attempt(
    provider: &dyn Provider,
    req: ChatRequest,
) -> Option<(crate::provider::ChatResponse, usize)> {
    let mut last: Option<(crate::provider::ChatResponse, usize)> = None;
    for index in 1..=MAX_STEPS {
        let resp = provider.chat_response(req.clone()).await.ok()?;
        let e2 = resp
            .tool_calls
            .first()
            .map_or(true, |c| c.name != ESCALATE_TOOL && !REFLEX_SET.contains(&c.name.as_str()));
        last = Some((resp, index));
        if !e2 || index >= MAX_STEPS {
            break;
        }
    }
    last
}

/// Build the hidden `reflex-local` provider for the running engine.
pub fn provider(profile: &crate::config::ProviderProfile) -> Arc<dyn Provider> {
    Arc::new(OpenAICompatProvider::new(profile.base_url.clone(), profile.api_key.clone()))
}

/// Hand-off text for T2 so it does not redo the reflex attempt.
pub fn handoff(call: Option<&ToolCall>, result: Option<&ToolResult>, reason: Reason) -> String {
    let tried = match call {
        Some(c) => format!(
            "{} {{{}}}",
            c.name,
            c.args.as_object().map(|o| o.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(", ")).unwrap_or_default()
        ),
        None => "nothing".to_string(),
    };
    let outcome = match result {
        Some(r) if r.is_error => format!("failed: {}", r.error_message.clone().unwrap_or_default()),
        Some(r) => r.result.to_string(),
        None => "no result".to_string(),
    };
    format!("Quick model tried {tried} → {outcome}; escalated: {}", reason.as_str())
}

/// Byte-stability guard for the prefix cache: the system message and tool list
/// must not vary with the utterance.
#[allow(dead_code)]
pub fn prefix_stable(a: &ChatRequest, b: &ChatRequest) -> bool {
    let sys = |r: &ChatRequest| r.messages.first().map(|m| format!("{:?}{:?}", m.role, m.content));
    sys(a) == sys(b) && a.tools == b.tools && a.extra_body == b.extra_body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ChatResponse;

    fn cfg(conf: f32) -> XenonConfig {
        XenonConfig { reflex_confidence: conf, reflex_quality: ((conf - 0.3) / 0.5).clamp(0.0, 1.0), ..Default::default() }
    }

    fn resp(call: Option<ToolCall>, logprobs: Vec<TokenLogprob>) -> ChatResponse {
        ChatResponse { content: String::new(), logprobs, tool_calls: call.into_iter().collect(), timings: None }
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall { name: name.to_string(), args, call_id: "c".to_string() }
    }

    fn lp(token: &str, logprob: f32) -> TokenLogprob {
        TokenLogprob { token: token.to_string(), logprob, top: vec![] }
    }

    fn step<'a>(text: &'a str, r: &'a ChatResponse, idx: usize, c: &'a XenonConfig) -> Step<'a> {
        Step { utterance: text, response: r, index: idx, tool_result: None, verify: None, cfg: c }
    }

    #[test]
    fn e1_escalate_tool_and_prose() {
        let c = cfg(0.5);
        let esc = resp(Some(call(ESCALATE_TOOL, json!({"reason": "knowledge"}))), vec![]);
        assert_eq!(decide(&step("x", &esc, 1, &c)), Decision::Escalate(Reason::Knowledge));
        let prose = resp(None, vec![]);
        assert_eq!(decide(&step("x", &prose, 1, &c)), Decision::Escalate(Reason::Unsure));
    }

    #[test]
    fn e2_unknown_tool() {
        let c = cfg(0.5);
        let r = resp(Some(call("fly", json!({}))), vec![]);
        assert_eq!(decide(&step("x", &r, 1, &c)), Decision::Escalate(Reason::Other));
    }

    #[test]
    fn e3_low_confidence() {
        let c = cfg(0.5);
        let r = resp(Some(call("open", json!({"app_or_file_or_url": "Safari"}))), vec![lp("open", -0.1), lp("Safari", -1.2)]);
        assert_eq!(decide(&step("open Safari", &r, 1, &c)), Decision::Escalate(Reason::Unsure));
        // No logprobs → E3 skipped, accept.
        let r2 = resp(Some(call("open", json!({"app_or_file_or_url": "Safari"}))), vec![]);
        assert!(matches!(decide(&step("open Safari", &r2, 1, &c)), Decision::Accept(_)));
    }

    #[test]
    fn e4_tool_error_and_verify_mismatch() {
        let c = cfg(0.5);
        let r = resp(Some(call("open", json!({"app_or_file_or_url": "Safari"}))), vec![]);
        let bad = ToolResult { call_id: "c".into(), result: json!({}), is_error: true, error_message: Some("boom".into()), image: None };
        let mut s = step("open Safari", &r, 1, &c);
        s.tool_result = Some(&bad);
        assert_eq!(decide(&s), Decision::Escalate(Reason::Other));

        let ok = ToolResult { call_id: "c".into(), result: json!({}), is_error: false, error_message: None, image: None };
        let mut s2 = step("open Safari", &r, 1, &c);
        s2.tool_result = Some(&ok);
        s2.verify = Some("Finder");
        assert_eq!(decide(&s2), Decision::Escalate(Reason::Other));
        s2.verify = Some("Safari");
        assert!(matches!(decide(&s2), Decision::Accept(_)));
    }

    #[test]
    fn e5_lexical_length_clauses() {
        let c = cfg(0.5);
        let r = resp(Some(call("open", json!({"app_or_file_or_url": "Safari"}))), vec![]);
        assert_eq!(decide(&step("research rust 1.90", &r, 1, &c)), Decision::Escalate(Reason::Knowledge));
        let long = "open ".to_string() + &"word ".repeat(30);
        assert_eq!(decide(&step(&long, &r, 1, &c)), Decision::Escalate(Reason::MultiStep));
        assert_eq!(decide(&step("open Safari and then close it", &r, 1, &c)), Decision::Escalate(Reason::MultiStep));
    }

    #[test]
    fn e6_vision() {
        let c = cfg(0.5);
        let r = resp(Some(call("open", json!({"app_or_file_or_url": "Safari"}))), vec![]);
        assert_eq!(decide(&step("click the blue button", &r, 1, &c)), Decision::Escalate(Reason::NeedsVision));
        let tt = resp(Some(call("type_text", json!({"text": "hi", "target": "the field"}))), vec![]);
        assert_eq!(decide(&step("type hi", &tt, 1, &c)), Decision::Escalate(Reason::NeedsVision));
    }

    #[test]
    fn e7_over_budget() {
        let c = cfg(0.5);
        let r = resp(Some(call("open", json!({"app_or_file_or_url": "Safari"}))), vec![]);
        assert_eq!(decide(&step("open Safari", &r, 3, &c)), Decision::Escalate(Reason::MultiStep));
    }

    #[test]
    fn accept_high_confidence() {
        let c = cfg(0.5);
        let r = resp(Some(call("scroll", json!({"direction": "down", "amount": 3}))), vec![lp("scroll", -0.05), lp("down", -0.2)]);
        assert!(matches!(decide(&step("scroll down", &r, 1, &c)), Decision::Accept(_)));
    }

    #[test]
    fn thinking_off_per_model() {
        assert!(thinking_off("qwen3-0.6b").is_some());
        assert!(thinking_off("Qwen3-1.7B").is_some());
        assert!(thinking_off("lfm3-1.7b").is_some());
        assert!(thinking_off("gpt-4o").is_none());
    }

    struct StubTool;
    #[async_trait::async_trait]
    impl Tool for StubTool {
        fn name(&self) -> &str { "open" }
        fn description(&self) -> &str { "open" }
        fn schema(&self) -> Value { json!({"type": "object", "properties": {}}) }
        async fn execute(&self, _a: Value) -> anyhow::Result<ToolResult> {
            Ok(ToolResult { call_id: String::new(), result: json!({}), is_error: false, error_message: None, image: None })
        }
    }

    #[test]
    fn reflex_set_contains_mail_unread() {
        assert!(REFLEX_SET.contains(&"mail_unread"));
    }

    #[test]
    fn schemas_filter_and_append_escalate() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(StubTool), Box::new(StubTool)];
        let s = schemas(&tools);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].name, "open");
        assert_eq!(s[2].name, ESCALATE_TOOL);
    }

    #[test]
    fn prefix_is_byte_stable_across_utterances() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(StubTool)];
        let a = request("m", "qwen3-0.6b", &tools, "open Safari");
        let b = request("m", "qwen3-0.6b", &tools, "scroll down");
        assert!(prefix_stable(&a, &b));
        assert_eq!(a.messages[0].content, b.messages[0].content);
    }

    #[test]
    fn warmup_prefix_matches_real_call_bytes() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(StubTool)];
        let real = request("m", "qwen3-0.6b", &tools, "open Safari");
        let mut warm = request("m", "qwen3-0.6b", &tools, "warm up");
        warm.max_tokens = Some(1);
        // Serialise and compare everything up to (not including) the user msg.
        let strip_user = |r: &ChatRequest| {
            let mut v = serde_json::to_value(r).unwrap();
            v["messages"] = json!([v["messages"][0].clone()]);
            v["max_tokens"] = json!(null);
            v
        };
        assert_eq!(strip_user(&real), strip_user(&warm));
        assert_eq!(real.tools, warm.tools);
    }

    /// Live reflex benchmark (run manually):
    /// `XENON_ENGINE_PACK=<pack.tar.gz> XENON_REFLEX_GGUF=<qwen3-0.6b.gguf>
    ///  cargo test -- --ignored live_reflex_bench --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_reflex_bench() {
        use crate::engine::{EngineManager, Status};
        let pack = std::env::var("XENON_ENGINE_PACK").expect("XENON_ENGINE_PACK");
        let gguf = std::env::var("XENON_REFLEX_GGUF").expect("XENON_REFLEX_GGUF");
        std::env::set_var("XENON_ENGINE_PACK", &pack);
        std::env::set_var("XENON_REFLEX_GGUF", &gguf);

        let cfg = XenonConfig { reflex_model: "qwen3-0.6b".to_string(), ..Default::default() };
        let cfg = std::sync::Arc::new(tokio::sync::RwLock::new(cfg));
        let mgr = EngineManager::new(None, Some(cfg.clone()));
        mgr.install("qwen3-0.6b", false).await.expect("install");
        mgr.start().await.expect("start");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
        let st = loop {
            let st = mgr.status();
            if matches!(st, Status::Running { .. } | Status::Failed { .. })
                || std::time::Instant::now() > deadline
            {
                break st;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        };
        let Status::Running { .. } = st else { panic!("engine did not start: {st}") };
        let profile = mgr.profile().await.expect("profile");
        let cfg = cfg.read().await.clone();
        let model_id = crate::engine::selected_model(Some(&cfg)).id;
        let provider = provider(&profile);

        // Stub tools (no real app opens): one per REFLEX_SET name.
        let tools: Vec<Box<dyn Tool>> = REFLEX_SET
            .iter()
            .map(|n| Box::new(NamedStub(n)) as Box<dyn Tool>)
            .collect();

        // Warm-up with the exact real prefix.
        warmup(provider.as_ref(), &profile.model, &model_id, &tools).await;

        let utterances = [
            "open Safari",
            "switch to Chrome",
            "press cmd space",
            "type hello",
            "scroll down",
            "what is the capital of France",
            "open Safari and then close it",
            "click the blue button",
            "remember my wifi password is hunter2",
            "done",
        ];
        let mut lat = Vec::new();
        for (i, u) in utterances.iter().enumerate() {
            let req = request(&profile.model, &model_id, &tools, u);
            let t = std::time::Instant::now();
            let (resp, index) = attempt(&*provider, req).await.expect("response");
            let dt = t.elapsed();
            let call = resp.tool_calls.first();
            let p = call.and_then(|c| min_prob(&resp.logprobs, c));
            let decision = decide(&Step { utterance: u, response: &resp, index, tool_result: None, verify: None, cfg: &cfg });
            let (cache_n, prompt_n) = resp
                .timings
                .as_ref()
                .map(|t| {
                    let g = |k: &str| t.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
                    (g("cache_n"), g("prompt_n"))
                })
                .unwrap_or((0, 0));
            lat.push(dt);
            eprintln!(
                "#{i:02} {u:?} -> {:?} p_min={:?} lat={dt:?} cache_n={cache_n} prompt_n={prompt_n}",
                match &decision {
                    Decision::Accept(c) => format!("accept {}", c.name),
                    Decision::Escalate(r) => format!("escalate {}", r.as_str()),
                },
                p
            );
        }
        let mut warm = lat[1..].to_vec();
        warm.sort();
        let p50 = warm[warm.len() / 2];
        eprintln!(
            "live reflex bench: cold={:?} warm_p50={p50:?} (target < 1s)",
            lat[0]
        );
        mgr.stop().await;
    }

    #[test]
    fn e8_intent_tool_consistency() {
        let c = cfg(0.5);
        let r = resp(Some(call("type_text", json!({"text": "Safari"}))), vec![]);
        // "open Safari" with type_text = escalate (would type into focused field).
        assert_eq!(decide(&step("open Safari", &r, 1, &c)), Decision::Escalate(Reason::Unsure));
        // typing verb present = accept.
        assert!(matches!(decide(&step("type Safari", &r, 1, &c)), Decision::Accept(_)));
        // open with open cue = accept.
        let ro = resp(Some(call("open", json!({"app_or_file_or_url": "Safari"}))), vec![]);
        assert!(matches!(decide(&step("open Safari", &ro, 1, &c)), Decision::Accept(_)));
        assert_eq!(decide(&step("switch to Safari", &ro, 1, &c)), Decision::Escalate(Reason::Unsure));
        // press_keys needs a key cue.
        let rk = resp(Some(call("press_keys", json!({"keys": "cmd space"}))), vec![]);
        assert!(matches!(decide(&step("press cmd space", &rk, 1, &c)), Decision::Accept(_)));
        assert_eq!(decide(&step("open Safari", &rk, 1, &c)), Decision::Escalate(Reason::Unsure));
        // scroll needs scroll cue.
        let rs = resp(Some(call("scroll", json!({"direction": "down"}))), vec![]);
        assert!(matches!(decide(&step("scroll down", &rs, 1, &c)), Decision::Accept(_)));
        // remember always ok.
        let rr = resp(Some(call("remember", json!({"text": "x"}))), vec![]);
        assert!(matches!(decide(&step("remember this", &rr, 1, &c)), Decision::Accept(_)));
    }

    #[test]
    fn quality_maps_confidence_and_word_limit() {
        assert!((quality_to_confidence(0.0) - 0.3).abs() < 1e-6);
        assert!((quality_to_confidence(1.0) - 0.8).abs() < 1e-6);
        assert!((quality_to_confidence(0.5) - 0.55).abs() < 1e-6);
        assert_eq!(quality_to_word_limit(0.0), 35);
        assert_eq!(quality_to_word_limit(1.0), 15);
        assert_eq!(quality_to_word_limit(0.5), 25);
        assert!((quality_to_confidence(2.0) - 0.8).abs() < 1e-6);
        assert_eq!(quality_to_word_limit(-1.0), 35);
    }

    #[test]
    fn e5_word_limit_follows_quality() {
        let r = resp(Some(call("open", json!({"app_or_file_or_url": "Safari"}))), vec![]);
        let text = "open ".to_string() + &"word ".repeat(19);
        let fast = XenonConfig { reflex_quality: 0.0, ..Default::default() };
        let slow = XenonConfig { reflex_quality: 1.0, ..Default::default() };
        assert!(matches!(decide(&step(&text, &r, 1, &fast)), Decision::Accept(_)));
        assert_eq!(decide(&step(&text, &r, 1, &slow)), Decision::Escalate(Reason::MultiStep));
    }

    #[test]
    fn precheck_catches_lexical_escalations_without_a_call() {
        let c = cfg(0.5);
        assert_eq!(precheck("what is the capital of France", &c), Some(Reason::Knowledge));
        assert_eq!(precheck("click the blue button", &c), Some(Reason::NeedsVision));
        assert_eq!(precheck("open Safari and then close it", &c), Some(Reason::MultiStep));
        assert_eq!(precheck("open Safari", &c), None);
        assert_eq!(precheck("scroll down", &c), None);
    }

    struct NamedStub(&'static str);
    #[async_trait::async_trait]
    impl Tool for NamedStub {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn schema(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }
        async fn execute(&self, _a: Value) -> anyhow::Result<ToolResult> {
            Ok(ToolResult { call_id: String::new(), result: json!({}), is_error: false, error_message: None, image: None })
        }
    }
}