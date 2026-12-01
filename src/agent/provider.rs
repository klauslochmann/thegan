//! OpenRouter chat-completions client. The only provider the agent speaks to.
//!
//! Two entry points: a blocking `complete` (used by compaction and `--once`)
//! and a streaming `stream_complete` used by the Telegram loop.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::time::Duration;

const ENDPOINT: &str = "https://openrouter.ai/api/v1/chat/completions";

/// Overall deadline for a non-streaming request (compaction, distillation, the
/// `--once` path). Override with `THEGAN_HTTP_TIMEOUT` (seconds).
const DEFAULT_HTTP_TIMEOUT: u64 = 120;
/// How long a streaming response may go without a single byte before we give
/// up. A stalled stream must never wedge the whole bot. Override with
/// `THEGAN_STREAM_STALL` (seconds).
const DEFAULT_STREAM_STALL: u64 = 60;

fn http_timeout() -> Duration {
    Duration::from_secs(env_secs("THEGAN_HTTP_TIMEOUT", DEFAULT_HTTP_TIMEOUT))
}

fn stream_stall() -> Duration {
    Duration::from_secs(env_secs("THEGAN_STREAM_STALL", DEFAULT_STREAM_STALL))
}

fn env_secs(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(default)
}

/// Extra attempts after a transient failure. Override with `THEGAN_RETRIES`.
fn retries() -> u32 {
    env::var("THEGAN_RETRIES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1)
}

fn keepalive_secs() -> u64 {
    env_secs("THEGAN_TCP_KEEPALIVE", 30)
}

/// A 4xx (other than 408/429) is the caller's fault — do not retry it.
fn is_retryable(err: &str) -> bool {
    if let Some(rest) = err.strip_prefix("openrouter ") {
        let code: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(code) = code.parse::<u16>() {
            return code == 408 || code == 429 || code >= 500;
        }
    }
    true
}

/// One chat message. The `Option` fields map onto the OpenAI-compatible wire
/// format; absent fields are omitted rather than sent as `null`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    fn text(role: &str, content: &str) -> Self {
        Self {
            role: role.into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn system(content: &str) -> Self {
        Self::text("system", content)
    }

    pub fn user(content: &str) -> Self {
        Self::text("user", content)
    }

    /// Result of a tool call, fed back to the model.
    pub fn tool(tool_call_id: &str, content: &str) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    /// Charged amount in USD, as reported by OpenRouter (0 when unknown).
    pub cost: f64,
}

/// Cheap to clone (the HTTP client is internally reference-counted), so the
/// agent can hand a copy to a background distillation task.
#[derive(Clone)]
pub struct Provider {
    client: reqwest::Client,
    api_key: String,
    model: String,
}

impl Provider {
    pub fn new(api_key: &str, model: &str) -> Self {
        // A connect timeout keeps a black-holed TCP handshake from hanging the
        // request; per-request deadlines are layered on in `complete` and
        // `stream_complete`.
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(keepalive_secs()))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            api_key: api_key.into(),
            model: model.into(),
        }
    }

    /// Perform one completion, retrying a transient failure (up to
    /// `THEGAN_RETRIES` times).
    pub async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
    ) -> Result<(Message, Usage), String> {
        let attempts = retries() + 1;
        let mut last = String::new();
        for i in 1..=attempts {
            match self.complete_once(messages, tools).await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    last = e;
                    if i == attempts || !is_retryable(&last) {
                        return Err(last);
                    }
                    crate::info!("completion failed ({last}); retrying {i}");
                }
            }
        }
        Err(last)
    }

    async fn complete_once(
        &self,
        messages: &[Message],
        tools: &[Value],
    ) -> Result<(Message, Usage), String> {
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "usage": { "include": true },
        });
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
        }

        let resp = self
            .client
            .post(ENDPOINT)
            .bearer_auth(&self.api_key)
            .json(&body)
            .timeout(http_timeout())
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("openrouter {status}: {text}"));
        }

        let parsed: ChatResponse = resp
            .json()
            .await
            .map_err(|e| format!("bad response: {e}"))?;
        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or("empty choices array")?;
        let usage = parsed.usage.map(Usage::from).unwrap_or_default();

        Ok((choice.message, usage))
    }

    /// Streaming completion, retrying once when nothing was emitted yet (so a
    /// transient stall never duplicates already-shown text). `on_text` is
    /// called for every content delta.
    pub async fn stream_complete<F: FnMut(&str) + Send>(
        &self,
        messages: &[Message],
        tools: &[Value],
        mut on_text: F,
    ) -> Result<(Message, Usage), String> {
        let attempts = retries() + 1;
        let mut last = String::new();
        for i in 1..=attempts {
            let mut emitted = false;
            let mut sink = |s: &str| {
                emitted = true;
                on_text(s);
            };
            match self.stream_once(messages, tools, &mut sink).await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    last = e;
                    if emitted || i == attempts || !is_retryable(&last) {
                        return Err(last);
                    }
                    crate::info!("stream failed ({last}); retrying {i}");
                }
            }
        }
        Err(last)
    }

    async fn stream_once(
        &self,
        messages: &[Message],
        tools: &[Value],
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(Message, Usage), String> {
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
            "usage": { "include": true },
        });
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
        }

        let send = self
            .client
            .post(ENDPOINT)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send();
        // Bound the wait for response headers; the body is covered by the
        // per-chunk stall timeout below.
        let deadline = http_timeout();
        let mut resp = tokio::time::timeout(deadline, send)
            .await
            .map_err(|_| format!("no response headers within {}s", deadline.as_secs()))?
            .map_err(|e| format!("request failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("openrouter {status}: {text}"));
        }

        let mut content = String::new();
        let mut acc: Vec<ToolCallAccum> = Vec::new();
        let mut usage = Usage::default();
        // Byte buffer: we only decode complete SSE lines, so a multi-byte
        // character split across two network chunks cannot be corrupted.
        let mut buf: Vec<u8> = Vec::new();

        let stall = stream_stall();
        let mut saw_done = false;
        let mut finish: Option<String> = None;
        // The stream is done at `[DONE]`; we must not wait for the connection
        // to close, because some upstreams keep it open (or keep sending
        // keep-alive bytes), which would hang the turn forever.
        'stream: loop {
            let chunk = match tokio::time::timeout(stall, resp.chunk()).await {
                Ok(Ok(Some(c))) => c,
                Ok(Ok(None)) => break,
                Ok(Err(e)) => return Err(format!("stream error: {e}")),
                Err(_) => return Err(format!("stream stalled: no data for {}s", stall.as_secs())),
            };
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line[..line.len() - 1]);
                let line = line.trim_end_matches('\r');
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    crate::debug!("stream: saw [DONE], ending");
                    saw_done = true;
                    break 'stream;
                }
                let Ok(parsed) = serde_json::from_str::<StreamChunk>(data) else {
                    // Mid-stream errors arrive as `{"error": {...}}` — surface
                    // them instead of silently producing an empty turn.
                    if let Ok(v) = serde_json::from_str::<Value>(data) {
                        if let Some(err) = v.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .map(String::from)
                                .unwrap_or_else(|| err.to_string());
                            return Err(format!("openrouter stream error: {msg}"));
                        }
                    }
                    continue;
                };
                if let Some(u) = parsed.usage {
                    usage = Usage::from(u);
                }
                for choice in parsed.choices {
                    if let Some(fr) = choice.finish_reason {
                        finish = Some(fr);
                    }
                    if let Some(text) = choice.delta.content {
                        if !text.is_empty() {
                            content.push_str(&text);
                            on_text(&text);
                        }
                    }
                    if let Some(tcs) = choice.delta.tool_calls {
                        for tc in tcs {
                            let idx = tc.index as usize;
                            while acc.len() <= idx {
                                acc.push(ToolCallAccum::default());
                            }
                            let a = &mut acc[idx];
                            if let Some(id) = tc.id {
                                a.id = id;
                            }
                            if let Some(kind) = tc.kind {
                                a.kind = kind;
                            }
                            if let Some(f) = tc.function {
                                if let Some(name) = f.name {
                                    a.name.push_str(&name);
                                }
                                if let Some(args) = f.arguments {
                                    a.arguments.push_str(&args);
                                }
                            }
                        }
                    }
                }
            }
        }

        // A connection that closes before `[DONE]` *and* without a finish
        // reason is a truncated reply, not a complete one.
        if !saw_done && finish.is_none() {
            return Err("stream ended unexpectedly (connection closed before completion)".into());
        }
        if finish.as_deref() == Some("length") && acc.is_empty() && content.is_empty() {
            return Err("model hit its output limit without producing anything".into());
        }

        let tool_calls = if acc.is_empty() {
            None
        } else {
            Some(
                acc.into_iter()
                    .map(|a| ToolCall {
                        id: a.id,
                        kind: if a.kind.is_empty() {
                            "function".into()
                        } else {
                            a.kind
                        },
                        function: FunctionCall {
                            name: a.name,
                            arguments: a.arguments,
                        },
                    })
                    .collect(),
            )
        };

        let message = Message {
            role: "assistant".into(),
            content: if content.is_empty() {
                None
            } else {
                Some(content)
            },
            tool_calls,
            tool_call_id: None,
        };
        Ok((message, usage))
    }
}

#[derive(Default)]
struct ToolCallAccum {
    id: String,
    kind: String,
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
    usage: Option<RawUsage>,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
}

#[derive(Deserialize)]
struct RawUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
    #[serde(default)]
    cost: f64,
}

impl From<RawUsage> for Usage {
    fn from(u: RawUsage) -> Self {
        Self {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            // Some upstreams omit the total; derive it so compaction still triggers.
            total_tokens: if u.total_tokens > 0 {
                u.total_tokens
            } else {
                u.prompt_tokens + u.completion_tokens
            },
            cost: u.cost,
        }
    }
}

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    usage: Option<RawUsage>,
}

#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: Delta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct Delta {
    content: Option<String>,
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: u64,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}
