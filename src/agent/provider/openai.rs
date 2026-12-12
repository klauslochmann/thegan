//! OpenAI-compatible chat-completions backend.
//!
//! Serves both OpenRouter and OpenAI itself: the wire format is the same, they
//! differ only in URL, authentication and a couple of optional fields.

use serde::Deserialize;
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    endpoint, env_str, grown_max_tokens, max_tokens, Backend, Message, StreamState, ToolAccum,
    Usage, OPENAI_URL_ENV, OPENROUTER_URL_ENV,
};

const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const OPENAI_URL: &str = "https://api.openai.com/v1/chat/completions";

pub(crate) struct OpenAi {
    label: &'static str,
    key: String,
    model: String,
    url: String,
    /// OpenRouter accepts `usage: {"include": true}` and a `reasoning` object;
    /// OpenAI rejects unknown fields, so those are only sent for OpenRouter.
    openrouter: bool,
    /// Reasoning effort (`THEGAN_REASONING_EFFORT`), in the provider's spelling.
    reasoning_effort: Option<String>,
    /// `THEGAN_REASONING=off` asks the provider to omit reasoning tokens.
    /// `None` leaves the provider default.
    reasoning_enabled: Option<bool>,
    /// The output ceiling asked for, in tokens (`THEGAN_MAX_TOKENS`). Reasoning
    /// tokens count against it, so it is generous. `0` means no ceiling: the
    /// provider refused one, and the request takes the provider's own default.
    max_tokens: AtomicU64,
}

impl OpenAi {
    pub fn openrouter(key: &str, model: &str) -> Self {
        Self {
            label: "openrouter",
            key: key.into(),
            model: model.into(),
            url: endpoint(OPENROUTER_URL_ENV, OPENROUTER_URL),
            openrouter: true,
            reasoning_effort: reasoning_effort(),
            reasoning_enabled: reasoning_enabled(),
            max_tokens: AtomicU64::new(max_tokens()),
        }
    }

    // Pairs with `openrouter()`; the shared type name is deliberate.
    #[allow(clippy::self_named_constructors)]
    pub fn openai(key: &str, model: &str) -> Self {
        Self {
            label: "openai",
            key: key.into(),
            model: model.into(),
            url: endpoint(OPENAI_URL_ENV, OPENAI_URL),
            openrouter: false,
            reasoning_effort: reasoning_effort(),
            reasoning_enabled: reasoning_enabled(),
            max_tokens: AtomicU64::new(max_tokens()),
        }
    }
}

/// The reasoning effort, or `None` when nothing is stated.
fn reasoning_effort() -> Option<String> {
    let value = env_str(super::REASONING_EFFORT_ENV);
    (!value.trim().is_empty()).then_some(value)
}

/// `THEGAN_REASONING=off` asks the provider to omit reasoning tokens. Unset
/// leaves the provider default, which for a reasoning model is on.
fn reasoning_enabled() -> Option<bool> {
    match env_str(super::REASONING_ENV)
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" => None,
        "off" | "none" | "0" | "false" | "no" | "disabled" => Some(false),
        _ => Some(true),
    }
}

impl Backend for OpenAi {
    fn label(&self) -> &'static str {
        self.label
    }

    fn header_names(&self) -> Vec<&'static str> {
        vec!["authorization"]
    }

    fn url(&self, _stream: bool) -> String {
        self.url.clone()
    }

    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        rb.bearer_auth(&self.key)
    }

    fn grow_output_limit(&self) -> bool {
        let current = self.max_tokens.load(Ordering::Relaxed);
        if current == 0 {
            return false;
        }
        let next = grown_max_tokens(current);
        if next <= current {
            return false;
        }
        self.max_tokens.store(next, Ordering::Relaxed);
        true
    }

    fn refuse_output_cap(&self) {
        self.max_tokens.store(0, Ordering::Relaxed);
    }

    fn body(&self, messages: &[Message], tools: &[Value], stream: bool) -> Value {
        // Some models (DeepSeek-class) require every assistant message to carry
        // its reasoning back — Pi calls this `requiresReasoningContentOnAssistantMessages`.
        // When reasoning is asked for on OpenRouter, make sure the field is
        // present: the message's stored text, or empty when the turn had none.
        let messages: Vec<Message> = if self.openrouter
            && (self.reasoning_effort.is_some() || self.reasoning_enabled == Some(true))
        {
            messages
                .iter()
                .cloned()
                .map(|mut m| {
                    if m.role == "assistant" && m.reasoning_content.is_none() {
                        m.reasoning_content = Some(String::new());
                    }
                    m
                })
                .collect()
        } else {
            messages.to_vec()
        };
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
        });
        // The ceiling that leaves room for the reasoning tokens as well as the
        // answer. OpenAI reads `max_completion_tokens` on its reasoning models
        // and rejects `max_tokens` there; OpenRouter takes `max_tokens`.
        let ceiling = self.max_tokens.load(Ordering::Relaxed);
        if ceiling > 0 {
            let field = if self.openrouter {
                "max_tokens"
            } else {
                "max_completion_tokens"
            };
            body[field] = serde_json::json!(ceiling);
        }
        if stream {
            body["stream"] = serde_json::json!(true);
            body["stream_options"] = serde_json::json!({ "include_usage": true });
        }
        if self.openrouter {
            body["usage"] = serde_json::json!({ "include": true });
            // `require_parameters` deliberates between a 404 and a silently
            // dropped parameter: it asks OpenRouter to route only to endpoints
            // that advertise everything in the request. The client relaxes it
            // when the pool refuses the filter outright.
            body["provider"] = serde_json::json!({ "require_parameters": true });
            let mut reasoning = serde_json::Map::new();
            if let Some(effort) = &self.reasoning_effort {
                reasoning.insert("effort".into(), serde_json::json!(effort));
            }
            if let Some(enabled) = self.reasoning_enabled {
                reasoning.insert("enabled".into(), serde_json::json!(enabled));
            }
            if !reasoning.is_empty() {
                body["reasoning"] = Value::Object(reasoning);
            }
        } else if let Some(effort) = &self.reasoning_effort {
            // OpenAI has no `reasoning` object — it would be rejected as
            // unknown — and reads a flat `reasoning_effort`. On OpenAI the
            // effort is what makes a tool call possible at all: Chat
            // Completions refuses a function tool while reasoning is on.
            body["reasoning_effort"] = serde_json::json!(effort);
        }
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
        }
        body
    }

    fn parse(&self, v: Value) -> Result<(Message, Usage), String> {
        let parsed: ChatResponse =
            serde_json::from_value(v).map_err(|e| format!("bad response: {e}"))?;
        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or("empty choices array")?;
        let usage = parsed.usage.map(Usage::from).unwrap_or_default();
        Ok((choice.message, usage))
    }

    fn stream_event(
        &self,
        data: &str,
        st: &mut StreamState,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(), String> {
        let parsed: StreamChunk = match serde_json::from_str(data) {
            Ok(p) => p,
            Err(_) => {
                // Mid-stream errors arrive as `{"error": {...}}` — surface them
                // instead of silently producing an empty turn.
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    if let Some(err) = v.get("error") {
                        return Err(stream_error(self.label, err));
                    }
                }
                return Ok(());
            }
        };
        if let Some(err) = parsed.error {
            return Err(stream_error(self.label, &err));
        }
        if let Some(u) = parsed.usage {
            st.usage = Usage::from(u);
        }
        for choice in parsed.choices {
            if let Some(fr) = choice.finish_reason {
                st.finish = Some(fr);
            }
            // The model's reasoning, when the provider streams it. Kept for the
            // assistant message: some models require it back on the next
            // request, and a run that drops it cannot see its own plan.
            if let Some(r) = choice
                .delta
                .reasoning
                .as_deref()
                .or(choice.delta.reasoning_content.as_deref())
            {
                st.reasoning.push_str(r);
            }
            if let Some(text) = choice.delta.content {
                if !text.is_empty() {
                    st.content.push_str(&text);
                    on_text(&text);
                }
            }
            if let Some(tcs) = choice.delta.tool_calls {
                for tc in tcs {
                    if tc.index as usize >= super::MAX_TOOL_CALLS {
                        return Err(format!(
                            "{} stream: tool index {} out of range",
                            self.label, tc.index
                        ));
                    }
                    let a: &mut ToolAccum = st.tool(tc.index as usize);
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
        Ok(())
    }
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
    // Present only when the request opted in (OpenRouter `usage.include`);
    // `None` otherwise, so a plain OpenAI response reads as unknown, not free.
    #[serde(default)]
    cost: Option<f64>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
}

#[derive(Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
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
            reasoning_tokens: u.completion_tokens_details.and_then(|d| d.reasoning_tokens),
        }
    }
}

/// The message of a mid-stream `error` object.
fn stream_error(label: &str, err: &Value) -> String {
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| err.to_string());
    format!("{label} stream error: {msg}")
}

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    usage: Option<RawUsage>,
    /// A mid-stream failure (`{"error": {...}}`). Without the field the
    /// payload would parse as an empty chunk and the error would vanish.
    #[serde(default)]
    error: Option<Value>,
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
    /// OpenRouter spells the streamed reasoning `reasoning`; some upstreams use
    /// `reasoning_content`. Either way it is the model's thinking for this turn.
    reasoning: Option<String>,
    reasoning_content: Option<String>,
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
