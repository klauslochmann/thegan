//! LLM provider adapters: OpenRouter, OpenAI, Anthropic and Google (Gemini).
//!
//! The agent speaks one canonical shape internally — OpenAI-style chat messages
//! plus function tools. Each backend translates that to its own wire format and
//! translates the response back, so the agent loop never has to know which
//! vendor it is talking to.
//!
//! Two entry points: a blocking `complete` (used by compaction, distillation and
//! `--once`) and a streaming `stream_complete` used by the Telegram loop.

mod anthropic;
mod google;
mod openai;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::sync::Arc;
use std::time::Duration;

use anthropic::Anthropic;
use google::Google;
use openai::OpenAi;

/// Overall deadline for a non-streaming request (compaction, distillation, the
/// `--once` path). Override with `THEGAN_HTTP_TIMEOUT` (seconds).
const DEFAULT_HTTP_TIMEOUT: u64 = 120;
/// How long a streaming response may go without a single byte before we give
/// up. A stalled stream must never wedge the whole bot. Override with
/// `THEGAN_STREAM_STALL` (seconds).
const DEFAULT_STREAM_STALL: u64 = 60;

fn http_timeout() -> Duration {
    Duration::from_secs(env_u64("THEGAN_HTTP_TIMEOUT", DEFAULT_HTTP_TIMEOUT))
}

fn stream_stall() -> Duration {
    Duration::from_secs(env_u64("THEGAN_STREAM_STALL", DEFAULT_STREAM_STALL))
}

fn keepalive_secs() -> u64 {
    env_u64("THEGAN_TCP_KEEPALIVE", 30)
}

/// Extra attempts after a transient failure. Override with `THEGAN_RETRIES`.
fn retries() -> u32 {
    env::var("THEGAN_RETRIES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1)
}

/// A positive integer from the environment, or `default`.
pub(crate) fn env_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(default)
}

/// A string from the environment, or `default`.
pub(crate) fn env_str(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

/// A 4xx (other than 408/429) is the caller's fault — do not retry it. HTTP
/// failures are formatted `"<provider> <status>: …"`; anything else is treated
/// as transient (network, stall, truncated stream).
fn is_retryable(err: &str) -> bool {
    let rest = err.split_once(' ').map(|(_, r)| r).unwrap_or(err);
    let code: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    match code.parse::<u16>() {
        Ok(code) => code == 408 || code == 429 || code >= 500,
        Err(_) => true,
    }
}

/// Which upstream API to talk to (`THEGAN_PROVIDER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Api {
    OpenRouter,
    OpenAi,
    Anthropic,
    Google,
}

impl Api {
    /// Read `THEGAN_PROVIDER` (`openrouter` | `openai` | `anthropic` | `google`).
    /// Defaults to OpenRouter, so existing setups keep working unchanged.
    pub fn from_env() -> Result<Self, String> {
        match env::var("THEGAN_PROVIDER") {
            Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
                "" | "openrouter" => Ok(Api::OpenRouter),
                "openai" => Ok(Api::OpenAi),
                "anthropic" | "claude" => Ok(Api::Anthropic),
                "google" | "gemini" => Ok(Api::Google),
                other => Err(format!(
                    "THEGAN_PROVIDER={other:?} is not one of openrouter, openai, anthropic, google"
                )),
            },
            Err(_) => Ok(Api::OpenRouter),
        }
    }

    /// Short name used in the status footer and error messages.
    pub fn label(&self) -> &'static str {
        match self {
            Api::OpenRouter => "openrouter",
            Api::OpenAi => "openai",
            Api::Anthropic => "anthropic",
            Api::Google => "google",
        }
    }

    /// Environment variables that may hold this provider's API key, most
    /// specific first.
    fn key_vars(&self) -> &'static [&'static str] {
        match self {
            Api::OpenRouter => &["OPENROUTER_API_KEY"],
            Api::OpenAi => &["OPENAI_API_KEY"],
            Api::Anthropic => &["ANTHROPIC_API_KEY"],
            Api::Google => &["GOOGLE_API_KEY", "GEMINI_API_KEY"],
        }
    }

    /// The provider's API key from the environment.
    pub fn api_key(&self) -> Result<String, String> {
        for var in self.key_vars() {
            if let Ok(v) = env::var(var) {
                if !v.trim().is_empty() {
                    return Ok(v);
                }
            }
        }
        Err(format!("{} is not set", self.key_vars().join(" / ")))
    }

    fn backend(&self, api_key: &str, model: &str) -> Box<dyn Backend> {
        match self {
            Api::OpenRouter => Box::new(OpenAi::openrouter(api_key, model)),
            Api::OpenAi => Box::new(OpenAi::openai(api_key, model)),
            Api::Anthropic => Box::new(Anthropic::new(api_key, model)),
            Api::Google => Box::new(Google::new(api_key, model)),
        }
    }
}

/// One chat message in the canonical (OpenAI-compatible) shape. The `Option`
/// fields map onto the wire format; absent fields are omitted, not sent as
/// `null`.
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
    /// Charged amount in USD when the provider reports it (OpenRouter); 0 when
    /// unknown.
    pub cost: f64,
}

/// Partial tool call assembled while a stream is running.
#[derive(Default)]
pub(crate) struct ToolAccum {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub arguments: String,
}

/// State accumulated across a streaming response, shared by all backends.
#[derive(Default)]
pub(crate) struct StreamState {
    pub content: String,
    pub tool_calls: Vec<ToolAccum>,
    pub usage: Usage,
    /// Finish reason as reported by the provider (`stop`, `tool_use`,
    /// `end_turn`, `STOP`, …).
    pub finish: Option<String>,
    /// Set once the backend saw an explicit end-of-stream marker.
    pub done: bool,
    /// Maps an Anthropic content-block index onto a slot in `tool_calls`.
    pub slots: Vec<usize>,
}

impl StreamState {
    /// Tool accumulator for an OpenAI-style tool index (grows the vector).
    pub fn tool(&mut self, idx: usize) -> &mut ToolAccum {
        while self.tool_calls.len() <= idx {
            self.tool_calls.push(ToolAccum::default());
        }
        &mut self.tool_calls[idx]
    }

    /// Tool accumulator for an Anthropic content-block index.
    pub fn tool_by_block(&mut self, block: usize) -> &mut ToolAccum {
        let pos = match self.slots.iter().position(|&b| b == block) {
            Some(p) => p,
            None => {
                self.tool_calls.push(ToolAccum::default());
                self.slots.push(block);
                self.tool_calls.len() - 1
            }
        };
        &mut self.tool_calls[pos]
    }
}

/// Turn accumulated tool calls into canonical ones (empty args become `{}`).
pub(crate) fn tool_calls_from(acc: Vec<ToolAccum>) -> Option<Vec<ToolCall>> {
    if acc.is_empty() {
        return None;
    }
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
                    arguments: if a.arguments.trim().is_empty() {
                        "{}".into()
                    } else {
                        a.arguments
                    },
                },
            })
            .collect(),
    )
}

/// Assemble the final assistant message from a finished stream.
pub(crate) fn finalize(st: StreamState) -> Result<(Message, Usage), String> {
    // A stream that closed without an end marker and without a finish reason is
    // a truncated reply, not a complete one.
    if !st.done && st.finish.is_none() {
        return Err("stream ended unexpectedly (connection closed before completion)".into());
    }
    if st.finish.as_deref() == Some("length") && st.tool_calls.is_empty() && st.content.is_empty() {
        return Err("model hit its output limit without producing anything".into());
    }
    let message = Message {
        role: "assistant".into(),
        content: if st.content.is_empty() {
            None
        } else {
            Some(st.content)
        },
        tool_calls: tool_calls_from(st.tool_calls),
        tool_call_id: None,
    };
    Ok((message, st.usage))
}

/// One provider's wire format.
pub(crate) trait Backend: Send + Sync {
    fn label(&self) -> &'static str;
    /// Request URL (`stream` selects the streaming endpoint where it differs).
    fn url(&self, stream: bool) -> String;
    /// Attach credentials and any version headers.
    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder;
    /// Build the JSON request body.
    fn body(&self, messages: &[Message], tools: &[Value], stream: bool) -> Value;
    /// Parse a non-streaming response.
    fn parse(&self, v: Value) -> Result<(Message, Usage), String>;
    /// Fold one SSE `data:` payload into the streaming state.
    fn stream_event(
        &self,
        data: &str,
        st: &mut StreamState,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(), String>;
}

/// Cheap to clone (the HTTP client is internally reference-counted, the backend
/// is shared), so the agent can hand a copy to a background task.
#[derive(Clone)]
pub struct Provider {
    client: reqwest::Client,
    backend: Arc<dyn Backend>,
}

impl Provider {
    pub fn new(api: Api, api_key: &str, model: &str) -> Self {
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
            backend: Arc::from(api.backend(api_key, model)),
        }
    }

    /// Provider name for logs and the status footer ("openrouter", "openai", …).
    pub fn label(&self) -> &'static str {
        self.backend.label()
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
        let body = self.backend.body(messages, tools, false);
        let rb = self.backend.auth(self.client.post(self.backend.url(false)));
        let resp = rb
            .json(&body)
            .timeout(http_timeout())
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("{} {status}: {text}", self.backend.label()));
        }

        let parsed: Value = resp
            .json()
            .await
            .map_err(|e| format!("bad response: {e}"))?;
        self.backend.parse(parsed)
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
        let body = self.backend.body(messages, tools, true);
        let send = self
            .backend
            .auth(self.client.post(self.backend.url(true)))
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
            return Err(format!("{} {status}: {text}", self.backend.label()));
        }

        let mut st = StreamState::default();
        // Byte buffer: we only decode complete SSE lines, so a multi-byte
        // character split across two network chunks cannot be corrupted.
        let mut buf: Vec<u8> = Vec::new();
        let stall = stream_stall();

        // The stream is done at the provider's end marker; we must not wait for
        // the connection to close, because some upstreams keep it open (or keep
        // sending keep-alive bytes), which would hang the turn forever.
        'stream: loop {
            let chunk = match tokio::time::timeout(stall, resp.chunk()).await {
                Ok(Ok(Some(c))) => c,
                Ok(Ok(None)) => break,
                Ok(Err(e)) => return Err(format!("stream error: {e}")),
                Err(_) => {
                    // No data: fine if the provider already signalled the end.
                    if st.done || st.finish.is_some() {
                        break;
                    }
                    return Err(format!("stream stalled: no data for {}s", stall.as_secs()));
                }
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
                    st.done = true;
                    break 'stream;
                }
                self.backend.stream_event(data, &mut st, on_text)?;
                if st.done {
                    break 'stream;
                }
            }
        }

        finalize(st)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tools() -> Vec<Value> {
        vec![json!({
            "type": "function",
            "function": {
                "name": "bash",
                "description": "Run a shell command.",
                "parameters": { "type": "object", "properties": { "command": { "type": "string" } }, "required": ["command"] }
            }
        })]
    }

    fn history() -> Vec<Message> {
        vec![
            Message::system("be brief"),
            Message::user("list files"),
            Message {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "bash".into(),
                        arguments: "{\"command\":\"ls\"}".into(),
                    },
                }]),
                tool_call_id: None,
            },
            Message::tool("call_1", "a.txt\nb.txt"),
        ]
    }

    #[test]
    fn openai_body_is_passthrough() {
        let b = OpenAi::openrouter("k", "m");
        let body = b.body(&history(), &tools(), true);
        assert_eq!(body["model"], "m");
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][2]["tool_calls"][0]["function"]["name"], "bash");
        assert_eq!(body["messages"][3]["role"], "tool");
        assert_eq!(body["usage"]["include"], true); // OpenRouter-only field
        // OpenAI must not send OpenRouter's `usage.include`.
        let b = OpenAi::openai("k", "m");
        assert!(b.body(&history(), &tools(), true).get("usage").is_none());
    }

    #[test]
    fn anthropic_body_hoists_system_and_merges_tool_results() {
        let b = Anthropic::new("k", "claude-x");
        let body = b.body(&history(), &tools(), false);
        assert_eq!(body["system"], "be brief");
        assert_eq!(body["max_tokens"], 4096);
        // system is not a message
        assert_eq!(body["messages"][0]["role"], "user");
        // assistant carries a tool_use block
        let asst = &body["messages"][1];
        assert_eq!(asst["role"], "assistant");
        assert_eq!(asst["content"][0]["type"], "tool_use");
        assert_eq!(asst["content"][0]["input"]["command"], "ls");
        // the tool result is a user message with a tool_result block
        let tool = &body["messages"][2];
        assert_eq!(tool["role"], "user");
        assert_eq!(tool["content"][0]["type"], "tool_result");
        assert_eq!(tool["content"][0]["tool_use_id"], "call_1");
        // tools converted to input_schema
        assert_eq!(body["tools"][0]["name"], "bash");
        assert!(body["tools"][0].get("input_schema").is_some());
    }

    #[test]
    fn google_body_maps_function_call_and_response() {
        let b = Google::new("k", "gemini-x");
        let body = b.body(&history(), &tools(), false);
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be brief");
        assert_eq!(body["contents"][0]["role"], "user");
        let model = &body["contents"][1];
        assert_eq!(model["role"], "model");
        assert_eq!(model["parts"][0]["functionCall"]["name"], "bash");
        assert_eq!(model["parts"][0]["functionCall"]["args"]["command"], "ls");
        let resp = &body["contents"][2];
        assert_eq!(resp["role"], "user");
        assert_eq!(resp["parts"][0]["functionResponse"]["name"], "bash");
        assert!(resp["parts"][0]["functionResponse"]["response"]["result"].is_string());
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "bash");
    }

    #[test]
    fn anthropic_stream_assembles_text_and_tool_use() {
        let b = Anthropic::new("k", "claude-x");
        let mut st = StreamState::default();
        let mut seen = String::new();
        let mut sink = |s: &str| seen.push_str(s);
        b.stream_event(
            &json!({"type":"message_start","message":{"usage":{"input_tokens":10}}}).to_string(),
            &mut st,
            &mut sink,
        )
        .unwrap();
        b.stream_event(
            &json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"bash"}}).to_string(),
            &mut st,
            &mut sink,
        )
        .unwrap();
        b.stream_event(
            &json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}).to_string(),
            &mut st,
            &mut sink,
        )
        .unwrap();
        b.stream_event(
            &json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"ls\"}"}}).to_string(),
            &mut st,
            &mut sink,
        )
        .unwrap();
        b.stream_event(
            &json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}).to_string(),
            &mut st,
            &mut sink,
        )
        .unwrap();
        b.stream_event(&json!({"type":"message_stop"}).to_string(), &mut st, &mut sink)
            .unwrap();
        let (msg, usage) = finalize(st).unwrap();
        let call = &msg.tool_calls.unwrap()[0];
        assert_eq!(call.id, "t1");
        assert_eq!(call.function.name, "bash");
        assert_eq!(call.function.arguments, "{\"command\":\"ls\"}");
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 15);
    }

    #[test]
    fn google_stream_emits_text_and_tool_call() {
        let b = Google::new("k", "gemini-x");
        let mut st = StreamState::default();
        let mut seen = String::new();
        let mut sink = |s: &str| seen.push_str(s);
        b.stream_event(
            &json!({"candidates":[{"content":{"parts":[{"text":"hi "}]}}]}).to_string(),
            &mut st,
            &mut sink,
        )
        .unwrap();
        b.stream_event(
            &json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"bash","args":{"command":"ls"}}}]}}]}).to_string(),
            &mut st,
            &mut sink,
        )
        .unwrap();
        b.stream_event(
            &json!({"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":3,"totalTokenCount":10}}).to_string(),
            &mut st,
            &mut sink,
        )
        .unwrap();
        let (msg, usage) = finalize(st).unwrap();
        assert_eq!(seen, "hi ");
        assert_eq!(msg.content.as_deref(), Some("hi "));
        let call = &msg.tool_calls.unwrap()[0];
        assert_eq!(call.function.name, "bash");
        assert_eq!(call.function.arguments, "{\"command\":\"ls\"}");
        assert_eq!(usage.total_tokens, 10);
    }
}
