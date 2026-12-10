use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::{Stream, StreamExt};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use crate::events::ToolCall;

pub type ChatStream = Pin<Box<dyn Stream<Item = Result<ChatChunk>> + Send>>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

/// OpenAI message content: either a plain string or a list of parts
/// (text + image_url) for vision messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl From<String> for MessageContent {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl From<&str> for MessageContent {
    fn from(s: &str) -> Self {
        Self::Text(s.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageUrl {
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: MessageContent,
}

impl ChatMessage {
    pub fn text(role: ChatRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: MessageContent::Text(content.into()),
        }
    }

    /// A user message carrying text plus an image data URI (vision input).
    pub fn user_with_image(text: impl Into<String>, data_uri: String) -> Self {
        Self {
            role: ChatRole::User,
            content: MessageContent::Parts(vec![
                ContentPart::Text { text: text.into() },
                ContentPart::ImageUrl {
                    image_url: ImageUrl { url: data_uri },
                },
            ]),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    /// Tool schemas for tool-capable models. `None` = plain chat completion.
    #[serde(default)]
    pub tools: Option<Vec<ToolSchema>>,
    pub stream: bool,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    /// OpenAI `tool_choice`: `"auto"` / `"required"` / `"none"` or a
    /// `{type:function,function:{name}}` object. Omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    /// OpenAI `response_format` (e.g. `{"type":"json_schema", …}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<Value>,
    /// Request per-token log probabilities of the chosen tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logprobs: Option<bool>,
    /// Number of top alternatives to return per token (with `logprobs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_logprobs: Option<u8>,
    /// Extra body fields merged into the request (e.g.
    /// `{"chat_template_kwargs":{"enable_thinking":false}}` for Qwen3 / LFM3,
    /// which think by default). Omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<Value>,
}

/// One token's log probability plus the top alternatives, as returned in
/// `choices[].logprobs.content[]` (OpenAI / llama-server shape).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenLogprob {
    pub token: String,
    pub logprob: f32,
    /// `(token, logprob)` pairs for the top alternatives.
    pub top: Vec<(String, f32)>,
}

/// A non-streaming completion: the text plus any per-token logprobs.
#[derive(Debug, Clone, Default)]
pub struct ChatResponse {
    pub content: String,
    /// Consumed by the reflex tier (issue #4+).
    #[allow(dead_code)]
    pub logprobs: Vec<TokenLogprob>,
    /// Complete tool calls (non-streaming responses).
    #[allow(dead_code)]
    pub tool_calls: Vec<crate::events::ToolCall>,
    /// Server-reported timings (llama-server `timings` object), when present.
    /// The engine manager reads `predicted_per_second` from here after warm-up.
    #[allow(dead_code)]
    pub timings: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Wrap tool schemas in the OpenAI wire shape: `{"type":"function","function":{…}}`.
/// Strict servers (e.g. llama.cpp) reject bare `{name,description,parameters}`
/// objects with "Missing tool type".
/// Parse `choices[].logprobs.content[]` (OpenAI / llama-server shape) into
/// `TokenLogprob`s. Missing / malformed → empty vec.
fn parse_logprobs(choice: &Value) -> Vec<TokenLogprob> {
    let Some(items) = choice["logprobs"]["content"].as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|it| {
            let token = it["token"].as_str().unwrap_or("").to_string();
            let logprob = it["logprob"].as_f64().unwrap_or(0.0) as f32;
            let top = it["top_logprobs"]
                .as_array()
                .map(|tops| {
                    tops.iter()
                        .map(|t| {
                            (
                                t["token"].as_str().unwrap_or("").to_string(),
                                t["logprob"].as_f64().unwrap_or(0.0) as f32,
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            TokenLogprob { token, logprob, top }
        })
        .collect()
}

fn tool_entries(tools: &[ToolSchema]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                }
            })
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatChunk {
    pub content: String,
    /// Complete tool calls. Streaming providers send these as fragments
    /// (`index`, partial `function.arguments`); the provider accumulates them
    /// and only emits fully-received calls here, on the final chunk.
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: Option<String>,
    /// Per-token logprobs carried on this delta; empty when the server sends
    /// none. Consumed by the reflex tier (issue #4+).
    #[allow(dead_code)]
    pub logprobs: Vec<TokenLogprob>,
}

#[async_trait]
pub trait Provider: Send + Sync {
    /// Whether this provider has any backing profile. Empty `FallbackProvider`
    /// instances exist in tests / restricted runtimes and cannot escalate.
    fn has_providers(&self) -> bool {
        true
    }

    /// Streams a chat completion. When `req.tools` is set, tool calls are
    /// delivered as complete `ToolCall`s in the final chunk.
    async fn chat_stream(&self, req: ChatRequest) -> Result<ChatStream>;
    /// Non-streaming completion (used for grounding / vision calls).
    async fn chat(&self, req: ChatRequest) -> Result<String>;
    /// Non-streaming completion with per-token logprobs. Default drops them;
    /// providers that surface logprobs override this.
    async fn chat_response(&self, req: ChatRequest) -> Result<ChatResponse> {
        Ok(ChatResponse {
            content: self.chat(req).await?,
            logprobs: Vec::new(),
            tool_calls: Vec::new(),
            timings: None,
        })
    }
}

/// A 5xx from the provider: the next fallback profile may succeed.
#[derive(Debug, thiserror::Error)]
#[error("provider server error ({status}): {body}")]
struct ServerError {
    status: u16,
    body: String,
}

/// The SSE body ended without `[DONE]` / a finish reason: a truncated answer.
#[derive(Debug, thiserror::Error)]
#[error("provider stream ended before finishing")]
struct IncompleteStream;

/// A connect error (refused / no route / DNS): the endpoint is not there, so
/// retrying the same profile with backoff only wastes seconds. The caller
/// should move straight on to the next fallback profile.
pub fn is_connect_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<reqwest::Error>()
        .map(|re| re.is_connect())
        .unwrap_or(false)
}

/// Retryable when the failure is transient: a 5xx, a read/body timeout, a
/// broken response body, a dead endpoint (which the fallback chain moves
/// past), or a stream cut off before it could finish. 4xx (bad key, bad
/// request) and parse errors are not retried.
pub fn is_retryable(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<ServerError>().is_some()
        || err.downcast_ref::<IncompleteStream>().is_some()
    {
        return true;
    }
    if let Some(re) = err.downcast_ref::<reqwest::Error>() {
        return re.is_timeout()
            || re.is_connect()
            || re.is_request()
            || re.is_decode()
            || re.is_body();
    }
    false
}

/// Same as [`is_retryable`] but for *same-provider* backoff retries: a
/// connect error is excluded, because a refused socket will still be refused
/// 200 ms later. Failing over to the next profile is immediate instead.
fn is_backoff_retryable(err: &anyhow::Error) -> bool {
    is_retryable(err) && !is_connect_error(err)
}

/// Timeouts for one provider client.
///
/// `read` is an *idle* timeout between chunks, not a total budget: a slow
/// local model (single-digit tokens/second on CPU) can legitimately spend
/// minutes on a long stream, and a total timeout kills it mid-answer.
/// `total` applies only to the small non-streaming calls (probes, planning).
#[derive(Debug, Clone, Copy)]
pub struct ProviderTimeouts {
    pub connect: Duration,
    pub read: Duration,
    pub total: Duration,
}

impl Default for ProviderTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            read: Duration::from_secs(120),
            total: Duration::from_secs(120),
        }
    }
}

/// One send lock per base URL. A single-slot llama.cpp server cannot serve
/// the planning and action calls concurrently, so every request to the same
/// endpoint (including the stream's lifetime) takes this lock.
static PROVIDER_LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

fn provider_lock(base_url: &str) -> Arc<tokio::sync::Mutex<()>> {
    let locks = PROVIDER_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    locks
        .lock()
        .unwrap()
        .entry(base_url.to_string())
        .or_default()
        .clone()
}

/// Normalize an OpenAI-compatible base URL: drop a trailing slash and append
/// `/v1` only when the URL has no path (so legacy `http://host:port` configs
/// keep working while presets that already include `/v1` or
/// `/v1beta/openai` are left untouched). The endpoint is then
/// `{base_url}/chat/completions`.
pub fn normalize_base_url(input: &str) -> String {
    let trimmed = input.trim().trim_end_matches('/');
    match reqwest::Url::parse(trimmed) {
        Ok(url) if url.path() == "/" || url.path().is_empty() => format!("{trimmed}/v1"),
        _ => trimmed.to_string(),
    }
}

pub struct OpenAICompatProvider {
    client: Client,
    base_url: String,
    api_key: Option<String>,
    timeouts: ProviderTimeouts,
    /// The profile's explicit temperature override (if any). The transport
    /// applies the Anthropic rule per hop, so a fallback profile reached by
    /// `FallbackProvider` is handled the same as a primary.
    temperature_override: Option<f32>,
}

impl OpenAICompatProvider {
    pub fn new(base_url: String, api_key: Option<String>) -> Self {
        Self::with_timeouts(base_url, api_key, ProviderTimeouts::default())
    }

    /// Same provider with explicit timeouts (tests shrink them to milliseconds).
    pub fn with_timeouts(
        base_url: String,
        api_key: Option<String>,
        timeouts: ProviderTimeouts,
    ) -> Self {
        // No total `.timeout()`: it also covers the streamed body, so a slow
        // model streaming for minutes gets killed mid-answer ("error decoding
        // response body"). `read_timeout` is an idle timeout between chunks
        // instead, and `total` is applied per-request for non-streaming calls.
        let client = Client::builder()
            .connect_timeout(timeouts.connect)
            .read_timeout(timeouts.read)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            client,
            base_url: normalize_base_url(&base_url),
            api_key,
            timeouts,
            temperature_override: None,
        }
    }

    /// Set the per-profile temperature override (from `ProviderProfile`).
    pub fn with_temperature_override(mut self, temperature: Option<f32>) -> Self {
        self.temperature_override = temperature;
        self
    }

    /// Stream requests must not carry the total cap; only the small
    /// non-streaming probes do.
    fn request(&self, url: &str, body: &Value, stream: bool) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .post(url)
            .headers(self.build_headers())
            .json(body);
        if !stream {
            req = req.timeout(self.timeouts.total);
        }
        req
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    fn build_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );

        if let Some(ref key) = self.api_key {
            if let Ok(value) = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", key)) {
                headers.insert(reqwest::header::AUTHORIZATION, value);
            }
        }

        headers
    }

    /// Format an API error for display. 401/403 get a friendly message
    /// pointing to Settings; other errors show the raw status and body.
    fn format_api_error(status: reqwest::StatusCode, body: &str) -> String {
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            "API key missing or invalid — set it in Settings → Providers".to_string()
        } else {
            let max = 200;
            let trimmed: String = body.chars().take(max).collect();
            format!("API request failed: {} - {}", status, if body.chars().count() > max { format!("{}…", trimmed) } else { trimmed })
        }
    }

    /// POST a JSON body and turn any non-2xx into an Err carrying status + body.
    /// `stream` picks the timeout policy (idle read vs total cap).
    async fn send_json(&self, url: String, body: Value, stream: bool) -> Result<reqwest::Response> {
        let response = self.request(&url, &body, stream).send().await?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await?;
            // 429 is a transient rate limit, not a client bug: classify it
            // with the 5xx ServerError so the fallback chain moves on to the
            // next profile instead of aborting the whole request.
            if status.is_server_error() || status.as_u16() == 429 {
                return Err(ServerError {
                    status: status.as_u16(),
                    body: text,
                }
                .into());
            }
            return Err(anyhow!(Self::format_api_error(status, &text)));
        }

        Ok(response)
    }

    /// Bounded retry for transient transport / 5xx errors. Each attempt runs
    /// under the provider lock, so a slow retry blocks other requests to the
    /// same single-slot server instead of piling on.
    ///
    /// A connect error is *not* retried: it fails immediately so the fallback
    /// chain moves to the next profile (a refused socket stays refused).
    async fn send_json_retry(
        &self,
        url: String,
        body: Value,
        stream: bool,
    ) -> Result<reqwest::Response> {
        const ATTEMPTS: usize = 3;
        let mut delay = Duration::from_millis(200);
        for attempt in 1..=ATTEMPTS {
            match self.send_json(url.clone(), body.clone(), stream).await {
                Ok(r) => return Ok(r),
                Err(e) if attempt < ATTEMPTS && is_backoff_retryable(&e) => {
                    log::warn!("provider request failed ({e}); retry {attempt}/{ATTEMPTS}");
                    tokio::time::sleep(delay).await;
                    delay *= 4;
                }
                Err(e) => return Err(e),
            }
        }
        Err(anyhow!("provider retries exhausted"))
    }

    /// Parses an OpenAI-style SSE body into ChatChunks: line-buffered,
    /// `data:`-prefixed JSON only, tool-call fragments accumulated by index.
    fn stream_response(&self, response: reqwest::Response) -> ChatStream {
        #[derive(Default)]
        struct Acc {
            buf: String,
            /// tool-call index -> (id, name, argument fragments)
            calls: BTreeMap<usize, (String, String, String)>,
            finish_pending: bool,
            calls_emitted: bool,
        }

        fn complete_calls(acc: &Acc) -> Vec<ToolCall> {
            acc.calls
                .iter()
                .map(|(_, (id, name, args))| {
                    let args = if args.trim().is_empty() {
                        Value::Object(Default::default())
                    } else {
                        serde_json::from_str(args).unwrap_or(Value::Object(Default::default()))
                    };
                    ToolCall {
                        name: name.clone(),
                        args,
                        call_id: id.clone(),
                    }
                })
                .collect()
        }

        let stream = futures::stream::unfold(
            (Box::pin(response.bytes_stream()), Acc::default()),
            |(mut bytes, mut acc)| {
                Box::pin(async move {
                    let mut out: Option<ChatChunk> = None;
                    let mut err: Option<anyhow::Error> = None;

                    loop {
                        if acc.finish_pending {
                            break;
                        }
                        if let Some(pos) = acc.buf.find('\n') {
                            let line: String = acc.buf.drain(..=pos).collect();
                            let line = line.trim();
                            if let Some(data) = line.strip_prefix("data:") {
                                let data = data.trim();
                                if data == "[DONE]" {
                                    break;
                                }
                                match serde_json::from_str::<Value>(data) {
                                    Ok(json) => {
                                        let choice = &json["choices"][0];
                                        let content = choice["delta"]["content"]
                                            .as_str()
                                            .unwrap_or("")
                                            .to_string();
                                        let logprobs = parse_logprobs(choice);
                                        if let Some(calls) =
                                            choice["delta"]["tool_calls"].as_array()
                                        {
                                            for tc in calls {
                                                let idx =
                                                    tc["index"].as_u64().unwrap_or(0) as usize;
                                                let entry = acc.calls.entry(idx).or_default();
                                                if let Some(id) = tc["id"].as_str() {
                                                    if !id.is_empty() {
                                                        entry.0 = id.to_string();
                                                    }
                                                }
                                                if let Some(name) =
                                                    tc["function"]["name"].as_str()
                                                {
                                                    if !name.is_empty() {
                                                        entry.1 = name.to_string();
                                                    }
                                                }
                                                if let Some(args) =
                                                    tc["function"]["arguments"].as_str()
                                                {
                                                    entry.2.push_str(args);
                                                }
                                            }
                                        }
                                        let finish_reason = choice["finish_reason"]
                                            .as_str()
                                            .map(String::from);
                                        if finish_reason.is_some() {
                                            acc.finish_pending = true;
                                            if content.is_empty() && logprobs.is_empty() {
                                                break;
                                            }
                                        }
                                        if !content.is_empty() || !logprobs.is_empty() {
                                            out = Some(ChatChunk {
                                                content,
                                                tool_calls: vec![],
                                                finish_reason,
                                                logprobs,
                                            });
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        err = Some(anyhow!("Failed to parse chunk: {}", e));
                                        break;
                                    }
                                }
                            }
                            continue;
                        }

                        // No complete line buffered: pull more bytes.
                        let mut exhausted = false;
                        match bytes.next().await {
                            Some(Ok(chunk)) => {
                                acc.buf.push_str(&String::from_utf8_lossy(&chunk))
                            }
                            Some(Err(e)) => {
                                err = Some(anyhow!("Stream error: {}", e));
                                break;
                            }
                            None => exhausted = true,
                        }
                        if exhausted {
                            if !acc.buf.is_empty() {
                                // Flush a trailing partial line.
                                acc.buf.push('\n');
                                continue;
                            }
                            // A clean EOF before [DONE]/finish_reason is a
                            // truncated answer, not a valid empty completion.
                            if !acc.finish_pending {
                                err = Some(IncompleteStream.into());
                            }
                            break;
                        }
                    }

                    if let Some(e) = err {
                        return Some((Err(e), (bytes, acc)));
                    }

                    // Emit fully-received tool calls once, at the end.
                    if !acc.calls.is_empty() && !acc.calls_emitted {
                        acc.calls_emitted = true;
                        let (content, logprobs) = match out {
                            Some(c) => (c.content, c.logprobs),
                            None => (String::new(), Vec::new()),
                        };
                        return Some((
                            Ok(ChatChunk {
                                content,
                                tool_calls: complete_calls(&acc),
                                finish_reason: None,
                                logprobs,
                            }),
                            (bytes, acc),
                        ));
                    }

                    out.map(|chunk| (Ok(chunk), (bytes, acc)))
                })
            },
        );

        Box::pin(stream)
    }
}

struct GatedStream {
    inner: ChatStream,
    /// Held until the stream is dropped, so planning and action calls to the
    /// same endpoint never overlap.
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl Stream for GatedStream {
    type Item = Result<ChatChunk>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

#[async_trait]
impl Provider for OpenAICompatProvider {
    async fn chat_stream(&self, req: ChatRequest) -> Result<ChatStream> {
        let body = self.build_body(&req, true);

        let guard = provider_lock(&self.base_url).lock_owned().await;

        // Retry only while nothing has been emitted yet: a stream that dies
        // before its first delta is invisible to the model, so replaying the
        // whole request is safe. Once output starts, the error is surfaced —
        // the model already saw partial text.
        const ATTEMPTS: usize = 3;
        let mut delay = Duration::from_millis(200);
        for attempt in 1..=ATTEMPTS {
            let response = self
                .send_json_retry(self.endpoint(), body.clone(), true)
                .await?;
            let mut stream = self.stream_response(response);
            match futures::StreamExt::next(&mut stream).await {
                Some(Ok(first)) => {
                    let rest = stream;
                    let chained = futures::stream::once(async move { Ok(first) }).chain(rest);
                    return Ok(Box::pin(GatedStream {
                        inner: Box::pin(chained),
                        _guard: guard,
                    }));
                }
                Some(Err(e)) if attempt < ATTEMPTS && is_backoff_retryable(&e) => {
                    log::warn!("stream failed before the first chunk ({e}); retry {attempt}/{ATTEMPTS}");
                    tokio::time::sleep(delay).await;
                    delay *= 4;
                }
                Some(Err(e)) => return Err(e),
                // Empty stream: a valid (if useless) completion.
                None => {
                    return Ok(Box::pin(GatedStream {
                        inner: Box::pin(futures::stream::empty()),
                        _guard: guard,
                    }))
                }
            }
        }
        Err(anyhow!("provider stream retries exhausted"))
    }

    async fn chat(&self, req: ChatRequest) -> Result<String> {
        Ok(self.chat_response(req).await?.content)
    }

    async fn chat_response(&self, req: ChatRequest) -> Result<ChatResponse> {
        let body = self.build_body(&req, false);

        let _guard = provider_lock(&self.base_url).lock_owned().await;
        let response = self
            .send_json_retry(self.endpoint(), body, false)
            .await?;

        // Some providers (notably 9router combos with images) return an SSE
        // body even when stream=false was requested. Detect and handle both.
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if content_type.contains("text/event-stream") {
            return self.parse_sse_nonstream(response).await;
        }

        // Also check if the body starts with "data:" (SSE without the header).
        let bytes = response.bytes().await?;
        let text = String::from_utf8_lossy(&bytes);
        if text.starts_with("data:") {
            return self.parse_sse_nonstream_from_text(&text).await;
        }

        let json: Value = serde_json::from_str(&text)?;
        let choice = &json["choices"][0];
        let tool_calls = choice["message"]["tool_calls"]
            .as_array()
            .map(|calls| {
                calls
                    .iter()
                    .map(|c| crate::events::ToolCall {
                        name: c["function"]["name"].as_str().unwrap_or("").to_string(),
                        args: c["function"]["arguments"]
                            .as_str()
                            .and_then(|a| serde_json::from_str(a).ok())
                            .unwrap_or(Value::Null),
                        call_id: c["id"].as_str().unwrap_or("").to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(ChatResponse {
            content: choice["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            logprobs: parse_logprobs(choice),
            tool_calls,
            timings: json.get("timings").cloned(),
        })
    }
}

impl OpenAICompatProvider {
    /// Build the OpenAI wire body. `temperature` is omitted entirely when
    /// `None` (per-profile rule, e.g. Anthropic); the new optional fields are
    /// only added when set, so existing requests serialise unchanged.
    fn build_body(&self, req: &ChatRequest, stream: bool) -> Value {
        let mut body = serde_json::json!({
            "model": req.model,
            "messages": req.messages,
            "stream": stream,
        });
        if let Some(t) = crate::config::apply_temperature_rule(
            &self.base_url,
            self.temperature_override,
            req.temperature,
        ) {
            body["temperature"] = serde_json::json!(t);
        }
        if let Some(tools) = &req.tools {
            body["tools"] = serde_json::json!(tool_entries(tools));
        }
        if let Some(max_tokens) = req.max_tokens {
            body["max_tokens"] = serde_json::json!(max_tokens);
        }
        if let Some(tool_choice) = &req.tool_choice {
            body["tool_choice"] = serde_json::json!(tool_choice);
        }
        if let Some(response_format) = &req.response_format {
            body["response_format"] = serde_json::json!(response_format);
        }
        if let Some(logprobs) = req.logprobs {
            body["logprobs"] = serde_json::json!(logprobs);
        }
        if let Some(top_logprobs) = req.top_logprobs {
            body["top_logprobs"] = serde_json::json!(top_logprobs);
        }
        if let Some(extra) = &req.extra_body {
            if let Some(map) = extra.as_object() {
                for (k, v) in map {
                    body[k] = v.clone();
                }
            }
        }
        body
    }

    /// Parse an SSE body as a non-streaming response (aggregate all deltas).
    async fn parse_sse_nonstream(&self, response: reqwest::Response) -> Result<ChatResponse> {
        let bytes = response.bytes().await?;
        let text = String::from_utf8_lossy(&bytes);
        self.parse_sse_nonstream_from_text(&text).await
    }

    async fn parse_sse_nonstream_from_text(&self, text: &str) -> Result<ChatResponse> {
        let mut content = String::new();
        let mut logprobs = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if data == "[DONE]" {
                    break;
                }
                if let Ok(json) = serde_json::from_str::<Value>(data) {
                    let choice = &json["choices"][0];
                    if let Some(delta) = choice["delta"]["content"].as_str() {
                        content.push_str(delta);
                    }
                    logprobs.extend(parse_logprobs(choice));
                }
            }
        }
        if content.is_empty() && logprobs.is_empty() {
            return Err(anyhow!("SSE response had no content deltas"));
        }
        Ok(ChatResponse { content, logprobs, tool_calls: Vec::new(), timings: None })
    }
}

/// Provider Hub fallback: try each profile in order, transparently moving on
/// when the primary hits a connection error, timeout or 5xx. A non-retryable
/// error (e.g. 4xx) is surfaced immediately. A `xenon-notice` is emitted at
/// most once per instance when a fallback actually happens.
pub struct FallbackProvider {
    providers: Vec<Arc<dyn Provider>>,
    names: Vec<String>,
    app: Option<tauri::AppHandle>,
    notified: AtomicBool,
}

impl FallbackProvider {
    pub fn new(
        providers: Vec<Arc<dyn Provider>>,
        names: Vec<String>,
        app: Option<tauri::AppHandle>,
    ) -> Self {
        Self {
            providers,
            names,
            app,
            notified: AtomicBool::new(false),
        }
    }

    fn name_at(&self, i: usize) -> &str {
        self.names.get(i).map(|s| s.as_str()).unwrap_or("?")
    }

    fn notify_once(&self, tried: &str) {
        if self.notified.swap(true, Ordering::SeqCst) {
            return;
        }
        let msg = format!(
            "Primary provider unavailable; falling back to another profile ({tried})."
        );
        log::warn!("{msg}");
        if let Some(app) = &self.app {
            use tauri::Emitter;
            let _ = app.emit("xenon-notice", msg);
        }
    }

    /// Try each provider in order. `attempt` is `chat_stream` or `chat`.
    ///
    /// A connect error (refused / no route) already fails fast inside the
    /// provider, so the next profile is tried immediately — no backoff delay
    /// is paid for an endpoint that is not listening.
    async fn retry_all<T, F, Fut>(&self, mut attempt: F) -> Result<T>
    where
        F: FnMut(usize) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let mut last_err: Option<anyhow::Error> = None;
        for i in 0..self.providers.len() {
            match attempt(i).await {
                Ok(v) => {
                    if i > 0 {
                        self.notify_once(self.name_at(i));
                    }
                    return Ok(v);
                }
                Err(e) => {
                    if !is_retryable(&e) {
                        return Err(e);
                    }
                    log::warn!("provider {} failed ({}), trying next", self.name_at(i), e);
                    last_err = Some(e);
                }
            }
        }
        if let Some(e) = last_err {
            let tried = self.names.join(" -> ");
            self.notify_once(&tried);
            return Err(e);
        }
        Err(anyhow!("no providers configured"))
    }
}

#[async_trait]
impl Provider for FallbackProvider {
    fn has_providers(&self) -> bool {
        !self.providers.is_empty()
    }

    async fn chat_stream(&self, req: ChatRequest) -> Result<ChatStream> {
        // Each attempt clones the request; only the profile that accepts it
        // consumes it. Streaming failures mid-stream are not retried (the
        // model already saw partial output).
        self.retry_all(|i| {
            let p = self.providers[i].clone();
            let req = req.clone();
            async move { p.chat_stream(req).await }
        })
        .await
    }

    async fn chat(&self, req: ChatRequest) -> Result<String> {
        self.retry_all(|i| {
            let p = self.providers[i].clone();
            let req = req.clone();
            async move { p.chat(req).await }
        })
        .await
    }

    async fn chat_response(&self, req: ChatRequest) -> Result<ChatResponse> {
        self.retry_all(|i| {
            let p = self.providers[i].clone();
            let req = req.clone();
            async move { p.chat_response(req).await }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_provider_builds_correct_request() {
        let provider = OpenAICompatProvider::new(
            "http://localhost:11434".to_string(),
            Some("test-key".to_string()),
        );

        let req = ChatRequest {
            model: "llama2".to_string(),
            messages: vec![ChatMessage::text(ChatRole::User, "Hello")],
            tools: None,
            stream: true,
            temperature: Some(0.7),
            max_tokens: Some(100),
            tool_choice: None,
            response_format: None,
            logprobs: None,
            top_logprobs: None,
            extra_body: None,
        };

        assert_eq!(provider.base_url, "http://localhost:11434/v1");
        assert_eq!(provider.endpoint(), "http://localhost:11434/v1/chat/completions");
        assert_eq!(provider.api_key, Some("test-key".to_string()));
        assert_eq!(req.model, "llama2");
    }

    #[test]
    fn test_normalize_base_url() {
        assert_eq!(normalize_base_url("http://localhost:11434"), "http://localhost:11434/v1");
        assert_eq!(normalize_base_url("http://localhost:1234/v1/"), "http://localhost:1234/v1");
        assert_eq!(normalize_base_url("https://api.openai.com/v1"), "https://api.openai.com/v1");
        assert_eq!(
            normalize_base_url("https://generativelanguage.googleapis.com/v1beta/openai"),
            "https://generativelanguage.googleapis.com/v1beta/openai"
        );
        assert_eq!(normalize_base_url("https://api.anthropic.com/v1"), "https://api.anthropic.com/v1");
    }

    #[test]
    fn test_tool_schema_serialization() {
        let schema = ToolSchema {
            name: "test_tool".to_string(),
            description: "A test tool".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {}
            }),
        };

        let json = serde_json::to_string(&schema).unwrap();
        let deserialized: ToolSchema = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.name, "test_tool");
    }

    /// Tool schemas go over the wire wrapped in `type:function` — llama.cpp and
    /// other strict OpenAI-compatible servers reject bare schema objects.
    #[test]
    fn test_tool_entries_use_openai_function_wrapper() {
        let entries = tool_entries(&[ToolSchema {
            name: "ping".into(),
            description: "pong".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["type"], "function");
        assert_eq!(entries[0]["function"]["name"], "ping");
        assert_eq!(entries[0]["function"]["description"], "pong");
        assert_eq!(entries[0]["function"]["parameters"]["type"], "object");
        assert!(entries[0]["name"].is_null(), "bare name leaked to wire");
    }

    /// Chat messages serialize with OpenAI's lowercase role strings.
    #[test]
    fn test_chat_message_role_is_lowercase() {
        let json = serde_json::to_string(&ChatMessage {
            role: ChatRole::Tool,
            content: MessageContent::Text("{}".to_string()),
        })
        .unwrap();
        assert_eq!(json, r#"{"role":"tool","content":"{}"}"#);
    }

    /// Vision messages serialize to OpenAI's content-parts shape.
    #[test]
    fn test_vision_message_serializes_parts() {
        let msg = ChatMessage::user_with_image("find the button", "data:image/png;base64,AAAA".to_string());
        let json = serde_json::to_string(&msg).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        let parts = value["content"].as_array().expect("content parts");
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "find the button");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn test_text_message_serializes_string() {
        let msg = ChatMessage::text(ChatRole::User, "hi");
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"role":"user","content":"hi"}"#);
    }

    // ---- fallback ordering -------------------------------------------------

    /// A provider that always fails. `retryable` picks a 5xx (retryable) or a
    /// plain client error (not retryable).
    struct FailingProvider {
        retryable: bool,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FailingProvider {
        fn err(&self) -> anyhow::Error {
            if self.retryable {
                ServerError {
                    status: 503,
                    body: "unavailable".to_string(),
                }
                .into()
            } else {
                anyhow::anyhow!("client error")
            }
        }
    }

    #[async_trait]
    impl Provider for FailingProvider {
        async fn chat_stream(&self, _req: ChatRequest) -> Result<ChatStream> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(self.err())
        }

        async fn chat(&self, _req: ChatRequest) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(self.err())
        }
    }

    /// An OK provider that returns a fixed chat result.
    struct OkProvider {
        name: String,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl Provider for OkProvider {
        async fn chat_stream(&self, _req: ChatRequest) -> Result<ChatStream> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(futures::stream::iter(vec![Ok(ChatChunk {
                content: "ok".to_string(),
                tool_calls: vec![],
                finish_reason: Some("stop".to_string()),
                logprobs: vec![],
            })])))
        }

        async fn chat(&self, _req: ChatRequest) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(format!("ok:{}", self.name))
        }
    }

    fn req() -> ChatRequest {
        ChatRequest {
            model: "m".to_string(),
            messages: vec![],
            tools: None,
            stream: false,
            temperature: None,
            max_tokens: None,
            tool_choice: None,
            response_format: None,
            logprobs: None,
            top_logprobs: None,
            extra_body: None,
        }
    }

    #[tokio::test]
    async fn test_fallback_order_on_retryable_error() {
        let c1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fallback = FallbackProvider::new(
            vec![
                Arc::new(FailingProvider {
                    retryable: true,
                    calls: c1.clone(),
                }),
                Arc::new(OkProvider {
                    name: "second".into(),
                    calls: c2.clone(),
                }),
            ],
            vec!["first".into(), "second".into()],
            None,
        );

        let out = fallback.chat(req()).await.unwrap();
        assert_eq!(out, "ok:second");
        assert_eq!(c1.load(Ordering::SeqCst), 1, "first tried once");
        assert_eq!(c2.load(Ordering::SeqCst), 1, "second tried once");
    }

    #[tokio::test]
    async fn test_fallback_skips_retry_on_client_error() {
        let c1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fallback = FallbackProvider::new(
            vec![
                Arc::new(FailingProvider {
                    retryable: false,
                    calls: c1.clone(),
                }),
                Arc::new(OkProvider {
                    name: "second".into(),
                    calls: c2.clone(),
                }),
            ],
            vec!["first".into(), "second".into()],
            None,
        );

        let err = fallback.chat(req()).await.unwrap_err();
        assert!(err.to_string().contains("client error"));
        assert_eq!(c1.load(Ordering::SeqCst), 1);
        assert_eq!(c2.load(Ordering::SeqCst), 0, "second must not be tried on 4xx");
    }

    /// Regression: an HTTP 429 (rate limited) from the real transport must be
    /// classified retryable so the chain falls through to the next profile,
    /// unlike other 4xx client errors.
    #[tokio::test]
    async fn test_fallback_on_http_429() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let hits3 = hits2.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = sock.read(&mut buf).await;
                    hits3.fetch_add(1, Ordering::SeqCst);
                    let body = br#"{"error":"rate limited"}"#;
                    let resp = format!(
                        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });
        let limited = OpenAICompatProvider::with_timeouts(
            format!("http://{addr}"),
            None,
            ProviderTimeouts {
                connect: Duration::from_secs(2),
                read: Duration::from_secs(2),
                total: Duration::from_secs(3),
            },
        );
        let c2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fallback = FallbackProvider::new(
            vec![
                Arc::new(limited) as Arc<dyn Provider>,
                Arc::new(OkProvider {
                    name: "second".into(),
                    calls: c2.clone(),
                }),
            ],
            vec!["limited".into(), "second".into()],
            None,
        );
        let out = fallback.chat(req()).await.unwrap();
        assert_eq!(out, "ok:second");
        assert!(hits.load(Ordering::SeqCst) >= 1, "429 endpoint was hit");
        assert_eq!(c2.load(Ordering::SeqCst), 1, "second tried once after 429");
    }

    #[tokio::test]
    async fn test_fallback_stops_after_first_success() {
        let c1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fallback = FallbackProvider::new(
            vec![
                Arc::new(OkProvider {
                    name: "first".into(),
                    calls: c1.clone(),
                }),
                Arc::new(OkProvider {
                    name: "second".into(),
                    calls: c2.clone(),
                }),
            ],
            vec!["first".into(), "second".into()],
            None,
        );

        let out = fallback.chat(req()).await.unwrap();
        assert_eq!(out, "ok:first");
        assert_eq!(c1.load(Ordering::SeqCst), 1);
        assert_eq!(c2.load(Ordering::SeqCst), 0, "second must not be tried");
    }

    #[tokio::test]
    async fn test_fallback_returns_last_error_when_all_fail() {
        let fallback = FallbackProvider::new(
            vec![
                Arc::new(FailingProvider {
                    retryable: true,
                    calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }),
                Arc::new(FailingProvider {
                    retryable: true,
                    calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }),
            ],
            vec!["a".into(), "b".into()],
            None,
        );

        let err = fallback.chat(req()).await.unwrap_err();
        assert!(err.to_string().contains("503"));
    }

    /// Harness 5: dead primary port must fail fast (connect error, no backoff)
    /// and the fallback chain must then reach the live server. Measures the
    /// dead-port attempt separately from live inference, which can be slow.
    #[tokio::test]
    #[ignore = "uses local model server; run with -- --ignored stress_provider_fallback"]
    async fn stress_provider_fallback_dead_port() {
        let dead = OpenAICompatProvider::new("http://127.0.0.1:1".to_string(), None);
        let mut req = req();
        req.model = std::env::var("XENON_MODEL").unwrap_or_else(|_| "local".into());
        req.messages = vec![ChatMessage::text(ChatRole::User, "Say OK.")];

        // The dead port must refuse fast: connect error, no 3x backoff.
        let started = std::time::Instant::now();
        let err = dead.chat(req.clone()).await.unwrap_err();
        let ms = started.elapsed().as_millis();
        eprintln!("dead port failed in {ms} ms: {err}");
        assert!(ms < 2000, "dead primary took {ms} ms to fail");
        assert!(is_connect_error(&err), "expected a connect error, got: {err}");

        // And the chain reaches the live server.
        let live = OpenAICompatProvider::new("http://127.0.0.1:8080/v1".to_string(), None);
        let fallback = FallbackProvider::new(
            vec![Arc::new(dead), Arc::new(live)],
            vec!["dead-port".into(), "ToshLLM".into()],
            None,
        );
        match fallback.chat(req).await {
            Ok(out) => eprintln!("fallback ok: {out}"),
            Err(e) => eprintln!("fallback skipped (server down?): {e}"),
        }
    }

    /// Harness 5: malformed 200 body and HTTP 500 are surfaced as errors.
    #[tokio::test]
    #[ignore = "spawns local mock server; run with -- --ignored stress_provider_malformed"]
    async fn stress_provider_malformed_and_500() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn serve(body: &'static str, status: &'static str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                for _ in 0..4 {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            format!("http://{addr}")
        }

        let bad = OpenAICompatProvider::new(serve("not json", "200 OK").await, None);
        let err = bad.chat(req()).await.unwrap_err();
        eprintln!("malformed 200 -> {err}");
        assert!(!err.to_string().is_empty());

        let err500 = OpenAICompatProvider::new(serve("boom", "500 Internal Server Error").await, None)
            .chat(req())
            .await
            .unwrap_err();
        eprintln!("500 -> {err500}");
        assert!(is_retryable(&err500), "500 must stay retryable");
    }

    #[tokio::test]
    async fn test_fallback_empty_is_error() {
        let fallback = FallbackProvider::new(vec![], vec![], None);
        assert!(fallback.chat(req()).await.is_err());
    }

    #[test]
    fn test_provider_lock_is_per_base_url() {
        let a1 = provider_lock("http://localhost:8080/v1");
        let a2 = provider_lock("http://localhost:8080/v1");
        let b = provider_lock("http://localhost:8081/v1");
        assert!(Arc::ptr_eq(&a1, &a2), "same endpoint shares a lock");
        assert!(!Arc::ptr_eq(&a1, &b), "different endpoints do not share");
    }

    #[tokio::test]
    async fn test_send_json_retry_recovers_from_503() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = if attempt == 0 {
                    "unavailable"
                } else {
                    r#"{"choices":[{"message":{"content":"ok"}}]}"#
                };
                let status = if attempt == 0 {
                    "503 Service Unavailable"
                } else {
                    "200 OK"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let provider = OpenAICompatProvider::new(format!("http://{addr}"), None);
        let resp = provider
            .send_json_retry(provider.endpoint(), serde_json::json!({}), false)
            .await
            .unwrap();
        assert!(resp.status().is_success(), "second attempt should succeed");
    }

    /// F2: a dead primary endpoint must fail over on the *first* connection
    /// attempt. Connect errors are not retried with backoff (3 attempts at
    /// 200ms/800ms would blow past the 2s budget on their own).
    #[tokio::test]
    async fn test_connect_error_is_not_retried_with_backoff() {
        // Port 1 is never listening; the refusal is immediate.
        let provider = OpenAICompatProvider::new("http://127.0.0.1:1".to_string(), None);
        let started = std::time::Instant::now();
        let err = provider
            .send_json_retry(provider.endpoint(), serde_json::json!({}), false)
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(is_connect_error(&err), "expected a connect error, got {err}");
        assert!(
            elapsed < Duration::from_millis(1500),
            "connect error must not be retried with backoff (took {elapsed:?})"
        );
    }

    /// F2 end-to-end: dead primary -> live fallback answer in well under 2s.
    #[tokio::test]
    async fn test_fallback_from_dead_port_is_fast() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"choices":[{"message":{"content":"OK"}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let dead = OpenAICompatProvider::new("http://127.0.0.1:1".to_string(), None);
        let live = OpenAICompatProvider::new(format!("http://{addr}"), None);
        let fallback = FallbackProvider::new(
            vec![Arc::new(dead), Arc::new(live)],
            vec!["dead-port".into(), "live".into()],
            None,
        );

        let started = std::time::Instant::now();
        let out = fallback.chat(req()).await.expect("fallback answer");
        let elapsed = started.elapsed();
        assert_eq!(out, "OK");
        assert!(
            elapsed < Duration::from_secs(2),
            "dead primary must fail over immediately (took {elapsed:?})"
        );
    }

    /// Slow-streaming mock: sends one SSE delta every `gap`, `chunks` times.
    /// `stall_after` > 0 closes the connection after that many deltas without
    /// `[DONE]` (a truncated stream).
    async fn mock_sse(
        chunks: usize,
        gap: Duration,
        stall_after: usize,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                hits2.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                                Connection: close\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes()).await;
                    for i in 0..chunks {
                        if stall_after > 0 && i >= stall_after {
                            break; // truncated: no [DONE], just close
                        }
                        let delta = format!("part{i} ");
                        let data = format!(
                            "data: {}\n\n",
                            serde_json::json!({
                                "choices": [{"delta": {"content": delta}, "finish_reason": null}]
                            })
                        );
                        if sock.write_all(data.as_bytes()).await.is_err() {
                            return;
                        }
                        tokio::time::sleep(gap).await;
                    }
                    if stall_after > 0 && chunks >= stall_after {
                        // Truncated: no [DONE], just close.
                        return;
                    }
                    let _ = sock
                        .write_all(b"data: [DONE]\n\n")
                        .await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    /// F1: a stream slower than the old 120s total cap must survive, because
    /// only an *idle* timeout is in play. Timeouts are shrunk so the test runs
    /// in under a second.
    #[tokio::test]
    async fn test_slow_stream_survives_short_total_but_long_idle() {
        let (base, _hits) = mock_sse(4, Duration::from_millis(60), 0).await;
        let provider = OpenAICompatProvider::with_timeouts(
            base,
            None,
            ProviderTimeouts {
                connect: Duration::from_millis(500),
                read: Duration::from_secs(5),
                // Total cap would be exceeded by the 4x60ms stream + overhead
                // only if it were applied to the body; it must not be.
                total: Duration::from_millis(1),
            },
        );
        let mut req = req();
        req.stream = true;
        req.messages = vec![ChatMessage::text(ChatRole::User, "stream slowly")];

        let mut stream = provider.chat_stream(req).await.expect("open stream");
        let mut text = String::new();
        while let Some(chunk) = stream.next().await {
            text.push_str(&chunk.expect("chunk").content);
        }
        assert_eq!(text, "part0 part1 part2 part3 ");
    }

    /// F1: a stream that dies before its first delta is retried (the model saw
    /// nothing); the second attempt succeeds.
    #[tokio::test]
    async fn test_stream_without_first_delta_is_retried() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let n = hits2.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                    if n == 0 {
                        // Truncated stream, no delta at all.
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    let data = serde_json::json!({
                        "choices": [{"delta": {"content": "hello"}, "finish_reason": "stop"}]
                    });
                    let body = format!("data: {data}\n\ndata: [DONE]\n\n");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let provider = OpenAICompatProvider::with_timeouts(
            format!("http://{addr}"),
            None,
            ProviderTimeouts {
                connect: Duration::from_millis(500),
                read: Duration::from_millis(500),
                total: Duration::from_millis(500),
            },
        );
        let mut req = req();
        req.stream = true;
        let mut stream = provider.chat_stream(req).await.expect("retry then stream");
        let mut text = String::new();
        while let Some(chunk) = stream.next().await {
            text.push_str(&chunk.expect("chunk").content);
        }
        assert_eq!(text, "hello");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "first attempt was retried once");
    }

    /// F1: once output has started, a broken stream is surfaced, not retried.
    #[tokio::test]
    async fn test_stream_error_after_first_delta_is_surfaced() {
        let (base, hits) = mock_sse(10, Duration::from_millis(20), 1).await;
        let provider = OpenAICompatProvider::with_timeouts(
            base,
            None,
            ProviderTimeouts {
                connect: Duration::from_millis(500),
                read: Duration::from_millis(5000),
                total: Duration::from_millis(5000),
            },
        );
        let mut req = req();
        req.stream = true;
        let mut stream = provider.chat_stream(req).await.expect("open stream");
        // First chunk is fine...
        let first = stream.next().await.expect("one chunk").expect("ok chunk");
        assert!(!first.content.is_empty());
        // ...then the truncated stream (no [DONE]) is an error, not a clean end.
        let err = stream
            .next()
            .await
            .expect("truncation is surfaced")
            .expect_err("incomplete stream");
        assert!(err.to_string().contains("before finishing"));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "a stream that already emitted must not be retried"
        );
    }

    /// F1: a non-streaming probe keeps its total cap.
    #[tokio::test]
    async fn test_non_streaming_keeps_total_timeout() {
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            // Never respond; the total timeout must fire.
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(sock);
        });
        let provider = OpenAICompatProvider::with_timeouts(
            format!("http://{addr}"),
            None,
            ProviderTimeouts {
                connect: Duration::from_millis(500),
                read: Duration::from_secs(30),
                total: Duration::from_millis(300),
            },
        );
        let started = std::time::Instant::now();
        let err = provider.chat(req()).await.unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "total timeout should fire fast"
        );
        assert!(!err.to_string().is_empty());
    }

    // ---- request serialisation (issue #2, §4.3) ---------------------------

    /// With the new fields unset, ChatRequest serialises to the historical
    /// shape: no `tool_choice` / `response_format` / `logprobs` /
    /// `top_logprobs` keys appear.
    #[test]
    fn test_chat_request_serialization_unchanged_when_unset() {
        let json = serde_json::to_string(&req()).unwrap();
        assert_eq!(
            json,
            r#"{"model":"m","messages":[],"tools":null,"stream":false,"temperature":null,"max_tokens":null}"#
        );
        for absent in ["tool_choice", "response_format", "logprobs", "top_logprobs"] {
            assert!(!json.contains(absent), "{absent} leaked into request: {json}");
        }
    }

    /// When set, the new fields serialise under their OpenAI names.
    #[test]
    fn test_chat_request_new_fields_serialize() {
        let mut r = req();
        r.tool_choice = Some(serde_json::json!("required"));
        r.response_format = Some(serde_json::json!({"type": "json_schema"}));
        r.logprobs = Some(true);
        r.top_logprobs = Some(3);
        let v: Value = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(v["tool_choice"], "required");
        assert_eq!(v["response_format"]["type"], "json_schema");
        assert_eq!(v["logprobs"], true);
        assert_eq!(v["top_logprobs"], 3);
    }

    /// Serve one HTTP response (JSON or SSE) and return its base URL.
    async fn serve_once(body: &'static str, ctype: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        format!("http://{addr}")
    }

    const LOGPROBS_JSON: &str = r#"{"choices":[{"message":{"content":"hi"},"logprobs":{"content":[{"token":"hi","logprob":-0.1,"top_logprobs":[{"token":"hi","logprob":-0.1},{"token":"bye","logprob":-2.3}]}]}}]}"#;

    /// Non-stream JSON: logprobs surface on ChatResponse.
    #[tokio::test]
    async fn test_chat_response_parses_logprobs() {
        let base = serve_once(LOGPROBS_JSON, "application/json").await;
        let provider = OpenAICompatProvider::new(base, None);
        let mut r = req();
        r.logprobs = Some(true);
        let resp = provider.chat_response(r).await.unwrap();
        assert_eq!(resp.content, "hi");
        assert_eq!(resp.logprobs.len(), 1);
        assert_eq!(resp.logprobs[0].token, "hi");
        assert_eq!(resp.logprobs[0].top.len(), 2);
        assert_eq!(resp.logprobs[0].top[1].0, "bye");
    }

    /// SSE returned for a non-stream request: logprobs aggregate too.
    #[tokio::test]
    async fn test_chat_response_sse_nonstream_parses_logprobs() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"a\"},\"logprobs\":{\"content\":[{\"token\":\"a\",\"logprob\":-0.5,\"top_logprobs\":[]}]}}]}\n\ndata: [DONE]\n\n";
        let base = serve_once(body, "text/event-stream").await;
        let provider = OpenAICompatProvider::new(base, None);
        let mut r = req();
        r.logprobs = Some(true);
        let resp = provider.chat_response(r).await.unwrap();
        assert_eq!(resp.content, "a");
        assert_eq!(resp.logprobs.len(), 1);
        assert_eq!(resp.logprobs[0].token, "a");
    }

    /// Streaming deltas: each chunk carries its logprobs.
    #[tokio::test]
    async fn test_chat_stream_surfaces_logprobs() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(head.as_bytes()).await;
            for (tok, lp) in [("a", -0.5f64), ("b", -0.25)] {
                let data = format!(
                    "data: {}\n\n",
                    serde_json::json!({
                        "choices": [{
                            "delta": {"content": tok},
                            "logprobs": {"content": [{"token": tok, "logprob": lp, "top_logprobs": []}]}
                        }]
                    })
                );
                let _ = sock.write_all(data.as_bytes()).await;
            }
            let _ = sock.write_all(b"data: [DONE]\n\n").await;
        });
        let provider = OpenAICompatProvider::new(format!("http://{addr}"), None);
        let mut r = req();
        r.stream = true;
        r.logprobs = Some(true);
        r.top_logprobs = Some(3);
        let mut stream = provider.chat_stream(r).await.unwrap();
        let mut text = String::new();
        let mut tokens: Vec<String> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.unwrap();
            text.push_str(&chunk.content);
            tokens.extend(chunk.logprobs.iter().map(|t| t.token.clone()));
        }
        assert_eq!(text, "ab");
        assert_eq!(tokens, vec!["a".to_string(), "b".to_string()]);
    }

    // ---- transport-level temperature rule (issue #2 fix) ------------------

    fn req_with_temp(t: f32) -> ChatRequest {
        let mut r = req();
        r.temperature = Some(t);
        r
    }

    /// The body a hop to `api.anthropic.com` sends drops any temperature < 1
    /// (Claude 4.7+ rejects it), so a fallback chain that reaches Anthropic
    /// after a 9router primary does not 400.
    #[test]
    fn test_transport_anthropic_drops_low_temperature() {
        let p = OpenAICompatProvider::new("https://api.anthropic.com/v1".into(), None);
        let body = p.build_body(&req_with_temp(0.2), false);
        assert!(body.get("temperature").is_none(), "anthropic got temperature: {body}");
        // >= 1 is kept.
        let body = p.build_body(&req_with_temp(1.0), false);
        assert_eq!(body["temperature"], 1.0);
    }

    /// An explicit per-profile override wins at the transport, subject to the
    /// Anthropic >= 1 rule.
    #[test]
    fn test_transport_anthropic_explicit_override() {
        let p = OpenAICompatProvider::new("https://api.anthropic.com/v1".into(), None)
            .with_temperature_override(Some(1.0));
        assert_eq!(p.build_body(&req_with_temp(0.2), false)["temperature"], 1.0);
        let p = OpenAICompatProvider::new("https://api.anthropic.com/v1".into(), None)
            .with_temperature_override(Some(0.5));
        assert!(p.build_body(&req_with_temp(0.2), false).get("temperature").is_none());
    }

    /// Non-Anthropic hops pass the request temperature through unchanged.
    #[test]
    fn test_transport_non_anthropic_passes_through() {
        let p = OpenAICompatProvider::new("http://localhost:8080/v1".into(), None);
        let t = p.build_body(&req_with_temp(0.2), false)["temperature"]
            .as_f64()
            .unwrap();
        assert!((t - 0.2).abs() < 1e-6, "temperature {t}");
        let t = p.build_body(&req_with_temp(0.0), false)["temperature"]
            .as_f64()
            .unwrap();
        assert!((t - 0.0).abs() < 1e-6, "temperature {t}");
    }

    /// FallbackProvider reaches the second hop and sends the body that hop's
    /// `build_body` produces (here a localhost capture server). A dead first
    /// port fails fast (connect error), so the second profile is used.
    #[tokio::test]
    async fn test_fallback_second_hop_sends_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(String::new()));
        let cap2 = captured.clone();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            *cap2.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"choices":[{"message":{"content":"OK"}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let dead = OpenAICompatProvider::new("http://127.0.0.1:1".into(), None);
        let live = OpenAICompatProvider::new(format!("http://{addr}"), None);
        let fallback = FallbackProvider::new(
            vec![Arc::new(dead), Arc::new(live)],
            vec!["dead".into(), "live".into()],
            None,
        );

        let out = fallback.chat(req_with_temp(0.2)).await.expect("fallback answer");
        assert_eq!(out, "OK");
        let sent = captured.lock().unwrap().clone();
        let body = &sent[sent.find('{').expect("json body")..];
        let v: Value = serde_json::from_str(body).expect("request body json");
        let t = v["temperature"].as_f64().expect("temperature sent");
        assert!((t - 0.2).abs() < 1e-6, "second hop temperature {t}");
    }
}