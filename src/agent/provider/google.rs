//! Google Gemini backend (`generativelanguage.googleapis.com`).
//!
//! Differences from the OpenAI shape that this adapter absorbs:
//! - contents use roles `user` / `model` and `parts`;
//! - the system prompt is a separate `systemInstruction`;
//! - tools are `{functionDeclarations: [{name, description, parametersJsonSchema}]}`;
//! - tool calls are `functionCall` parts and their results `functionResponse`
//!   parts inside a *user* turn; Gemini has no call ids, so we synthesise them
//!   (`call_0`, …) and resolve the function name back from the history.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

use super::{
    endpoint, grown_max_tokens, max_tokens, Backend, Content, FunctionCall, Message, Part,
    StreamState, ToolCall, Usage, GOOGLE_URL_ENV,
};

const GOOGLE_BASE: &str = "https://generativelanguage.googleapis.com/v1beta/models";

/// Gemini refuses a prompt with `promptFeedback.blockReason` and no
/// candidates. Without this the refusal reads as an empty or broken response.
fn prompt_blocked(v: &Value) -> Option<String> {
    let reason = v.pointer("/promptFeedback/blockReason")?.as_str()?;
    let detail = v
        .pointer("/promptFeedback/blockReasonMessage")
        .and_then(Value::as_str)
        .map(|m| format!(": {m}"))
        .unwrap_or_default();
    Some(format!("google blocked the prompt ({reason}){detail}"))
}

pub(crate) struct Google {
    key: String,
    model: String,
    base: String,
    /// The output ceiling, in tokens (`THEGAN_MAX_TOKENS`). Reasoning tokens
    /// count against it, so the default is generous. `0` means a provider
    /// refused the ceiling and the request goes without one.
    max_tokens: AtomicU64,
}

impl Google {
    pub fn new(key: &str, model: &str) -> Self {
        Self {
            key: key.into(),
            model: model.into(),
            base: endpoint(GOOGLE_URL_ENV, GOOGLE_BASE),
            max_tokens: AtomicU64::new(max_tokens()),
        }
    }
}

/// Canonical tools (OpenAI shape) to Gemini's function declarations.
///
/// The schema goes in `parametersJsonSchema`, which takes JSON Schema as is:
/// the older `parameters` field accepts only an OpenAPI subset and rejects
/// the whole request over keywords such as `additionalProperties`. `$schema`
/// is dropped; it only names the dialect.
fn convert_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|t| {
            let f = t.get("function")?;
            let mut schema = f
                .get("parameters")
                .cloned()
                .unwrap_or(json!({"type": "object", "properties": {}}));
            if let Some(obj) = schema.as_object_mut() {
                obj.remove("$schema");
            }
            Some(json!({
                "name": f.get("name")?,
                "description": f.get("description").cloned().unwrap_or(json!("")),
                "parametersJsonSchema": schema,
            }))
        })
        .collect()
}

/// A user turn as Gemini parts: text plus inline (base64) images.
fn user_parts(content: Option<&Content>) -> Vec<Value> {
    match content {
        Some(Content::Parts(parts)) => parts
            .iter()
            .map(|p| match p {
                Part::Text(t) => json!({"text": t}),
                Part::Image { mime, data } => json!({
                    "inlineData": { "mimeType": mime, "data": data }
                }),
            })
            .collect(),
        other => vec![json!({"text": other.map(Content::text).unwrap_or_default()})],
    }
}

impl Backend for Google {
    fn label(&self) -> &'static str {
        "google"
    }

    fn header_names(&self) -> Vec<&'static str> {
        vec!["x-goog-api-key"]
    }

    fn url(&self, stream: bool) -> String {
        if stream {
            format!("{}/{}:streamGenerateContent?alt=sse", self.base, self.model)
        } else {
            format!("{}/{}:generateContent", self.base, self.model)
        }
    }

    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        rb.header("x-goog-api-key", &self.key)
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

    fn body(&self, messages: &[Message], tools: &[Value], _stream: bool) -> Value {
        let mut system = String::new();
        let mut contents: Vec<Value> = Vec::new();
        // id -> function name, so a tool result can be reported back by name.
        let mut names: HashMap<String, String> = HashMap::new();
        // Consecutive tool results must share one user turn.
        let mut merging_tool_results = false;

        for m in messages {
            match m.role.as_str() {
                "system" => {
                    if let Some(c) = &m.content {
                        let text = c.text();
                        if !text.is_empty() {
                            if !system.is_empty() {
                                system.push_str("\n\n");
                            }
                            system.push_str(&text);
                        }
                    }
                }
                "assistant" => {
                    merging_tool_results = false;
                    let mut parts: Vec<Value> = Vec::new();
                    if let Some(c) = &m.content {
                        let text = c.text();
                        if !text.is_empty() {
                            parts.push(json!({"text": text}));
                        }
                    }
                    if let Some(calls) = &m.tool_calls {
                        for tc in calls {
                            names.insert(tc.id.clone(), tc.function.name.clone());
                            let args: Value = match serde_json::from_str(&tc.function.arguments) {
                                Ok(v) => v,
                                Err(e) => {
                                    crate::error!(
                                        "google: tool call {} has invalid JSON arguments: {e}",
                                        tc.function.name
                                    );
                                    json!({})
                                }
                            };
                            let mut part = json!({
                                "functionCall": { "name": tc.function.name, "args": args }
                            });
                            // Gemini rejects a replayed call whose signature
                            // is missing (400 "missing a thought_signature").
                            if let Some(sig) = &tc.signature {
                                part["thoughtSignature"] = json!(sig);
                            }
                            parts.push(part);
                        }
                    }
                    contents.push(json!({"role": "model", "parts": parts}));
                }
                "tool" => {
                    let name = match m.tool_call_id.as_ref().and_then(|id| names.get(id)) {
                        Some(name) => name.clone(),
                        None => {
                            crate::error!(
                                "google: tool result has no matching call id; sending name \"unknown\""
                            );
                            "unknown".into()
                        }
                    };
                    let part = json!({
                        "functionResponse": {
                            "name": name,
                            "response": { "result": m.text_content() }
                        }
                    });
                    if merging_tool_results {
                        if let Some(last) = contents.last_mut() {
                            if let Some(arr) = last["parts"].as_array_mut() {
                                arr.push(part);
                                continue;
                            }
                        }
                    }
                    contents.push(json!({"role": "user", "parts": [part]}));
                    merging_tool_results = true;
                }
                _ => {
                    merging_tool_results = false;
                    contents.push(json!({
                        "role": "user",
                        "parts": user_parts(m.content.as_ref())
                    }));
                }
            }
        }

        let mut body = json!({ "contents": contents });
        if !system.is_empty() {
            body["systemInstruction"] = json!({ "parts": [{ "text": system }] });
        }
        if !tools.is_empty() {
            body["tools"] = json!([{ "functionDeclarations": convert_tools(tools) }]);
        }
        if self.max_tokens.load(Ordering::Relaxed) > 0 {
            body["generationConfig"] =
                json!({ "maxOutputTokens": self.max_tokens.load(Ordering::Relaxed) });
        }
        body
    }

    fn parse(&self, v: Value) -> Result<(Message, Usage), String> {
        if let Some(blocked) = prompt_blocked(&v) {
            return Err(blocked);
        }
        let cand = v
            .pointer("/candidates/0")
            .cloned()
            .ok_or_else(|| "empty candidates array".to_string())?;
        let parts = cand
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        for p in parts {
            if let Some(t) = p.get("text").and_then(Value::as_str) {
                content.push_str(t);
            }
            if let Some(fc) = p.get("functionCall") {
                let name = fc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(ToolCall {
                    id: format!("call_{}", tool_calls.len()),
                    kind: "function".into(),
                    function: FunctionCall {
                        name,
                        arguments: args.to_string(),
                    },
                    signature: thought_signature(&p),
                });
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
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| err.to_string());
            return Err(format!("google stream error: {msg}"));
        }
        if v.get("usageMetadata").is_some() {
            st.usage = usage_from(&v);
        }
        let Some(cand) = v.pointer("/candidates/0") else {
            // Usage-only events carry no candidate either; a blocked prompt is
            // told apart by its `promptFeedback`.
            return match prompt_blocked(&v) {
                Some(blocked) => Err(blocked),
                None => Ok(()),
            };
        };
        if let Some(fr) = cand.get("finishReason").and_then(Value::as_str) {
            st.finish = Some(fr.into());
        }
        if let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) {
            for p in parts {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        st.content.push_str(t);
                        on_text(t);
                    }
                }
                if let Some(fc) = p.get("functionCall") {
                    let idx = st.tool_calls.len();
                    if idx >= super::MAX_TOOL_CALLS {
                        return Err("google stream: too many tool calls".into());
                    }
                    let a = st.tool(idx);
                    a.id = format!("call_{idx}");
                    a.kind = "function".into();
                    a.name = fc.get("name").and_then(Value::as_str).unwrap_or("").into();
                    a.arguments = fc
                        .get("args")
                        .cloned()
                        .unwrap_or_else(|| json!({}))
                        .to_string();
                    a.signature = thought_signature(p);
                }
            }
        }
        Ok(())
    }
}

/// The `thoughtSignature` Gemini puts next to a `functionCall` part.
fn thought_signature(part: &Value) -> Option<String> {
    part.get("thoughtSignature")
        .and_then(Value::as_str)
        .map(String::from)
}

fn usage_from(v: &Value) -> Usage {
    let p = v
        .pointer("/usageMetadata/promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let c = v
        .pointer("/usageMetadata/candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let t = v
        .pointer("/usageMetadata/totalTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        prompt_tokens: p,
        completion_tokens: c,
        total_tokens: if t > 0 { t } else { p + c },
        // Gemini reports no charge; leave it unknown unless THEGAN_PRICE_*
        // configures one.
        cost: None,
        reasoning_tokens: None,
    }
}
