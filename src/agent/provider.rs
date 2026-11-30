//! OpenRouter chat-completions client. The only provider the agent speaks to.

use serde::{Deserialize, Serialize};
use serde_json::Value;

const ENDPOINT: &str = "https://openrouter.ai/api/v1/chat/completions";

/// One chat message. The `Option` fields map onto the OpenAI-compatible wire
/// format; absent fields are omitted rather than sent as `null` where possible.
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
    pub total_tokens: u64,
}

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

    /// Perform one completion. Returns the assistant message and token usage.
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
        let usage = parsed
            .usage
            .map(|u| Usage {
                total_tokens: u.total_tokens,
            })
            .unwrap_or_default();

        Ok((choice.message, usage))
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
    total_tokens: u64,
}
