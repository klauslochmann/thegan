//! LLM provider adapters: OpenRouter, OpenAI, Anthropic and Google (Gemini).
//!
//! The agent speaks one canonical shape internally — OpenAI-style chat messages
//! plus function tools. Each backend translates that to its own wire format and
//! translates the response back, so the agent loop never has to know which
//! vendor it is talking to.
//!
//! Two entry points: a blocking `complete` (used by compaction and distillation) and a
//! streaming `stream_complete` used by the interactive loops.

mod anthropic;
mod google;
mod openai;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use anthropic::Anthropic;
use google::Google;
use openai::OpenAi;

/// Overall deadline for a non-streaming request (compaction and
/// distillation). Override with `THEGAN_HTTP_TIMEOUT` (seconds).
const DEFAULT_HTTP_TIMEOUT: u64 = 120;
/// How long a streaming response may go without a single byte before we give
/// up. A stalled stream must never wedge the whole bot. Override with
/// `THEGAN_STREAM_STALL` (seconds).
const DEFAULT_STREAM_STALL: u64 = 60;
/// Hard cap on one incomplete SSE line buffered while waiting for its newline.
/// An upstream that streams endless bytes without `\n` must not grow the buffer
/// without bound (the stall timer never fires while bytes keep arriving).
const MAX_SSE_LINE: usize = 1024 * 1024;
/// Hard cap on tool calls accumulated from one stream. A malformed upstream
/// index must not be able to grow the accumulator vector to arbitrary size.
pub(crate) const MAX_TOOL_CALLS: usize = 64;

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
///
/// Five: a rate limit or a cold gateway is worth waiting out, and the backoff
/// below keeps those attempts from arriving as one burst.
const DEFAULT_RETRIES: u32 = 5;

fn retries() -> u32 {
    env::var("THEGAN_RETRIES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(DEFAULT_RETRIES)
}

/// The base delay of the retry backoff. Override with `THEGAN_RETRY_BASE_MS`.
fn retry_base_ms() -> u64 {
    env_u64("THEGAN_RETRY_BASE_MS", 1_000)
}

/// The output ceiling asked of every provider, in tokens
/// (`THEGAN_MAX_TOKENS`).
///
/// A reasoning model spends part of its output budget on tokens nobody sees,
/// and both parts count against the same ceiling. Ask for too little and the
/// model can end the stream with `finish_reason: length` and no content at all:
/// the thinking used the room the answer needed. The default is therefore
/// generous. Set the variable lower for a model whose own output maximum is
/// smaller; Thegan drops the ceiling by itself if a provider refuses it, and
/// raises it once if a reply is cut off with nothing in it.
pub const MAX_TOKENS_ENV: &str = "THEGAN_MAX_TOKENS";

/// Generous, because the reasoning tokens count against it too.
const DEFAULT_MAX_TOKENS: u64 = 32_000;

/// The most `grow_output_limit` will ask for: one doubling past the default,
/// and no further. Past this the request is likelier to be refused (over the
/// model's output maximum, or past the context window) than to succeed.
const MAX_TOKENS_CEILING: u64 = 64_000;

/// The ceiling `THEGAN_MAX_TOKENS` asks for.
fn max_tokens() -> u64 {
    env_u64(MAX_TOKENS_ENV, DEFAULT_MAX_TOKENS).max(1)
}

/// The ceiling to ask for after a reply was cut off with nothing in it: double,
/// but never past [`MAX_TOKENS_CEILING`]. A value that cannot grow says so.
fn grown_max_tokens(current: u64) -> u64 {
    current.saturating_mul(2).min(MAX_TOKENS_CEILING)
}

/// The delay before retry `attempt` (1-based), growing exponentially and capped.
///
/// Attempt `i` waits `base * 2^(i-1)` — base is `THEGAN_RETRY_BASE_MS` (1 s) —
/// capped at 30 s, with up to a quarter of that as jitter. The jitter matters
/// when several runs fail at once: errwise runs units in parallel, and without
/// it they would all come back at the same moment and be rate limited again.
fn backoff(base_ms: u64, attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(6);
    let capped = base_ms.saturating_mul(1u64 << shift).min(30_000);
    let quarter = capped / 4;
    let jitter = if quarter == 0 {
        0
    } else {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos() as u64 % quarter)
            .unwrap_or(0)
    };
    Duration::from_millis(capped + jitter)
}

/// A positive integer from the environment, or `default`.
pub(crate) fn env_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(default)
}

/// Generic endpoint override, used by every provider unless its own variable
/// is set. Exists so a run can be pointed at a gateway, a proxy or a mock
/// server without a code change. For Google it replaces the *base* URL (the
/// model and method are still appended), because that provider builds its URL
/// from a base.
pub const ENDPOINT_ENV: &str = "THEGAN_ENDPOINT";

/// Extra headers sent on every request: a `;`-separated list of `Name: value`
/// pairs, for a gateway that wants `CF-Access-Client-Id` or a version header.
pub const HEADERS_ENV: &str = "THEGAN_HEADERS";

/// Opt-in switch that stops verifying TLS certificates. Named so it says what
/// it costs: it exists for a self-signed endpoint on a private network, and for
/// nothing else.
pub const INSECURE_TLS_ENV: &str = "THEGAN_INSECURE_TLS";

/// A transport failure, with its cause chain.
///
/// reqwest's own message is shallow — "error sending request" says nothing a
/// reader can act on — and the useful part (a DNS failure, a refused
/// connection, a TLS problem) is one or more levels down.
fn transport_error(error: &reqwest::Error) -> String {
    format!("request failed: {}", with_causes(error))
}

/// An error with its source chain (at most five levels): reqwest's own
/// message is often just "error decoding response body", and the cause
/// (a reset connection, a short read) is what tells the reader why.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    let mut depth = 0;
    while let Some(cause) = source {
        message.push_str(&format!("\n  caused by: {cause}"));
        source = cause.source();
        depth += 1;
        if depth >= 5 {
            break;
        }
    }
    message
}

/// A string from the environment, or the empty string.
pub(crate) fn env_str(key: &str) -> String {
    env::var(key).unwrap_or_default()
}

/// Dump every request and response as JSON, one numbered pair per call, when
/// this names a directory. For a bug report about a provider rejection: the
/// dump carries the URL, the body and the header *names*, and never a
/// credential — the bearer token and a configured `Authorization` are replaced
/// by a note, so a dump directory can be attached to a report without leaking
/// a key.
pub const DEBUG_DIR_ENV: &str = "THEGAN_DEBUG_DIR";

/// The reasoning effort to ask the provider for (`THEGAN_REASONING_EFFORT`).
/// One provider-neutral spelling on the outside, translated per backend:
/// OpenRouter reads `reasoning.effort`, OpenAI a flat `reasoning_effort`.
pub const REASONING_EFFORT_ENV: &str = "THEGAN_REASONING_EFFORT";

/// Turn reasoning off (`THEGAN_REASONING=off`). Unset leaves the provider
/// default, which for a reasoning model is on.
pub const REASONING_ENV: &str = "THEGAN_REASONING";

/// Whether a response body is OpenRouter's refusal to route because of the
/// parameter filter, rather than a genuine "no such model".
///
/// The two arrive as the same 404 and only this distinction says whether
/// retrying without the filter can help. The message is matched as well as
/// `failed_routing_step`, because the step name is the part OpenRouter is more
/// likely to keep stable and the prose the part a reader recognises.
fn parameter_filter_rejected(body: &str) -> bool {
    const MARKERS: [&str; 2] = [
        "No endpoints found that can handle the requested parameters",
        "Filter by Parameters",
    ];
    MARKERS.iter().any(|marker| body.contains(marker))
}

/// Whether the request asked OpenRouter to route only to endpoints that
/// advertise every parameter it carries.
fn requests_parameter_filter(body: &Value) -> bool {
    body.pointer("/provider/require_parameters")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Switch the parameter filter off, leaving the rest of the `provider` block
/// alone. Returns whether anything was changed, so the caller retries exactly
/// once: a 404 that is not about the filter, or a request that never asked for
/// it, is a real failure and must not be repeated.
fn relax_parameter_filter(body: &mut Value, status: u16, text: &str) -> bool {
    if status != 404 || !parameter_filter_rejected(text) || !requests_parameter_filter(body) {
        return false;
    }
    set_parameter_filter_off(body);
    true
}

/// Switch the filter off without asking whether it was on. Used for the rounds
/// after the pool has already refused it once.
fn set_parameter_filter_off(body: &mut Value) {
    if let Some(provider) = body.get_mut("provider").and_then(Value::as_object_mut) {
        provider.insert("require_parameters".into(), serde_json::json!(false));
    }
}

/// Remove the explicit output ceiling from a body that was built with one, so
/// the retry asks for the provider's own default instead. Both spellings are
/// removed: OpenRouter and OpenAI differ on the field name.
fn drop_output_cap(body: &mut Value) {
    if let Some(obj) = body.as_object_mut() {
        obj.remove("max_tokens");
        obj.remove("max_completion_tokens");
        // Gemini nests its ceiling.
        if let Some(config) = obj
            .get_mut("generationConfig")
            .and_then(Value::as_object_mut)
        {
            config.remove("maxOutputTokens");
            if config.is_empty() {
                obj.remove("generationConfig");
            }
        }
    }
}

/// The provider-specific endpoint variables, one per backend. Public with
/// [`Api::url_env`] so a host that keeps its own configuration can name them.
pub const OPENROUTER_URL_ENV: &str = "THEGAN_OPENROUTER_URL";
pub const OPENAI_URL_ENV: &str = "THEGAN_OPENAI_URL";
pub const ANTHROPIC_URL_ENV: &str = "THEGAN_ANTHROPIC_URL";
pub const GOOGLE_URL_ENV: &str = "THEGAN_GOOGLE_URL";

/// The URL of one backend: its own variable first, then the generic
/// [`ENDPOINT_ENV`], then the built-in default. An empty value is treated as
/// unset — an empty override is a mistake, not an instruction to post nowhere.
pub(crate) fn endpoint(own_var: &str, default: &str) -> String {
    endpoint_of(env::var(own_var).ok(), env::var(ENDPOINT_ENV).ok(), default)
}

fn endpoint_of(own: Option<String>, generic: Option<String>, default: &str) -> String {
    let set = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
    set(own)
        .or_else(|| set(generic))
        .unwrap_or_else(|| default.to_string())
}

/// Parse [`HEADERS_ENV`] into a header map. A pair that does not parse is
/// returned in the second value so the caller can say so and carry on: a
/// gateway that needs one header should still get the others.
fn parse_headers(raw: &str) -> (HeaderMap, Vec<String>) {
    let mut map = HeaderMap::new();
    let mut bad = Vec::new();
    for pair in raw.split(';') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let Some((name, value)) = pair.split_once(':') else {
            bad.push(pair.to_string());
            continue;
        };
        match (
            HeaderName::from_bytes(name.trim().as_bytes()),
            HeaderValue::from_str(value.trim()),
        ) {
            (Ok(name), Ok(value)) => {
                map.insert(name, value);
            }
            _ => bad.push(pair.to_string()),
        }
    }
    (map, bad)
}

fn extra_headers() -> HeaderMap {
    let Some(raw) = env::var(HEADERS_ENV).ok().filter(|v| !v.trim().is_empty()) else {
        return HeaderMap::new();
    };
    let (map, bad) = parse_headers(&raw);
    for pair in bad {
        crate::warn!("{HEADERS_ENV}: '{pair}' is not a 'Name: value' header; ignored");
    }
    map
}

/// Whether [`INSECURE_TLS_ENV`] asks for certificate verification to be off.
fn insecure_tls() -> bool {
    env::var(INSECURE_TLS_ENV).is_ok_and(|v| env_flag(&v))
}

/// A switch that is on unless it is explicitly off. `THEGAN_INSECURE_TLS=1`,
/// `=true`, `=yes`, `=on` and a bare `THEGAN_INSECURE_TLS=` (systemd's
/// `Environment=` with no value) all mean on; `0`/`false`/`no`/`off` mean off.
fn env_flag(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// A 4xx (other than 408/429) is the caller's fault — do not retry it. HTTP
/// failures are formatted `"<provider> <status>: …"`; anything else is treated
/// as transient (network, stall, truncated stream).
/// Whether a failure is a reply that ran into the output ceiling without
/// producing anything: `finish_reason: length`, no content, no tool call.
///
/// Not transient — the same request meets the same ceiling — so it is never
/// retried as a transport failure. It gets exactly one more try, with more room
/// (`Backend::grow_output_limit`), and then it is a real error.
fn is_output_limit(err: &str) -> bool {
    err.starts_with("model hit its output limit")
}

/// Whether a rejection is the provider refusing the explicit output ceiling:
/// it is past the model's maximum, past the context window once the input is
/// counted, or past what the balance can cover. Matched on the body, because
/// OpenRouter reports all three as a plain 400 or 402.
fn output_cap_rejected(status: u16, body: &str) -> bool {
    if status != 400 && status != 402 {
        return false;
    }
    let body = body.to_ascii_lowercase();
    body.contains("max_tokens")
        || body.contains("max_completion_tokens")
        || body.contains("maxoutputtokens")
}

fn is_retryable(err: &str) -> bool {
    if is_output_limit(err) {
        return false;
    }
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
    /// Parse a provider name (`openrouter` | `openai` | `anthropic`/`claude` |
    /// `google`/`gemini`); empty means the default. `None` for anything else,
    /// so callers can decide whether a typo is fatal (`THEGAN_PROVIDER`) or
    /// just an unknown entry in `THEGAN_MODELS`.
    pub fn from_name(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "" | "openrouter" => Some(Api::OpenRouter),
            "openai" => Some(Api::OpenAi),
            "anthropic" | "claude" => Some(Api::Anthropic),
            "google" | "gemini" => Some(Api::Google),
            _ => None,
        }
    }

    /// Read `THEGAN_PROVIDER` (`openrouter` | `openai` | `anthropic` | `google`).
    /// Defaults to OpenRouter, so existing setups keep working unchanged.
    pub fn from_env() -> Result<Self, String> {
        match env::var("THEGAN_PROVIDER") {
            Ok(v) => Self::from_name(&v).ok_or_else(|| {
                format!(
                    "THEGAN_PROVIDER={:?} is not one of openrouter, openai, anthropic, google",
                    v.trim()
                )
            }),
            Err(_) => Ok(Api::OpenRouter),
        }
    }

    /// Short name used in the status footer and error messages.
    /// The variable that overrides this provider's URL — the one [`endpoint`]
    /// reads before the generic [`ENDPOINT_ENV`].
    pub fn url_env(&self) -> &'static str {
        match self {
            Api::OpenRouter => OPENROUTER_URL_ENV,
            Api::OpenAi => OPENAI_URL_ENV,
            Api::Anthropic => ANTHROPIC_URL_ENV,
            Api::Google => GOOGLE_URL_ENV,
        }
    }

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

/// One part of a structured (multimodal) user message.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Text(String),
    /// An inline image: MIME type plus base64-encoded bytes (no `data:` prefix).
    Image {
        mime: String,
        data: String,
    },
}

/// Message content. Plain text is the common case; an image makes it a list of
/// parts. Serialized in the canonical OpenAI shape — a bare string for text, or
/// an array of `{type: text|image_url}` objects otherwise — and translated by
/// each backend into its own wire format.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Text(String),
    Parts(Vec<Part>),
}

impl Content {
    /// The content as plain text: the text itself, or the text parts of a
    /// structured message joined with newlines. Images contribute nothing.
    pub fn text(&self) -> String {
        match self {
            Content::Text(t) => t.clone(),
            Content::Parts(parts) => parts
                .iter()
                .filter_map(|p| match p {
                    Part::Text(t) => Some(t.as_str()),
                    Part::Image { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// True when the content carries at least one inline image.
    pub fn has_images(&self) -> bool {
        matches!(self, Content::Parts(parts) if parts.iter().any(|p| matches!(p, Part::Image { .. })))
    }
}

impl From<&str> for Content {
    fn from(s: &str) -> Self {
        Content::Text(s.to_string())
    }
}

impl From<String> for Content {
    fn from(s: String) -> Self {
        Content::Text(s)
    }
}

impl Serialize for Content {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Content::Text(t) => s.serialize_str(t),
            Content::Parts(parts) => parts.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Responses always carry a plain string; accept the structured shape
        // too so nothing panics if an upstream echoes parts back.
        Ok(match Value::deserialize(d)? {
            Value::String(s) => Content::Text(s),
            Value::Array(items) => {
                let mut parts = Vec::with_capacity(items.len());
                for item in items {
                    match item.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = item.get("text").and_then(Value::as_str) {
                                parts.push(Part::Text(t.to_string()));
                            }
                        }
                        Some("image_url") => {
                            if let Some(url) =
                                item.pointer("/image_url/url").and_then(Value::as_str)
                            {
                                if let Some((mime, data)) = parse_data_url(url) {
                                    parts.push(Part::Image { mime, data });
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Content::Parts(parts)
            }
            _ => Content::Text(String::new()),
        })
    }
}

impl Serialize for Part {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Part::Text(t) => serde_json::json!({ "type": "text", "text": t }).serialize(s),
            Part::Image { mime, data } => serde_json::json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime};base64,{data}") }
            })
            .serialize(s),
        }
    }
}

/// Split a `data:<mime>;base64,<data>` URL into its parts.
fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.split(';').next().unwrap_or("application/octet-stream");
    Some((mime.to_string(), data.to_string()))
}

/// One chat message in the canonical (OpenAI-compatible) shape. The `Option`
/// fields map onto the wire format; absent fields are omitted, not sent as
/// `null`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The model's own reasoning for this assistant turn, sent back with it on
    /// the next request. Some models require it
    /// (`requiresReasoningContentOnAssistantMessages` in the model catalogue);
    /// without it a multi-turn run loses the plan it made in the previous round
    /// and starts over from the same files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

impl Message {
    fn text(role: &str, content: &str) -> Self {
        Self {
            role: role.into(),
            content: Some(Content::Text(content.into())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    pub fn system(content: &str) -> Self {
        Self::text("system", content)
    }

    pub fn user(content: &str) -> Self {
        Self::text("user", content)
    }

    /// A user turn built from structured parts (text and/or inline images).
    pub fn user_parts(parts: Vec<Part>) -> Self {
        Self {
            role: "user".into(),
            content: Some(Content::Parts(parts)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    /// Result of a tool call, fed back to the model.
    pub fn tool(tool_call_id: &str, content: &str) -> Self {
        Self {
            role: "tool".into(),
            content: Some(Content::Text(content.into())),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            reasoning_content: None,
        }
    }

    /// The message text (empty for a content-free or image-only message).
    pub fn text_content(&self) -> String {
        self.content.as_ref().map(Content::text).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
    /// Opaque signature a provider attached to the call and wants back with
    /// it on the next request (Gemini's `thoughtSignature`). Never sent to
    /// OpenAI-compatible endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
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
    /// Charged amount in USD when the provider (or a configured
    /// `THEGAN_PRICE_*` fallback) reports one; `None` when unknown, so the
    /// footer can say so instead of silently dropping the field.
    pub cost: Option<f64>,
    /// Reasoning tokens, a part of `completion_tokens`, when the provider
    /// reports them (OpenAI and OpenRouter: `completion_tokens_details`);
    /// `None` when it does not, so "not reported" never reads as "none".
    pub reasoning_tokens: Option<u64>,
}

/// Partial tool call assembled while a stream is running.
#[derive(Default)]
pub struct ToolAccum {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub arguments: String,
    pub signature: Option<String>,
}

/// State accumulated across a streaming response, shared by all backends.
#[derive(Default)]
pub struct StreamState {
    pub content: String,
    /// The model's reasoning deltas, accumulated for the assistant message.
    pub reasoning: String,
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
                signature: a.signature,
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
    // OpenAI says `length`, Anthropic `max_tokens`, Gemini `MAX_TOKENS`.
    let cut_off = matches!(
        st.finish.as_deref(),
        Some("length" | "max_tokens" | "MAX_TOKENS")
    );
    if cut_off && st.tool_calls.is_empty() && st.content.is_empty() {
        return Err("model hit its output limit without producing anything".into());
    }
    let message = Message {
        role: "assistant".into(),
        content: if st.content.is_empty() {
            None
        } else {
            Some(Content::Text(st.content))
        },
        tool_calls: tool_calls_from(st.tool_calls),
        tool_call_id: None,
        // Carry the model's reasoning back: a run that drops it cannot see its
        // own plan on the next round.
        reasoning_content: if st.reasoning.is_empty() {
            None
        } else {
            Some(st.reasoning)
        },
    };
    Ok((message, st.usage))
}

/// One provider's wire format.
///
/// Public so a host can drive the agent loop against its own transport — a
/// test double, or an HTTP client it already owns — instead of the one
/// [`Provider::new`] builds. The HTTP client stays Thegan's either way, so an
/// implementation only has to speak the wire format.
pub trait Backend: Send + Sync {
    fn label(&self) -> &'static str;
    /// The names of the headers this backend sets. Names only, never values:
    /// a run record may say a request carried an `authorization` header, and
    /// must never say what was in it.
    fn header_names(&self) -> Vec<&'static str> {
        Vec::new()
    }
    /// Request URL (`stream` selects the streaming endpoint where it differs).
    fn url(&self, stream: bool) -> String;
    /// Attach credentials and any version headers.
    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder;
    /// Build the JSON request body.
    fn body(&self, messages: &[Message], tools: &[Value], stream: bool) -> Value;
    /// Parse a non-streaming response.
    fn parse(&self, v: Value) -> Result<(Message, Usage), String>;
    /// Raise the output ceiling after a reply was cut off with nothing in it,
    /// and say whether it moved.
    ///
    /// A reply that spent the whole ceiling on reasoning is worth exactly one
    /// more try with more room — but only if there *is* more room. A backend
    /// that cannot say yes must not be repeated, or the same cut-off reply
    /// arrives again. Defaults to `false` for a backend that sets no ceiling of
    /// its own.
    fn grow_output_limit(&self) -> bool {
        false
    }
    /// Drop the explicit output ceiling: the provider refused it. Remembered by
    /// the backend, so the next request does not repeat the refusal.
    fn refuse_output_cap(&self) {}
    /// Take the refused ceiling out of an already built request body before it
    /// is sent again. The default removes it; a provider that requires the
    /// field (Anthropic) puts in a value every model accepts instead.
    fn drop_output_cap(&self, body: &mut Value) {
        drop_output_cap(body);
    }
    /// Fold one SSE `data:` payload into the streaming state.
    fn stream_event(
        &self,
        data: &str,
        st: &mut StreamState,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(), String>;
}

/// The dump directory, when one was asked for.
#[derive(Clone)]
struct DebugSink {
    dir: PathBuf,
}

impl DebugSink {
    fn from_env() -> Option<Self> {
        let dir = env::var(DEBUG_DIR_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())?;
        let dir = PathBuf::from(dir);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            crate::warn!("{DEBUG_DIR_ENV}: cannot create {}: {e}", dir.display());
            return None;
        }
        Some(Self { dir })
    }

    /// A failed write is a warning, never an error: a debugging aid must not be
    /// able to end a run.
    fn write(&self, name: &str, value: &Value) {
        let path = self.dir.join(name);
        match serde_json::to_string_pretty(value) {
            Ok(text) => {
                if let Err(e) = std::fs::write(&path, text) {
                    crate::warn!("{DEBUG_DIR_ENV}: cannot write {}: {e}", path.display());
                }
            }
            Err(e) => crate::warn!("{DEBUG_DIR_ENV}: cannot encode a dump: {e}"),
        }
    }

    fn request(&self, url: &str, authorization: &str, headers: Vec<String>, body: &Value) -> usize {
        // One counter for the process, not one per provider: a run builds a
        // provider per unit, and a per-provider counter would restart at 0001
        // and overwrite the earlier unit's dump.
        static SEQ: std::sync::OnceLock<AtomicUsize> = std::sync::OnceLock::new();
        let seq = SEQ.get_or_init(|| AtomicUsize::new(0));
        let id = seq.fetch_add(1, Ordering::Relaxed) + 1;
        self.write(
            &format!("{id:04}-request.json"),
            &serde_json::json!({
                "url": url,
                "method": "POST",
                "authorization": authorization,
                "extra_header_names": headers,
                "body": body,
            }),
        );
        id
    }

    fn response(&self, id: usize, status: u16, body: &str) {
        self.write(
            &format!("{id:04}-response.json"),
            &serde_json::json!({ "status": status, "body": body }),
        );
    }
}

/// The note a dump carries instead of a credential.
fn authorization_note(extra: &HeaderMap) -> &'static str {
    if extra.contains_key(reqwest::header::AUTHORIZATION) {
        "<redacted: from the environment>"
    } else {
        "<redacted: bearer token>"
    }
}

/// The header names a request carries: the backend's own plus the configured
/// ones. Names only, never values.
fn header_names(backend: &dyn Backend, extra: &HeaderMap) -> Vec<String> {
    let mut names: Vec<String> = backend
        .header_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    names.extend(extra.keys().map(|name| name.as_str().to_string()));
    names.sort();
    names.dedup();
    names
}

/// Where a request went and which header names it carried, for a run record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointRecord {
    pub url: String,
    /// Header *names*, sorted, never values.
    pub headers: Vec<String>,
}

/// One turn's transport: a single completion, or a stream.
///
/// [`Provider`] speaks this over HTTP. A host can hand over its own — a test
/// double, an in-process gateway — and the agent loop will not know the
/// difference.
///
/// It sits above [`Backend`]: a `Backend` still goes through Thegan's HTTP
/// client and only replaces the wire format, while a `Transport` replaces the
/// client itself.
pub type TurnFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(Message, Usage), String>> + Send + 'a>>;

pub trait Transport: Send + Sync {
    /// Name for logs and the status footer ("openrouter", "scripted", …).
    fn label(&self) -> &'static str;
    /// Model id, for cost records.
    fn model(&self) -> &str;
    /// One completion.
    fn complete<'a>(&'a self, messages: &'a [Message], tools: &'a [Value]) -> TurnFuture<'a>;
    /// One streaming completion, forwarding text deltas to `on_text`.
    fn stream<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [Value],
        on_text: &'a mut (dyn FnMut(&str) + Send),
    ) -> TurnFuture<'a>;
}

/// Cheap to clone (the HTTP client is internally reference-counted, the backend
/// or transport is shared), so the agent can hand a copy to a background task.
#[derive(Clone)]
pub struct Provider {
    inner: Inner,
    model: String,
    /// Headers from `THEGAN_HEADERS`, applied *after* the backend's own — so an
    /// explicitly configured `Authorization` replaces the bearer token instead
    /// of being silently overridden by it.
    extra: HeaderMap,
    /// Set once the pool has refused the parameter filter. The next round then
    /// sends the request without it from the start — a request known to fail is
    /// not worth repeating — and the notice is printed once per provider
    /// instead of once per round.
    filter_refused: Arc<AtomicBool>,
    /// The dump directory, when `THEGAN_DEBUG_DIR` named one.
    debug: Option<DebugSink>,
    /// Retries after a transient failure, when the caller pinned them instead
    /// of leaving it to `THEGAN_RETRIES` and `THEGAN_RETRY_BASE_MS`.
    retries: Option<u32>,
    retry_base_ms: Option<u64>,
}

/// Where a request actually goes: Thegan's HTTP client over a [`Backend`], or a
/// [`Transport`] the caller supplied.
#[derive(Clone)]
enum Inner {
    Http {
        client: reqwest::Client,
        backend: Arc<dyn Backend>,
    },
    Custom(Arc<dyn Transport>),
}

impl Provider {
    pub fn new(api: Api, api_key: &str, model: &str) -> Self {
        Self::with_backend(api.backend(api_key, model), model)
    }

    /// Build a provider around a caller-supplied [`Backend`].
    ///
    /// The HTTP client is still Thegan's, with `THEGAN_HEADERS` and
    /// `THEGAN_INSECURE_TLS` applied, so a test double only has to speak the
    /// wire format and not HTTP at all.
    pub fn with_backend(backend: Box<dyn Backend>, model: impl Into<String>) -> Self {
        // A connect timeout keeps a black-holed TCP handshake from hanging the
        // request; per-request deadlines are layered on in `complete` and
        // `stream_complete`.
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(keepalive_secs()));
        let headers = extra_headers();
        if !headers.is_empty() {
            crate::debug!(
                "{HEADERS_ENV}: {} header(s) on every request",
                headers.len()
            );
            builder = builder.default_headers(headers);
        }
        if insecure_tls() {
            crate::warn!("{INSECURE_TLS_ENV} is set: TLS certificates are not verified");
            builder = builder.danger_accept_invalid_certs(true);
        }
        let client = builder.build().unwrap_or_else(|e| {
            crate::error!(
                "provider: http client build failed ({e}); using a client without the configured timeouts"
            );
            reqwest::Client::new()
        });
        Self {
            inner: Inner::Http {
                client,
                backend: Arc::from(backend),
            },
            model: model.into(),
            extra: extra_headers(),
            filter_refused: Arc::new(AtomicBool::new(false)),
            debug: DebugSink::from_env(),
            retries: None,
            retry_base_ms: None,
        }
    }

    /// Build a provider around a caller-supplied [`Transport`], which replaces
    /// the HTTP client entirely. This is the seam a test double uses: the agent
    /// loop, the retries and the usage accounting stay Thegan's, only the wire
    /// is the caller's.
    pub fn with_transport(transport: Arc<dyn Transport>) -> Self {
        let model = transport.model().to_string();
        Self {
            inner: Inner::Custom(transport),
            model,
            extra: HeaderMap::new(),
            filter_refused: Arc::new(AtomicBool::new(false)),
            debug: DebugSink::from_env(),
            retries: None,
            retry_base_ms: None,
        }
    }

    /// Pin the retry policy of this provider instead of reading it from the
    /// environment.
    ///
    /// A host that runs the loop itself needs this: a scripted transport that
    /// answers a fixed number of rounds must not be surprised by a retry, and a
    /// run that would rather fail fast than wait out a limit can say so.
    pub fn with_retries(mut self, retries: u32, base_ms: u64) -> Self {
        self.retries = Some(retries);
        self.retry_base_ms = Some(base_ms);
        self
    }

    /// Attempts in total: the first call plus the retries.
    fn attempts(&self) -> u32 {
        self.retries.unwrap_or_else(retries).saturating_add(1)
    }

    fn backoff(&self, attempt: u32) -> Duration {
        backoff(self.retry_base_ms.unwrap_or_else(retry_base_ms), attempt)
    }

    /// Raise the backend's output ceiling, if it has one to raise. `false` for a
    /// caller-supplied transport, which owns its own policy.
    fn grow_output_limit(&self) -> bool {
        let Inner::Http { backend, .. } = &self.inner else {
            return false;
        };
        backend.grow_output_limit()
    }

    /// The request builder with credentials and configured headers attached.
    /// The configured ones come last: an explicit `Authorization` must win over
    /// the backend's own bearer token.
    fn authorize(
        &self,
        backend: &dyn Backend,
        rb: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        let rb = backend.auth(rb);
        if self.extra.is_empty() {
            rb
        } else {
            rb.headers(self.extra.clone())
        }
    }

    /// The endpoint and the header *names* of the request, for a run record.
    /// `None` for a transport the caller supplied, which has no endpoint to
    /// name. Header values never appear here.
    pub fn endpoint_record(&self) -> Option<EndpointRecord> {
        let Inner::Http { backend, .. } = &self.inner else {
            return None;
        };
        Some(EndpointRecord {
            url: backend.url(false),
            headers: header_names(backend.as_ref(), &self.extra),
        })
    }

    /// Provider name for logs and the status footer ("openrouter", "openai", …).
    pub fn label(&self) -> &'static str {
        match &self.inner {
            Inner::Http { backend, .. } => backend.label(),
            Inner::Custom(transport) => transport.label(),
        }
    }

    /// Model id this provider was built with, for cost records.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Perform one completion, retrying a transient failure (up to
    /// `THEGAN_RETRIES` times).
    pub async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
    ) -> Result<(Message, Usage), String> {
        let attempts = self.attempts();
        let mut last = String::new();
        let mut grew = false;
        // The one growth retry below does not count as an attempt: with
        // `THEGAN_RETRIES=0` it would otherwise be logged and never sent.
        let mut i = 0;
        while i < attempts {
            i += 1;
            match self.complete_once(messages, tools).await {
                Ok((message, usage)) => {
                    let usage = self.record_usage(usage);
                    return Ok((message, usage));
                }
                Err(e) => {
                    last = e;
                    if is_output_limit(&last) {
                        if !grew && self.grow_output_limit() {
                            grew = true;
                            crate::info!(
                                "completion was cut off at the output ceiling with nothing in it; retrying once with more room"
                            );
                            i -= 1;
                            continue;
                        }
                        return Err(last);
                    }
                    if i == attempts || !is_retryable(&last) {
                        return Err(last);
                    }
                    let wait = self.backoff(i);
                    crate::info!(
                        "completion failed ({last}); retrying {i}/{attempts} in {:.1}s",
                        wait.as_secs_f64()
                    );
                    tokio::time::sleep(wait).await;
                }
            }
        }
        Err(last)
    }

    fn record_usage(&self, mut usage: Usage) -> Usage {
        // The provider's own figure wins (OpenRouter reports the charged
        // amount). Only when it reported none do we derive one from the
        // optional price env; with neither, the cost stays unknown (`None`) so
        // the footer can say so instead of silently dropping the field.
        if usage.cost.is_none() {
            let price = |key: &str| -> f64 {
                std::env::var(key)
                    .ok()
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(0.0)
            };
            let (inp, out) = (price("THEGAN_PRICE_IN"), price("THEGAN_PRICE_OUT"));
            if inp != 0.0 || out != 0.0 {
                usage.cost = Some(
                    (usage.prompt_tokens as f64 * inp + usage.completion_tokens as f64 * out)
                        / 1_000_000.0,
                );
            }
        }
        crate::debug!(
            "llm_cost provider={} model={} prompt_tokens={} completion_tokens={} total_tokens={} cost_usd={:.8}",
            self.label(),
            self.model,
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.total_tokens,
            usage.cost.unwrap_or(0.0)
        );
        usage
    }

    async fn complete_once(
        &self,
        messages: &[Message],
        tools: &[Value],
    ) -> Result<(Message, Usage), String> {
        let (client, backend) = match &self.inner {
            Inner::Custom(transport) => return transport.complete(messages, tools).await,
            Inner::Http { client, backend } => (client, backend),
        };
        let mut body = backend.body(messages, tools, false);
        if self.filter_refused.load(Ordering::Relaxed) {
            set_parameter_filter_off(&mut body);
        }
        let mut relaxed = false;
        let mut cap_dropped = false;
        loop {
            let dump = self.debug.as_ref().map(|sink| {
                sink.request(
                    &backend.url(false),
                    authorization_note(&self.extra),
                    header_names(backend.as_ref(), &self.extra),
                    &body,
                )
            });
            let rb = self.authorize(backend.as_ref(), client.post(backend.url(false)));
            let resp = rb
                .json(&body)
                .timeout(http_timeout())
                .send()
                .await
                .map_err(|e| transport_error(&e))?;

            let status = resp.status();
            if status.is_success() {
                let text = resp
                    .text()
                    .await
                    .map_err(|e| format!("bad response: {}", with_causes(&e)))?;
                if let (Some(sink), Some(id)) = (&self.debug, dump) {
                    sink.response(id, status.as_u16(), &text);
                }
                let parsed: Value =
                    serde_json::from_str(&text).map_err(|e| format!("bad response: {e}"))?;
                return backend.parse(parsed);
            }

            let text = match resp.text().await {
                Ok(t) => t,
                Err(e) => {
                    crate::error!("provider: could not read the error body: {e}");
                    format!("<body unavailable: {e}>")
                }
            };
            if let (Some(sink), Some(id)) = (&self.debug, dump) {
                sink.response(id, status.as_u16(), &text);
            }
            if !relaxed && relax_parameter_filter(&mut body, status.as_u16(), &text) {
                if !self.filter_refused.swap(true, Ordering::Relaxed) {
                    crate::info!(
                        "{}: the pool refused the parameter filter; retrying without it",
                        backend.label()
                    );
                }
                relaxed = true;
                continue;
            }
            if !cap_dropped && output_cap_rejected(status.as_u16(), &text) {
                crate::info!(
                    "{}: the provider refused the output ceiling; retrying without it",
                    backend.label()
                );
                backend.refuse_output_cap();
                backend.drop_output_cap(&mut body);
                cap_dropped = true;
                continue;
            }
            return Err(format!("{} {status}: {text}", backend.label()));
        }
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
        let attempts = self.attempts();
        let mut last = String::new();
        let mut grew = false;
        let mut i = 0;
        while i < attempts {
            i += 1;
            let mut emitted = false;
            let mut sink = |s: &str| {
                emitted = true;
                on_text(s);
            };
            match self.stream_once(messages, tools, &mut sink).await {
                Ok((message, usage)) => {
                    let usage = self.record_usage(usage);
                    return Ok((message, usage));
                }
                Err(e) => {
                    last = e;
                    if is_output_limit(&last) {
                        if !grew && self.grow_output_limit() {
                            grew = true;
                            crate::info!(
                                "stream was cut off at the output ceiling with nothing in it; retrying once with more room"
                            );
                            i -= 1;
                            continue;
                        }
                        return Err(last);
                    }
                    if emitted || i == attempts || !is_retryable(&last) {
                        return Err(last);
                    }
                    let wait = self.backoff(i);
                    crate::info!(
                        "stream failed ({last}); retrying {i}/{attempts} in {:.1}s",
                        wait.as_secs_f64()
                    );
                    tokio::time::sleep(wait).await;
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
        let (client, backend) = match &self.inner {
            Inner::Custom(transport) => {
                return transport.stream(messages, tools, on_text).await;
            }
            Inner::Http { client, backend } => (client, backend),
        };
        let mut body = backend.body(messages, tools, true);
        if self.filter_refused.load(Ordering::Relaxed) {
            set_parameter_filter_off(&mut body);
        }
        // Bound the wait for response headers; the body is covered by the
        // per-chunk stall timeout below.
        let deadline = http_timeout();
        let mut relaxed = false;
        #[allow(unused_assignments)]
        let mut dump_id: Option<usize> = None;
        let mut cap_dropped = false;
        let mut resp = loop {
            let dump = self.debug.as_ref().map(|sink| {
                sink.request(
                    &backend.url(true),
                    authorization_note(&self.extra),
                    header_names(backend.as_ref(), &self.extra),
                    &body,
                )
            });
            dump_id = dump;
            let send = self
                .authorize(backend.as_ref(), client.post(backend.url(true)))
                .json(&body)
                .send();
            let resp = tokio::time::timeout(deadline, send)
                .await
                .map_err(|_| format!("no response headers within {}s", deadline.as_secs()))?
                .map_err(|e| transport_error(&e))?;
            if resp.status().is_success() {
                break resp;
            }
            let status = resp.status();
            let text = match tokio::time::timeout(Duration::from_secs(10), resp.text()).await {
                Ok(Ok(t)) => t,
                Ok(Err(e)) => {
                    crate::error!("provider: could not read the error body: {e}");
                    format!("<body unavailable: {e}>")
                }
                Err(_) => "<body read timed out after 10s>".to_string(),
            };
            if let (Some(sink), Some(id)) = (&self.debug, dump) {
                sink.response(id, status.as_u16(), &text);
            }
            if !relaxed && relax_parameter_filter(&mut body, status.as_u16(), &text) {
                if !self.filter_refused.swap(true, Ordering::Relaxed) {
                    crate::info!(
                        "{}: the pool refused the parameter filter; retrying without it",
                        backend.label()
                    );
                }
                relaxed = true;
                continue;
            }
            if !cap_dropped && output_cap_rejected(status.as_u16(), &text) {
                crate::info!(
                    "{}: the provider refused the output ceiling; retrying without it",
                    backend.label()
                );
                backend.refuse_output_cap();
                backend.drop_output_cap(&mut body);
                cap_dropped = true;
                continue;
            }
            return Err(format!("{} {status}: {text}", backend.label()));
        };

        let status = resp.status().as_u16();
        // The bytes the provider sent, kept only when a dump was asked for: the
        // assembled message is Thegan's shape, and a rejection is easier to
        // quote from what actually arrived.
        let mut raw: Vec<u8> = Vec::new();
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
                Ok(Err(e)) => return Err(format!("stream error: {}", with_causes(&e))),
                Err(_) => {
                    // No data: fine if the provider already signalled the end.
                    if st.done || st.finish.is_some() {
                        break;
                    }
                    return Err(format!("stream stalled: no data for {}s", stall.as_secs()));
                }
            };
            if self.debug.is_some() {
                raw.extend_from_slice(&chunk);
            }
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
                backend.stream_event(data, &mut st, on_text)?;
                if st.done {
                    break 'stream;
                }
            }
            // Whatever remains is an incomplete line; a legitimate SSE line is
            // far below this. Reject instead of buffering forever.
            if buf.len() > MAX_SSE_LINE {
                return Err(format!(
                    "stream line exceeded {} bytes without a newline (malformed SSE)",
                    MAX_SSE_LINE
                ));
            }
        }

        let finished = finalize(st)?;
        if let (Some(sink), Some(id)) = (&self.debug, dump_id) {
            sink.response(id, status, &String::from_utf8_lossy(&raw));
        }
        Ok(finished)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        endpoint_of, env_flag, parse_headers, ENDPOINT_ENV, HEADERS_ENV, INSECURE_TLS_ENV,
    };

    #[test]
    fn the_parameter_filter_is_relaxed_once_and_only_when_it_was_asked_for() {
        let filtered = "{\"error\":{\"code\":404,\"message\":\"No endpoints found that can handle the requested parameters\",\"metadata\":{\"failed_routing_step\":\"Filter by Parameters\"}}}";
        let mut body = serde_json::json!({
            "model": "m",
            "provider": {"require_parameters": true, "only": ["openai"]}
        });
        assert!(relax_parameter_filter(&mut body, 404, filtered));
        assert_eq!(body["provider"]["require_parameters"], false);
        // The rest of the block is left alone: a pinned upstream stays pinned.
        assert_eq!(body["provider"]["only"][0], "openai");
        // A second pass changes nothing, so the caller retries exactly once.
        assert!(!relax_parameter_filter(&mut body, 404, filtered));

        // A 404 that is not about the filter is a real failure.
        let mut body = serde_json::json!({"provider": {"require_parameters": true}});
        assert!(!relax_parameter_filter(&mut body, 404, "no such model"));
        // And a request that never asked for the filter has nothing to relax.
        let mut body = serde_json::json!({"model": "m"});
        assert!(!relax_parameter_filter(&mut body, 404, filtered));
        assert!(!parameter_filter_rejected("no such model"));
    }

    #[test]
    fn the_endpoint_record_names_the_url_and_the_header_names_never_values() {
        let provider = Provider::new(Api::OpenRouter, "secret-key", "m");
        let record = provider
            .endpoint_record()
            .expect("an HTTP provider has one");
        assert!(
            record.url.starts_with("https://openrouter.ai/"),
            "{}",
            record.url
        );
        assert_eq!(record.headers, vec!["authorization".to_string()]);
        assert!(!record.url.contains("secret-key"));
        assert!(!record.headers.iter().any(|h| h.contains("secret-key")));

        let anthropic = Provider::new(Api::Anthropic, "secret-key", "m");
        let record = anthropic.endpoint_record().unwrap();
        assert!(record.headers.contains(&"x-api-key".to_string()));
        assert!(record.headers.contains(&"anthropic-version".to_string()));
    }

    #[test]
    fn the_endpoint_override_prefers_the_provider_then_the_generic_one() {
        assert_eq!(
            endpoint_of(None, None, "https://default"),
            "https://default"
        );
        assert_eq!(
            endpoint_of(None, Some("https://generic".into()), "https://default"),
            "https://generic"
        );
        assert_eq!(
            endpoint_of(
                Some("https://own".into()),
                Some("https://generic".into()),
                "https://default"
            ),
            "https://own"
        );
        // An empty value is a mistake, not an instruction to post nowhere.
        assert_eq!(
            endpoint_of(Some("  ".into()), Some("https://generic".into()), "d"),
            "https://generic"
        );
        assert_eq!(endpoint_of(Some(String::new()), None, "d"), "d");
    }

    #[test]
    fn the_generic_endpoint_constant_is_named_where_a_reader_looks() {
        assert_eq!(ENDPOINT_ENV, "THEGAN_ENDPOINT");
        assert_eq!(HEADERS_ENV, "THEGAN_HEADERS");
        assert_eq!(INSECURE_TLS_ENV, "THEGAN_INSECURE_TLS");
    }

    #[test]
    fn headers_parse_as_name_value_pairs_and_the_bad_ones_are_reported() {
        let (map, bad) = parse_headers(
            "X-Api-Version: 2025-11-01 ; CF-Access-Client-Id: abc; ;nonsense; : novalue",
        );
        assert_eq!(map.get("x-api-version").unwrap(), "2025-11-01");
        assert_eq!(map.get("cf-access-client-id").unwrap(), "abc");
        // `nonsense` has no colon; `: novalue` has no name.
        assert_eq!(bad, vec!["nonsense".to_string(), ": novalue".to_string()]);
        assert_eq!(parse_headers("").0.len(), 0);
    }

    #[test]
    fn the_insecure_switch_is_on_unless_it_is_explicitly_off() {
        for on in ["1", "true", "yes", "on", "", "TRUE", " On "] {
            assert!(env_flag(on), "{on:?} should be on");
        }
        for off in ["0", "false", "no", "off", "OFF", " No "] {
            assert!(!env_flag(off), "{off:?} should be off");
        }
    }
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
                    signature: None,
                }]),
                tool_call_id: None,
                reasoning_content: None,
            },
            Message::tool("call_1", "a.txt\nb.txt"),
        ]
    }

    #[test]
    fn content_serializes_text_as_string_and_image_as_parts() {
        let v = serde_json::to_value(Message::user("hello")).unwrap();
        assert_eq!(v["content"], "hello");

        let with_img = Message::user_parts(vec![
            Part::Text("look".into()),
            Part::Image {
                mime: "image/png".into(),
                data: "AAAA".into(),
            },
        ]);
        let v = serde_json::to_value(&with_img).unwrap();
        assert_eq!(v["content"][0]["type"], "text");
        assert_eq!(v["content"][1]["type"], "image_url");
        assert_eq!(
            v["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
        // A structured message round-trips and reports its image.
        let back: Message = serde_json::from_value(v).unwrap();
        assert!(back.content.unwrap().has_images());
    }

    #[test]
    fn openai_body_is_passthrough() {
        let b = OpenAi::openrouter("k", "m");
        let body = b.body(&history(), &tools(), true);
        assert_eq!(body["model"], "m");
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(
            body["messages"][2]["tool_calls"][0]["function"]["name"],
            "bash"
        );
        assert_eq!(body["messages"][3]["role"], "tool");
        assert_eq!(body["usage"]["include"], true); // OpenRouter-only field
                                                    // The ceiling that leaves room for the reasoning tokens as well as the
                                                    // answer; OpenRouter reads `max_tokens`.
        assert_eq!(body["max_tokens"], max_tokens());
        // OpenAI must not send OpenRouter's `usage.include`, and reads
        // `max_completion_tokens` (it rejects `max_tokens` on reasoning models).
        let b = OpenAi::openai("k", "m");
        let openai = b.body(&history(), &tools(), true);
        assert!(openai.get("usage").is_none());
        assert_eq!(openai["max_completion_tokens"], max_tokens());
        assert!(openai.get("max_tokens").is_none());
    }

    #[test]
    fn anthropic_body_hoists_system_and_merges_tool_results() {
        let b = Anthropic::new("k", "claude-x");
        let body = b.body(&history(), &tools(), false);
        assert_eq!(body["system"], "be brief");
        // Anthropic requires `max_tokens`, and reasoning tokens count against
        // it, so the ceiling is generous (`THEGAN_MAX_TOKENS`).
        assert_eq!(body["max_tokens"], max_tokens());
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
    fn an_output_limit_is_not_a_transport_failure_but_grows_once() {
        // A reply cut off at the ceiling is not transient — the same request
        // meets the same ceiling — so it is never retried as a transport
        // failure. It is handled by `grow_output_limit`, exactly once.
        let cut_off = "model hit its output limit without producing anything";
        assert!(is_output_limit(cut_off));
        assert!(!is_retryable(cut_off));
        // A transient failure still is.
        assert!(is_retryable("openrouter 429: slow down"));
        assert!(is_retryable("stream stalled: no data for 60s"));

        // The growth is a doubling, capped so a request stays inside a model's
        // own output maximum.
        assert_eq!(grown_max_tokens(1_000), 2_000);
        assert_eq!(grown_max_tokens(MAX_TOKENS_CEILING), MAX_TOKENS_CEILING);

        let backend = OpenAi::openrouter("k", "m");
        let before = backend.body(&history(), &tools(), false)["max_tokens"].clone();
        if backend.grow_output_limit() {
            let after = backend.body(&history(), &tools(), false)["max_tokens"].clone();
            assert!(after.as_u64().unwrap() > before.as_u64().unwrap());
        }
        // At the ceiling there is nothing left to raise, and the caller must be
        // told so rather than repeating a request that will be cut off again.
        while backend.grow_output_limit() {}
        assert!(!backend.grow_output_limit());
    }

    #[test]
    fn a_refused_ceiling_is_dropped_and_not_sent_again() {
        let backend = OpenAi::openrouter("k", "m");
        assert!(backend
            .body(&history(), &tools(), false)
            .get("max_tokens")
            .is_some());
        // The provider refused it: the next request takes the provider's own
        // default instead, and there is nothing left to grow.
        backend.refuse_output_cap();
        assert!(backend
            .body(&history(), &tools(), false)
            .get("max_tokens")
            .is_none());
        assert!(!backend.grow_output_limit());
    }

    #[test]
    fn only_a_max_tokens_rejection_drops_the_ceiling() {
        assert!(output_cap_rejected(
            400,
            "max_tokens: 32000 is greater than the maximum of 8192"
        ));
        assert!(output_cap_rejected(
            402,
            "This request requires more credits, or fewer max_tokens"
        ));
        assert!(output_cap_rejected(
            400,
            "maxOutputTokens exceeds the limit"
        ));
        // A different 400 is a real failure and must not lose the ceiling.
        assert!(!output_cap_rejected(400, "unknown model id"));
        assert!(!output_cap_rejected(500, "max_tokens"));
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
    fn gemini_takes_the_tool_schema_as_json_schema() {
        // `parameters` accepts only an OpenAPI subset and rejects the request
        // over `additionalProperties`; `parametersJsonSchema` takes it as is.
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "submit",
                "parameters": {
                    "$schema": "http://json-schema.org/draft-07/schema#",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": { "x": { "type": "string" } }
                }
            }
        })];
        let body = Google::new("k", "gemini-x").body(&history(), &tools, false);
        let decl = &body["tools"][0]["functionDeclarations"][0];
        assert!(decl.get("parameters").is_none());
        let schema = &decl["parametersJsonSchema"];
        assert_eq!(schema["additionalProperties"], false);
        assert!(schema.get("$schema").is_none());
    }

    #[test]
    fn gemini_gets_its_thought_signature_back() {
        // Gemini answers 400 "missing a thought_signature" when a replayed
        // functionCall part lacks the signature it came with.
        let b = Google::new("k", "gemini-x");
        let part = json!({
            "functionCall": {"name": "read", "args": {"path": "a"}},
            "thoughtSignature": "sig-1"
        });
        let reply = json!({"candidates": [{"content": {"parts": [part]}}]});
        let (parsed, _) = b.parse(reply).unwrap();

        let mut st = StreamState::default();
        let chunk = json!({"candidates": [{"content": {"parts": [part]}}]});
        b.stream_event(&chunk.to_string(), &mut st, &mut |_| {})
            .unwrap();
        let streamed = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: tool_calls_from(st.tool_calls),
            tool_call_id: None,
            reasoning_content: None,
        };

        for msg in [parsed, streamed] {
            let call_id = msg.tool_calls.as_ref().unwrap()[0].id.clone();
            let mut msgs = history();
            msgs.push(msg);
            msgs.push(Message::tool(&call_id, "ok"));
            let body = b.body(&msgs, &[], false);
            let sent = body["contents"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|c| c["parts"].as_array().unwrap().iter())
                .rfind(|p| p.get("functionCall").is_some())
                .unwrap();
            assert_eq!(sent["thoughtSignature"], "sig-1");
        }
    }

    #[test]
    fn a_tool_call_signature_is_not_sent_to_openai_compatible_endpoints() {
        let call = ToolCall {
            id: "c".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read".into(),
                arguments: "{}".into(),
            },
            signature: None,
        };
        assert!(serde_json::to_value(&call)
            .unwrap()
            .get("signature")
            .is_none());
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
        b.stream_event(
            &json!({"type":"message_stop"}).to_string(),
            &mut st,
            &mut sink,
        )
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
        assert_eq!(msg.text_content(), "hi ");
        let call = &msg.tool_calls.unwrap()[0];
        assert_eq!(call.function.name, "bash");
        assert_eq!(call.function.arguments, "{\"command\":\"ls\"}");
        assert_eq!(usage.total_tokens, 10);
    }

    #[test]
    fn reasoning_tokens_are_read_when_reported() {
        let b = OpenAi::openrouter("k", "m");
        let mut st = StreamState::default();
        let mut sink = |_: &str| {};
        let data = json!({"choices":[],"usage":{
            "prompt_tokens":40,"completion_tokens":66,"total_tokens":106,
            "completion_tokens_details":{"reasoning_tokens":58}}});
        b.stream_event(&data.to_string(), &mut st, &mut sink)
            .unwrap();
        assert_eq!(st.usage.completion_tokens, 66);
        assert_eq!(st.usage.reasoning_tokens, Some(58));
    }

    #[test]
    fn missing_reasoning_tokens_stay_unknown() {
        let b = OpenAi::openrouter("k", "m");
        let mut st = StreamState::default();
        let mut sink = |_: &str| {};
        let data = json!({"choices":[],"usage":{"prompt_tokens":40,"completion_tokens":7,"total_tokens":47}});
        b.stream_event(&data.to_string(), &mut st, &mut sink)
            .unwrap();
        assert_eq!(st.usage.reasoning_tokens, None);
    }

    #[test]
    fn rejects_absurd_tool_index() {
        let b = OpenAi::openrouter("k", "m");
        let mut st = StreamState::default();
        let mut sink = |_: &str| {};
        let data = json!({"choices":[{"delta":{"tool_calls":[{"index":999999999,"id":"x"}]}}]});
        assert!(b
            .stream_event(&data.to_string(), &mut st, &mut sink)
            .is_err());
        assert!(
            st.tool_calls.is_empty(),
            "must not allocate the accumulator"
        );
    }

    #[test]
    fn a_rate_limit_is_retryable_and_a_bad_request_is_not() {
        assert!(is_retryable("openrouter 429: rate limited"));
        assert!(is_retryable("openai 503: unavailable"));
        assert!(is_retryable("openai 408: timeout"));
        assert!(!is_retryable("openrouter 404: no such model"));
        assert!(!is_retryable("openai 400: bad request"));
        // No status at all is a network or stall failure, which is transient.
        assert!(is_retryable("connection reset by peer"));
    }

    #[test]
    fn the_backoff_grows_then_holds() {
        // One second, then double, and no more than thirty seconds plus a
        // quarter of jitter.
        let millis = |attempt| backoff(1_000, attempt).as_millis() as u64;
        assert!((1_000..=1_250).contains(&millis(1)), "{}", millis(1));
        assert!((2_000..=2_500).contains(&millis(2)), "{}", millis(2));
        assert!((4_000..=5_000).contains(&millis(3)), "{}", millis(3));
        assert!((30_000..=37_500).contains(&millis(9)), "{}", millis(9));
    }

    #[test]
    fn rejects_absurd_anthropic_block_index() {
        let b = Anthropic::new("k", "claude-x");
        let mut st = StreamState::default();
        let mut sink = |_: &str| {};
        let data = json!({"type":"content_block_start","index":999999999,
            "content_block":{"type":"tool_use","id":"t","name":"bash"}});
        assert!(b
            .stream_event(&data.to_string(), &mut st, &mut sink)
            .is_err());
        assert!(st.tool_calls.is_empty());
    }

    /// after the provider refuses the output ceiling, the Anthropic body
    /// is sent without `max_tokens`, which the Messages API requires.
    #[test]
    fn anthropic_keeps_max_tokens_after_a_refused_ceiling() {
        let backend = Anthropic::new("k", "m");
        backend.refuse_output_cap();
        let body = backend.body(&history(), &[], false);
        assert!(
            body.get("max_tokens").is_some(),
            "Anthropic request without max_tokens will be rejected: {body}"
        );
    }

    /// a prompt blocked by Gemini safety filters is reported only as
    /// "empty candidates array"; the block reason is lost.
    #[test]
    fn google_reports_why_a_prompt_was_blocked() {
        let backend = Google::new("k", "m");
        let err = backend
            .parse(json!({"promptFeedback": {"blockReason": "SAFETY"}}))
            .unwrap_err();
        assert!(err.contains("SAFETY"), "block reason lost: {err:?}");
    }

    /// `drop_output_cap` removes only top-level fields, so Google's
    /// `generationConfig.maxOutputTokens` survives and the retry repeats the
    /// rejected request.
    #[test]
    fn dropping_the_ceiling_also_drops_google_max_output_tokens() {
        let backend = Google::new("k", "m");
        let mut body = backend.body(&history(), &[], false);
        assert!(body.pointer("/generationConfig/maxOutputTokens").is_some());
        drop_output_cap(&mut body);
        assert!(
            body.pointer("/generationConfig/maxOutputTokens").is_none(),
            "ceiling still sent after it was refused: {body}"
        );
    }

    /// `THEGAN_RETRIES=4294967295` (or `with_retries(u32::MAX, _)`)
    /// overflows `retries + 1`: a panic in debug builds, zero attempts in
    /// release builds.
    #[test]
    fn the_largest_retry_count_does_not_overflow() {
        let provider = Provider::with_backend(Box::new(OpenAi::openrouter("k", "m")), "m")
            .with_retries(u32::MAX, 0);
        let attempts =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| provider.attempts()));
        assert!(
            matches!(attempts, Ok(n) if n >= 1),
            "attempts() overflowed: {attempts:?}"
        );
    }

    /// a mid-stream `{"error": {...}}` payload deserializes as an empty
    /// `StreamChunk`, so the error branch written for it never runs.
    #[test]
    fn an_openai_mid_stream_error_is_reported() {
        let backend = OpenAi::openrouter("k", "m");
        let mut st = StreamState::default();
        let mut sink = |_: &str| {};
        let res = backend.stream_event(
            r#"{"error":{"message":"upstream exploded"}}"#,
            &mut st,
            &mut sink,
        );
        assert!(res.is_err(), "mid-stream error was swallowed");
    }
    /// a streamed prompt block (`promptFeedback`, no candidates) is
    /// accepted silently; the block reason is lost.
    #[test]
    fn google_stream_reports_why_a_prompt_was_blocked() {
        let backend = Google::new("k", "m");
        let mut st = StreamState::default();
        let mut sink = |_: &str| {};
        let event = r#"{"promptFeedback":{"blockReason":"SAFETY"}}"#;
        let err = match backend.stream_event(event, &mut st, &mut sink) {
            Err(e) => e,
            Ok(()) => finalize(st).err().unwrap_or_default(),
        };
        assert!(err.contains("SAFETY"), "block reason lost: {err:?}");
    }

    /// `finalize` only knows OpenAI's `length`. Anthropic (`max_tokens`)
    /// and Gemini (`MAX_TOKENS`) cut-offs with nothing produced come back as
    /// an empty successful reply, and the output-ceiling growth never runs.
    #[test]
    fn an_empty_cut_off_is_detected_for_every_backend() {
        for reason in ["length", "max_tokens", "MAX_TOKENS"] {
            let st = StreamState {
                done: true,
                finish: Some(reason.into()),
                ..StreamState::default()
            };
            assert!(
                finalize(st).is_err(),
                "finish reason {reason:?} with no output was returned as success"
            );
        }
    }

    struct Local {
        inner: OpenAi,
        url: String,
    }
    impl Backend for Local {
        fn label(&self) -> &'static str {
            "local"
        }
        fn url(&self, _stream: bool) -> String {
            self.url.clone()
        }
        fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
            rb
        }
        fn body(&self, m: &[Message], t: &[Value], s: bool) -> Value {
            self.inner.body(m, t, s)
        }
        fn parse(&self, v: Value) -> Result<(Message, Usage), String> {
            self.inner.parse(v)
        }
        fn grow_output_limit(&self) -> bool {
            self.inner.grow_output_limit()
        }
        fn stream_event(
            &self,
            d: &str,
            st: &mut StreamState,
            f: &mut (dyn FnMut(&str) + Send),
        ) -> Result<(), String> {
            self.inner.stream_event(d, st, f)
        }
    }

    /// the "retry once with more room" consumes a normal retry slot.
    /// With `THEGAN_RETRIES=0` the ceiling is raised but no second request is
    /// sent. A local server answers every stream with an empty `length` reply
    /// and counts the requests.
    #[test]
    fn the_output_limit_retry_is_sent_even_without_retries() {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::AtomicUsize;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 65536];
                let _ = s.read(&mut buf);
                let body = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n";
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        let backend = Local {
            inner: OpenAi::openrouter("k", "m"),
            url,
        };
        let provider = Provider::with_backend(Box::new(backend), "m").with_retries(0, 0);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(provider.stream_complete(&history(), &[], |_| {}));
        assert!(result.is_err(), "precondition: the reply is always cut off");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "the growth retry was logged but never sent"
        );
    }

    /// a response body that breaks off is reported as "bad response:
    /// error decoding response body" without the underlying cause, unlike
    /// `.send()` failures, which go through `transport_error`.
    #[test]
    fn a_broken_response_body_keeps_its_cause() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 65536];
                let _ = s.read(&mut buf);
                // Promise 1000 bytes, send 10, hang up.
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 1000\r\n\r\n{\"choices",
                );
            }
        });
        let backend = Local {
            inner: OpenAi::openrouter("k", "m"),
            url,
        };
        let provider = Provider::with_backend(Box::new(backend), "m").with_retries(0, 0);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(provider.complete(&history(), &[])).unwrap_err();
        assert!(
            err.contains("caused by"),
            "cause of the body failure lost: {err:?}"
        );
    }
}
