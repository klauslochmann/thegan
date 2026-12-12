//! Anthropic Messages API backend (`https://api.anthropic.com/v1/messages`).
//!
//! Differences from the OpenAI shape that this adapter absorbs:
//! - the system prompt is a top-level `system` field, not a message;
//! - tools use `{name, description, input_schema}`;
//! - assistant tool calls are `tool_use` content blocks and their results are
//!   `tool_result` blocks inside a *user* message;
//! - streaming uses typed events (`content_block_delta`, `message_delta`, …).

use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    endpoint, grown_max_tokens, max_tokens, Backend, Content, Message, Part, StreamState, Usage,
    ANTHROPIC_URL_ENV,
};

const ANTHROPIC_URL: &str = "https://api.anthropic.com/v1/messages";

/// `max_tokens` after the provider refused the configured ceiling. 4096 is
/// the output limit of the smallest Claude models, so every model accepts it.
const REFUSED_CAP_FALLBACK: u64 = 4096;
const ANTHROPIC_VERSION: &str = "2023-06-01";

pub(crate) struct Anthropic {
    key: String,
    model: String,
    url: String,
    /// Anthropic requires `max_tokens`, and reasoning tokens count against it,
    /// so the ceiling is generous (`THEGAN_MAX_TOKENS`). `0` means a provider
    /// refused it and the request goes without one.
    max_tokens: AtomicU64,
}

impl Anthropic {
    pub fn new(key: &str, model: &str) -> Self {
        Self {
            key: key.into(),
            model: model.into(),
            url: endpoint(ANTHROPIC_URL_ENV, ANTHROPIC_URL),
            max_tokens: AtomicU64::new(max_tokens()),
        }
    }
}

/// Canonical tools (OpenAI shape) to Anthropic's `{name, description,
/// input_schema}`.
fn convert_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|t| {
            let f = t.get("function")?;
            Some(json!({
                "name": f.get("name")?,
                "description": f.get("description").cloned().unwrap_or(json!("")),
                "input_schema": f
                    .get("parameters")
                    .cloned()
                    .unwrap_or(json!({"type": "object", "properties": {}})),
            }))
        })
        .collect()
}

/// A user turn as Anthropic content blocks: text plus base64 images. Text that
/// is empty or only whitespace is dropped: the Messages API rejects the whole
/// request with a 400 ("text content blocks must contain non-whitespace text")
/// rather than ignoring such a block. A turn that has nothing left gets a
/// placeholder block instead of an empty content array — also a 400 — and the
/// message is kept, because dropping it would break the user/assistant
/// alternation the API requires.
fn user_blocks(content: Option<&Content>) -> Vec<Value> {
    let mut blocks: Vec<Value> = Vec::new();
    match content {
        Some(Content::Parts(parts)) => {
            for p in parts {
                match p {
                    Part::Text(t) if t.trim().is_empty() => {}
                    Part::Text(t) => blocks.push(json!({"type": "text", "text": t})),
                    Part::Image { mime, data } => blocks.push(json!({
                        "type": "image",
                        "source": { "type": "base64", "media_type": mime, "data": data }
                    })),
                }
            }
        }
        other => {
            let text = other.map(Content::text).unwrap_or_default();
            if !text.trim().is_empty() {
                blocks.push(json!({"type": "text", "text": text}));
            }
        }
    }
    if blocks.is_empty() {
        blocks.push(json!({"type": "text", "text": EMPTY_TURN}));
    }
    blocks
}

/// Stands in for a turn that carries no usable text or image, so that no
/// request ever leaves with a blank block. Visible to the model, which is the
/// point: it can say what it makes of an empty turn.
const EMPTY_TURN: &str = "(no text content)";

impl Backend for Anthropic {
    fn label(&self) -> &'static str {
        "anthropic"
    }

    fn header_names(&self) -> Vec<&'static str> {
        vec!["x-api-key", "anthropic-version"]
    }

    fn url(&self, _stream: bool) -> String {
        self.url.clone()
    }

    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        rb.header("x-api-key", &self.key)
            .header("anthropic-version", ANTHROPIC_VERSION)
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

    /// Anthropic requires `max_tokens`, so a refused ceiling is replaced by
    /// one every Claude model accepts rather than removed.
    fn drop_output_cap(&self, body: &mut Value) {
        body["max_tokens"] = json!(REFUSED_CAP_FALLBACK);
    }

    fn body(&self, messages: &[Message], tools: &[Value], stream: bool) -> Value {
        let mut system = String::new();
        let mut out: Vec<Value> = Vec::new();
        // Consecutive tool results must share one user message.
        let mut merging_tool_results = false;

        for m in messages {
            match m.role.as_str() {
                "system" => {
                    if let Some(c) = &m.content {
                        let text = c.text();
                        // The top-level `system` field is validated the same
                        // way as a text block, so a blank part is dropped here
                        // too rather than sent.
                        if !text.trim().is_empty() {
                            if !system.is_empty() {
                                system.push_str("\n\n");
                            }
                            system.push_str(&text);
                        }
                    }
                }
                "tool" => {
                    let block = json!({
                        "type": "tool_result",
                        "tool_use_id": m.tool_call_id.clone().unwrap_or_default(),
                        "content": m.text_content(),
                    });
                    if merging_tool_results {
                        if let Some(last) = out.last_mut() {
                            if let Some(arr) = last["content"].as_array_mut() {
                                arr.push(block);
                                continue;
                            }
                        }
                    }
                    out.push(json!({"role": "user", "content": [block]}));
                    merging_tool_results = true;
                }
                "assistant" => {
                    merging_tool_results = false;
                    let mut blocks: Vec<Value> = Vec::new();
                    if let Some(c) = &m.content {
                        let text = c.text();
                        // Whitespace-only text is rejected just like an empty
                        // string: a tool-only turn that came back as "\n\n"
                        // must not carry a text block at all.
                        if !text.trim().is_empty() {
                            blocks.push(json!({"type": "text", "text": text}));
                        }
                    }
                    if let Some(calls) = &m.tool_calls {
                        for tc in calls {
                            let input: Value = match serde_json::from_str(&tc.function.arguments) {
                                Ok(v) => v,
                                Err(e) => {
                                    crate::error!(
                                        "anthropic: tool call {} has invalid JSON arguments: {e}",
                                        tc.function.name
                                    );
                                    json!({})
                                }
                            };
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": tc.id,
                                "name": tc.function.name,
                                "input": input,
                            }));
                        }
                    }
                    if blocks.is_empty() {
                        // A blank turn is a 400 on the wire, and dropping it
                        // would leave two user messages in a row — also a 400.
                        blocks.push(json!({"type": "text", "text": EMPTY_TURN}));
                    }
                    out.push(json!({"role": "assistant", "content": blocks}));
                }
                _ => {
                    merging_tool_results = false;
                    out.push(json!({
                        "role": "user",
                        "content": user_blocks(m.content.as_ref()),
                    }));
                }
            }
        }

        let mut body = json!({
            "model": self.model,
            "messages": out,
        });
        // Anthropic requires `max_tokens`. `0` means the provider refused the
        // configured ceiling; the request then asks for a modest one that
        // every model accepts.
        let ceiling = match self.max_tokens.load(Ordering::Relaxed) {
            0 => REFUSED_CAP_FALLBACK,
            ceiling => ceiling,
        };
        body["max_tokens"] = json!(ceiling);
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        if !tools.is_empty() {
            body["tools"] = json!(convert_tools(tools));
        }
        if stream {
            body["stream"] = json!(true);
        }
        body
    }

    fn parse(&self, v: Value) -> Result<(Message, Usage), String> {
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let blocks = v
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for b in blocks {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        content.push_str(t);
                    }
                }
                Some("tool_use") => {
                    tool_calls.push(super::ToolCall {
                        id: b.get("id").and_then(Value::as_str).unwrap_or("").into(),
                        kind: "function".into(),
                        function: super::FunctionCall {
                            name: b.get("name").and_then(Value::as_str).unwrap_or("").into(),
                            arguments: b
                                .get("input")
                                .cloned()
                                .unwrap_or_else(|| json!({}))
                                .to_string(),
                        },
                        signature: None,
                    });
                }
                _ => {}
            }
        }
        let message = Message {
            role: "assistant".into(),
            content: if content.is_empty() {
                None
            } else {
                Some(Content::Text(content))
            },
            tool_calls: if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
            tool_call_id: None,
            reasoning_content: None,
        };
        Ok((message, usage_from(&v)))
    }

    fn stream_event(
        &self,
        data: &str,
        st: &mut StreamState,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(), String> {
        let v: Value = serde_json::from_str(data).map_err(|e| format!("bad stream chunk: {e}"))?;
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                if let Some(p) = v
                    .pointer("/message/usage/input_tokens")
                    .and_then(Value::as_u64)
                {
                    st.usage.prompt_tokens = p;
                }
            }
            "content_block_start" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(cb) = v.get("content_block") {
                    if cb.get("type").and_then(Value::as_str) == Some("tool_use") {
                        if idx >= super::MAX_TOOL_CALLS {
                            return Err("anthropic stream: block index out of range".into());
                        }
                        let a = st.tool_by_block(idx);
                        a.id = cb.get("id").and_then(Value::as_str).unwrap_or("").into();
                        a.kind = "function".into();
                        a.name = cb.get("name").and_then(Value::as_str).unwrap_or("").into();
                    }
                }
            }
            "content_block_delta" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(d) = v.get("delta") {
                    match d.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(t) = d.get("text").and_then(Value::as_str) {
                                if !t.is_empty() {
                                    st.content.push_str(t);
                                    on_text(t);
                                }
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(pj) = d.get("partial_json").and_then(Value::as_str) {
                                if idx >= super::MAX_TOOL_CALLS {
                                    return Err("anthropic stream: block index out of range".into());
                                }
                                st.tool_by_block(idx).arguments.push_str(pj);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(o) = v.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                    st.usage.completion_tokens = o;
                }
                if let Some(sr) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    st.finish = Some(sr.into());
                }
            }
            "message_stop" => st.done = true,
            "error" => {
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_string();
                return Err(format!("anthropic stream error: {msg}"));
            }
            _ => {}
        }
        st.usage.total_tokens = st.usage.prompt_tokens + st.usage.completion_tokens;
        Ok(())
    }
}

fn usage_from(v: &Value) -> Usage {
    let p = v
        .pointer("/usage/input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let c = v
        .pointer("/usage/output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        prompt_tokens: p,
        completion_tokens: c,
        total_tokens: p + c,
        // Anthropic reports no charge; leave it unknown unless THEGAN_PRICE_*
        // configures one.
        cost: None,
        reasoning_tokens: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Messages API answers a request with an empty content array, or with
    /// a text block that is blank, with a 400 for the whole turn: "text content
    /// blocks must contain non-whitespace text".
    fn assert_no_blank_blocks(body: &Value) {
        if let Some(system) = body.get("system").and_then(Value::as_str) {
            assert!(!system.trim().is_empty(), "blank system prompt");
        }
        let messages = body["messages"].as_array().expect("messages array");
        assert!(!messages.is_empty(), "no messages at all");
        for m in messages {
            let blocks = m["content"].as_array().expect("content array");
            assert!(!blocks.is_empty(), "empty content array: {m}");
            for b in blocks {
                if b["type"] == "text" {
                    let text = b["text"].as_str().unwrap_or_default();
                    assert!(!text.trim().is_empty(), "blank text block: {m}");
                }
            }
        }
    }

    #[test]
    fn blank_user_text_becomes_a_placeholder_not_an_empty_block() {
        let blocks = user_blocks(Some(&Content::Text("  \n".into())));
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        assert!(!blocks[0]["text"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .is_empty());
        // A turn without content at all is the same case.
        assert_eq!(user_blocks(None).len(), 1);
        assert_eq!(user_blocks(Some(&Content::Parts(Vec::new()))).len(), 1);
        // Real text passes through untouched.
        let blocks = user_blocks(Some(&Content::Text("hello".into())));
        assert_eq!(blocks[0]["text"], json!("hello"));
    }

    #[test]
    fn an_image_only_turn_keeps_its_image_and_no_placeholder() {
        let blocks = user_blocks(Some(&Content::Parts(vec![
            Part::Text("   ".into()),
            Part::Image {
                mime: "image/jpeg".into(),
                data: "AAAA".into(),
            },
        ])));
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        assert_eq!(blocks[0]["type"], json!("image"));
        assert_eq!(blocks[0]["source"]["media_type"], json!("image/jpeg"));
    }

    #[test]
    fn no_request_carries_an_empty_content_block() {
        let backend = Anthropic::new("test-key", "test-model");
        let messages = vec![
            Message::system("  \n"),
            Message::system("real system prompt"),
            Message::user("   "),
            Message {
                role: "assistant".into(),
                content: Some(Content::Text("\n\n".into())),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            Message::user_parts(vec![Part::Text(String::new())]),
            Message::user("real question"),
        ];
        for stream in [false, true] {
            let body = backend.body(&messages, &[], stream);
            assert_eq!(body["system"], json!("real system prompt"));
            assert_no_blank_blocks(&body);
        }
    }
}
