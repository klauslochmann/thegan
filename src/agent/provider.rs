//! OpenRouter chat-completions client. The only provider the agent speaks to.
//!
//! Two entry points: a blocking `complete` (used by compaction and `--once`)
//! and a streaming `stream_complete` used by the Telegram loop.

use serde::{Deserialize, Serialize};
use serde_json::Value;

const ENDPOINT: &str = "https://openrouter.ai/api/v1/chat/completions";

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
        Self {
            client: reqwest::Client::new(),
            api_key: api_key.into(),
            model: model.into(),
        }
    }

    /// Perform one blocking completion. Returns the assistant message and usage.
    pub async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
    ) -> Result<(Message, Usage), String> {
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
        });
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
        }

        let resp = self
            .client
            .post(ENDPOINT)
            .bearer_auth(&self.api_key)
            .json(&body)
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

    /// Streaming completion. `on_text` is called for every content delta.
    pub async fn stream_complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        mut on_text: impl FnMut(&str),
    ) -> Result<(Message, Usage), String> {
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
        }

        let mut resp = self
            .client
            .post(ENDPOINT)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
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

        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("stream error: {e}"))?
        {
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line[..line.len() - 1]);
                let line = line.trim_end_matches('\r');
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let Ok(parsed) = serde_json::from_str::<StreamChunk>(data) else {
                    continue;
                };
                if let Some(u) = parsed.usage {
                    usage = Usage::from(u);
                }
                for choice in parsed.choices {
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
    total_tokens: u64,
}

impl From<RawUsage> for Usage {
    fn from(u: RawUsage) -> Self {
        Self {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            total_tokens: u.total_tokens,
        }
    }
}

#[derive(Deserialize)]
struct StreamChunk {
    choices: Vec<StreamChoice>,
    usage: Option<RawUsage>,
}

#[derive(Deserialize)]
struct StreamChoice {
    delta: Delta,
}

#[derive(Deserialize)]
struct Delta {
    content: Option<String>,
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Deserialize)]
struct ToolCallDelta {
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
