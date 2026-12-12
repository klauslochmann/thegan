//! MCP (Model Context Protocol) client — stdio and Streamable HTTP.
//!
//! Thegan speaks MCP as a *client*, tools only. Resources, prompts,
//! elicitation, sampling and roots are out of scope on purpose: the value of
//! the protocol for a shell agent is the tool surface of a well-maintained
//! third-party server, not another way to run local commands.
//!
//! # Protocol eras
//!
//! The current revision (2026-07-28) is stateless: no `initialize` handshake,
//! no session id, and every request carries its protocol version, client info
//! and capabilities in `params._meta` — plus the matching HTTP headers
//! `mcp-protocol-version`, `mcp-method` and (for `tools/call`) `mcp-name`.
//! Older servers speak the handshake era, where `initialize` sets up a session
//! and later requests go without an envelope.
//!
//! On connect we probe `server/discover` and fall back to `initialize` on
//! anything that is not positive evidence of a modern server. This is a
//! denylist, matching the reference SDKs. A `-32022` (unsupported version)
//! reply is the one outcome that carries positive evidence — the server names
//! the versions it accepts — so we retry once at the newest mutual modern
//! version; anything else, including a bare HTTP 4xx (a legacy streamable-HTTP
//! server rejecting an unknown method), is treated as legacy.
//!
//! # Boundaries
//!
//! * MCP calls block like the other tools, so `Agent::call_tool` wraps them in
//!   `block_in_place` and they never stall the runtime. The blocking HTTP
//!   client spins up its own internal runtime, so it is safe from a worker
//!   thread.
//! * JSON-RPC ids are ours and never reused, so a server answering out of
//!   order cannot cross two calls; replies to other ids are skipped.
//! * `/stop` can interrupt a waiting call. A cancelled call leaves the session
//!   in an unknown state (the reply will arrive later and is discarded), so the
//!   connection is dropped and the server reconnects on the next call rather
//!   than reading a stale reply as an answer.
//! * A stdio child is killed when its transport drops (`kill_on_drop`), and
//!   stdin is closed first, so a finished or killed turn leaves no orphan.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::web::run_http;

/// Protocol revisions this client speaks, oldest first. The reference SDK's
/// `MODERN_PROTOCOL_VERSIONS` has exactly one entry today; keep the order.
pub(crate) const MODERN_VERSIONS: &[&str] = &["2026-07-28"];

/// The revision we probe with (newest modern).
const LATEST_MODERN: &str = "2026-07-28";

/// Legacy revisions we offer in the handshake, newest first.
const HANDSHAKE_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Client identity advertised in `_meta` and in the handshake.
const CLIENT_NAME: &str = "thegan";

/// JSON-RPC error codes we branch on.
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// HTTP status that is the transport's own rejection, not a protocol answer.
const HTTP_BAD_REQUEST: i64 = 400;

/// Default per-request timeout (`THEGAN_MCP_TIMEOUT`), seconds. An MCP server
/// may take longer than a shell command, but an unbounded call would hang the
/// whole turn, so this is a hard ceiling.
const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Connect/negotiate deadline (`THEGAN_MCP_CONNECT_TIMEOUT`), seconds. Separate
/// from the call timeout and much shorter: a server that is down must not delay
/// startup for two minutes.
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 20;

/// Hard cap on one JSON-RPC message, in bytes. The model-facing cap is applied
/// later; this only keeps the reader from growing without bound when a server
/// emits an endless line.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Cap on `tools/list` pages followed. A server returning the same cursor
/// forever must not loop.
const MAX_TOOL_PAGES: usize = 100;

/// Cap on tools advertised to the model, per server
/// (`THEGAN_MCP_MAX_TOOLS`). Schemas are prompt budget: a server with hundreds
/// of tools would push the real conversation out of the context window.
const DEFAULT_MAX_TOOLS: usize = 64;

/// What a `tools/call` produced. Text and structured content are both kept:
/// structured output is the machine-readable form, text the human-facing one,
/// and a server may send either or both.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CallOutcome {
    pub text: String,
    pub structured: Option<Value>,
    pub is_error: bool,
    /// Non-text content blocks (images, audio, resources) as short
    /// placeholders. Inline binary is never forwarded into the context: an
    /// image belongs on the vision path, not in a tool result.
    pub extras: Vec<String>,
}

impl CallOutcome {
    /// The model-facing rendering.
    pub(crate) fn render(&self) -> String {
        let mut out = self.text.clone();
        for extra in &self.extras {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(extra);
        }
        if let Some(s) = &self.structured {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("structured: ");
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "?".into()));
        }
        if out.is_empty() {
            out.push_str("(empty result)");
        }
        out
    }
}

/// One tool advertised by a server, plus the name we expose it under.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RemoteTool {
    /// Name the server knows, as sent in `tools/call`.
    pub name: String,
    /// Name the model sees: `mcp__<server>__<tool>`.
    pub exposed: String,
    pub description: String,
    pub input_schema: Value,
}

/// A configured server (`THEGAN_MCP_SERVERS`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ServerSpec {
    pub name: String,
    pub transport: Transport,
    /// Per-server call timeout, if overridden.
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Transport {
    Stdio { command: String, args: Vec<String> },
    Http { url: String, token: Option<String> },
}

impl ServerSpec {
    /// `name=stdio:cmd arg arg` or `name=http:https://host/mcp#token`.
    ///
    /// The syntax is deliberately terse — one environment variable instead of a
    /// config file — but it has to be unambiguous: a name is `[a-z0-9_-]+`
    /// (it becomes part of the exposed tool name), and the transport is picked
    /// by the `stdio:` / `http:` prefix. A stdio command is split on whitespace
    /// with quotes honoured, so a path with spaces stays expressible.
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let (name, rest) = raw
            .split_once('=')
            .ok_or_else(|| format!("expected 'name=stdio:cmd' or 'name=http:url', got {raw:?}"))?;
        let name = name.trim();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            return Err(format!(
                "server name {name:?} must match [a-z0-9_-]+ (it is part of the exposed tool name)"
            ));
        }
        // `__` is the namespace separator in `mcp__<server>__<tool>`; a
        // server name containing it would make two different
        // (server, tool) pairs produce the same exposed name.
        if name.contains("__") {
            return Err(format!(
                "server name {name:?} must not contain '__' (it is the namespace separator)"
            ));
        }
        let rest = rest.trim();
        if let Some(cmd) = rest.strip_prefix("stdio:") {
            let mut parts = shlex(cmd.trim())?;
            if parts.is_empty() {
                return Err(format!("server {name:?}: empty stdio command"));
            }
            let command = parts.remove(0);
            return Ok(ServerSpec {
                name: name.to_string(),
                transport: Transport::Stdio {
                    command,
                    args: parts,
                },
                timeout: None,
            });
        }
        // Two spellings for an HTTP server, both unambiguous: the bare URL
        // (`name=http://host/mcp`) and the explicit transport prefix
        // (`name=http:https://host/mcp`), which only exists because the stdio
        // arm has one. A bare `http://` must not be read as `http:` + `//…`.
        let url = if rest.starts_with("http://") || rest.starts_with("https://") {
            rest
        } else if let Some(u) = rest.strip_prefix("http:") {
            u
        } else {
            return Err(format!(
                "server {name:?}: expected a 'stdio:' or 'http:' transport, got {rest:?}"
            ));
        };
        let url = url.trim();
        let (url, token) = match url.split_once('#') {
            // `http:https://host/mcp#secret` — the fragment carries the bearer
            // token. Fragments are never sent on the wire, so the URL part
            // stays a plain URL.
            Some((u, t)) if !t.is_empty() => (u, Some(t.to_string())),
            _ => (url, None),
        };
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(format!(
                "server {name:?}: http url must start with http(s)://"
            ));
        }
        Ok(ServerSpec {
            name: name.to_string(),
            transport: Transport::Http {
                url: url.to_string(),
                token,
            },
            timeout: None,
        })
    }

    /// Every configured server, in declaration order. Duplicates are an error:
    /// two servers under one name would make the exposed tool names ambiguous.
    pub(crate) fn from_env() -> Result<Vec<Self>, String> {
        let Ok(raw) = std::env::var("THEGAN_MCP_SERVERS") else {
            return Ok(Vec::new());
        };
        let mut out: Vec<Self> = Vec::new();
        for entry in split_servers(&raw)? {
            let mut spec = Self::parse(&entry)?;
            if out.iter().any(|s| s.name == spec.name) {
                return Err(format!("duplicate MCP server name {:?}", spec.name));
            }
            spec.timeout = per_server_timeout(&spec.name);
            out.push(spec);
        }
        Ok(out)
    }

    fn timeout(&self) -> Duration {
        self.timeout.unwrap_or_else(|| {
            Duration::from_secs(env_secs("THEGAN_MCP_TIMEOUT", DEFAULT_TIMEOUT_SECS))
        })
    }

    /// Negotiation is bounded much more tightly than a tool call, so a server
    /// that is down costs startup a few seconds, not minutes.
    fn connect_timeout(&self) -> Duration {
        // The connect deadline must not be derived from the per-server *call*
        // timeout: `THEGAN_MCP_TIMEOUT_FILES=300` would otherwise let a dead
        // server block startup for five minutes.
        Duration::from_secs(env_secs(
            "THEGAN_MCP_CONNECT_TIMEOUT",
            DEFAULT_CONNECT_TIMEOUT_SECS,
        ))
    }
}

/// `THEGAN_MCP_TIMEOUT_<NAME>` (name uppercased, `-` as `_`).
fn per_server_timeout(name: &str) -> Option<Duration> {
    let key = format!(
        "THEGAN_MCP_TIMEOUT_{}",
        name.to_ascii_uppercase().replace('-', "_")
    );
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .map(Duration::from_secs)
}

fn env_secs(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(default)
}

/// Split the server list on `;`, honouring the same quotes as the stdio
/// command. A quoted `;` inside an argument is data, not a separator.
fn split_servers(raw: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in raw.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            continue;
        }
        match quote {
            Some('\'') => {
                cur.push(c);
                if c == '\'' {
                    quote = None;
                }
            }
            Some('"') => {
                cur.push(c);
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    escaped = true;
                }
            }
            _ => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    cur.push(c);
                }
                '\\' => {
                    escaped = true;
                    cur.push(c);
                }
                ';' => {
                    let entry = cur.trim();
                    if !entry.is_empty() {
                        out.push(entry.to_string());
                    }
                    cur.clear();
                }
                _ => cur.push(c),
            },
        }
    }
    if quote.is_some() {
        return Err("unterminated quote in THEGAN_MCP_SERVERS".into());
    }
    let entry = cur.trim();
    if !entry.is_empty() {
        out.push(entry.to_string());
    }
    Ok(out)
}

/// Split a command line on whitespace, honouring single and double quotes and
/// backslash escapes outside single quotes. Deliberately small: no shell, no
/// expansion, no metacharacters — the command is executed directly, never
/// through `sh`, so a config value cannot smuggle in a pipeline.
fn shlex(input: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                have = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => cur.push(c),
                        None => return Err("unterminated single quote".into()),
                    }
                }
            }
            '"' => {
                have = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(e) => cur.push(e),
                            None => return Err("unterminated escape".into()),
                        },
                        Some(c) => cur.push(c),
                        None => return Err("unterminated double quote".into()),
                    }
                }
            }
            '\\' => {
                have = true;
                match chars.next() {
                    Some(e) => cur.push(e),
                    None => return Err("trailing backslash".into()),
                }
            }
            c if c.is_whitespace() => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                have = true;
                cur.push(c);
            }
        }
    }
    if have {
        out.push(cur);
    }
    Ok(out)
}

/// A JSON-RPC reply. Unknown fields are ignored so a newer server cannot break
/// the parser; `result` and `error` are both optional because a valid reply
/// carries exactly one of them.
#[derive(Debug, serde::Deserialize)]
struct RpcReply {
    result: Option<Value>,
    error: Option<RpcError>,
}

#[derive(Debug, serde::Deserialize)]
struct RpcError {
    code: i64,
    message: String,
    #[serde(default)]
    data: Option<Value>,
}

/// Errors are tagged by a prefix so the negotiation policy can tell a protocol
/// answer ("rpc error …") from a transport failure ("…"), which is the whole
/// basis of the legacy fallback.
const RPC_MARKER: &str = "rpc error ";

/// Transport-level HTTP rejection, tagged separately from a JSON-RPC error.
///
/// The distinction matters to the pool: a JSON-RPC error means the server
/// answered and the session is healthy, while an HTTP rejection may mean the
/// endpoint or session is gone, so the connection has to be rebuilt.
const HTTP_MARKER: &str = "http error ";

fn rpc_error(code: i64, message: String, data: Option<Value>) -> String {
    match data {
        Some(d) => format!("{RPC_MARKER}{code}: {message} [{d}]"),
        None => format!("{RPC_MARKER}{code}: {message}"),
    }
}

fn http_error(code: i64, message: String) -> String {
    format!("{HTTP_MARKER}{code}: {message}")
}

/// The code of a tagged protocol error, or `None` for a transport failure.
fn rpc_code(err: &str) -> Option<i64> {
    err.strip_prefix(RPC_MARKER)?
        .split(':')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// The status of a tagged HTTP transport rejection.
fn http_code(err: &str) -> Option<i64> {
    err.strip_prefix(HTTP_MARKER)?
        .split(':')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// The `data` object of a tagged protocol error.
fn rpc_data(err: &str) -> Option<Value> {
    let rest = err.strip_prefix(RPC_MARKER)?;
    let data = rest.split_once(" [")?.1.strip_suffix(']')?;
    serde_json::from_str(data).ok()
}

// ---------------------------------------------------------------------------
// Transports
// ---------------------------------------------------------------------------

/// One JSON-RPC exchange, transport-independent. Both arms are synchronous and
/// expose only `request`, so the session logic does not care which one it is
/// talking to.
enum TransportHandle {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

impl TransportHandle {
    /// Send one request and wait for its reply.
    ///
    /// `id` is the request id we expect back; replies to other ids and
    /// notifications are skipped. `cancel` is polled while waiting so `/stop`
    /// aborts quickly instead of waiting out the timeout.
    fn request(
        &self,
        body: Value,
        extra_headers: &[(String, String)],
        id: u64,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, String> {
        match self {
            TransportHandle::Stdio(t) => t.request(body, id, timeout, cancel),
            TransportHandle::Http(t) => t.request(body, extra_headers, timeout, cancel),
        }
    }

    /// Send a notification (a message without an id, which never gets a
    /// reply). Both transports write it and return immediately: the stdio
    /// reader must not wait for an answer, and the HTTP answer is discarded
    /// without being parsed.
    ///
    /// `timeout` bounds the HTTP write; a server that accepts the connection
    /// and then says nothing must not hold the worker thread (and with it the
    /// tool call) forever. The stdio write needs no deadline of its own.
    fn notify(&self, body: Value, timeout: Duration) -> Result<(), String> {
        match self {
            TransportHandle::Stdio(t) => t.notify(body),
            TransportHandle::Http(t) => t.notify(body, timeout),
        }
    }
}

/// Result of waiting for one reply.
#[derive(Debug)]
enum Waited {
    Reply(Value),
    Cancelled,
}

/// A decoder for line-delimited JSON-RPC, used by stdio and by the SSE body of
/// an HTTP response. A background thread drains it so a request can wait with a
/// deadline rather than block forever on a server that never answers.
struct Reader {
    rx: Receiver<ReaderEvent>,
    handle: Option<std::thread::JoinHandle<()>>,
}

enum ReaderEvent {
    Message(Value),
    /// The stream ended or broke; no further messages will arrive.
    Closed,
    /// A message exceeded the line cap; the connection is unusable.
    Overflow,
}

impl Reader {
    /// Start draining `lines`.
    fn new<R: BufRead + Send + 'static>(mut lines: R) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            loop {
                match read_line_capped(&mut lines, &mut buf, MAX_LINE_BYTES) {
                    Ok(0) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&buf);
                        let trimmed = text.trim();
                        // Unparseable lines (a server logging to stdout, an SSE
                        // comment) are skipped: a chatty server is not a
                        // protocol error.
                        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                            if tx.send(ReaderEvent::Message(v)).is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::InvalidData => {
                        tx.send(ReaderEvent::Overflow).ok();
                        return;
                    }
                    Err(_) => break,
                }
            }
            tx.send(ReaderEvent::Closed).ok();
        });
        Reader {
            rx,
            handle: Some(handle),
        }
    }

    /// Wait for the reply to `id`, skipping everything else. On cancellation
    /// the caller has to drop the connection: the reply is still in flight.
    fn wait(
        &self,
        id: u64,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Waited, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                return Ok(Waited::Cancelled);
            }
            // Wake up regularly while a cancel flag is in play so `/stop` does
            // not have to wait for the timeout.
            let slice = match cancel {
                Some(_) => Duration::from_millis(100),
                None => deadline.saturating_duration_since(Instant::now()),
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!(
                    "timed out after {}s waiting for a reply",
                    timeout.as_secs()
                ));
            }
            match self.rx.recv_timeout(slice.min(left)) {
                Ok(ReaderEvent::Message(msg)) => {
                    let Some(msg_id) = msg.get("id") else {
                        continue;
                    };
                    if msg_id.as_u64() != Some(id) {
                        continue;
                    }
                    let reply: RpcReply = match serde_json::from_value(msg) {
                        Ok(r) => r,
                        Err(e) => return Err(format!("malformed reply: {e}")),
                    };
                    if let Some(e) = reply.error {
                        return Err(rpc_error(e.code, e.message, e.data));
                    }
                    return reply
                        .result
                        .map(Waited::Reply)
                        .ok_or_else(|| "malformed reply: neither result nor error".to_string());
                }
                Ok(ReaderEvent::Closed) => return Err("server closed the connection".into()),
                Ok(ReaderEvent::Overflow) => return Err("server sent an oversized message".into()),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("server closed the connection".into())
                }
            }
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // The thread ends when the channel receiver goes away or the underlying
        // stream closes. Joining keeps the process from writing into a closed
        // pipe (a stdio server gets SIGPIPE, which is the shutdown we want).
        self.rx = mpsc::channel().1;
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Read one `\n`-delimited record without letting an unterminated line grow
/// past `cap`. `InvalidData` means the cap was hit.
fn read_line_capped<R: BufRead>(
    r: &mut R,
    buf: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<usize> {
    buf.clear();
    loop {
        let available = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            return Ok(buf.len());
        }
        let (found, len) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (true, i + 1),
            None => (false, available.len()),
        };
        // Check before copying: the buffer must never grow past the cap, not
        // even transiently, or an endless line would still allocate it.
        if buf.len() + len > cap {
            return Err(std::io::Error::new(ErrorKind::InvalidData, "line too long"));
        }
        buf.extend_from_slice(&available[..len]);
        r.consume(len);
        if found {
            return Ok(buf.len());
        }
    }
}

/// stdio transport: one child process, line-delimited JSON on its stdin/stdout.
/// stderr is inherited so a server's diagnostics land in the journal instead of
/// in the stream we parse.
/// A child that is dropped without a clean exit is killed, so a turn that was
/// cancelled or a session that was rebuilt leaves no orphan behind. This is the
/// synchronous equivalent of `Command::kill_on_drop`, which only exists on the
/// async builder.
struct ManagedChild(Option<Child>);

impl ManagedChild {
    fn new(child: Child) -> Self {
        ManagedChild(Some(child))
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        self.0.as_mut()
    }
}

impl std::ops::Deref for ManagedChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        self.0.as_ref().expect("child present until drop")
    }
}

impl std::ops::DerefMut for ManagedChild {
    fn deref_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child present until drop")
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            kill_tree(&mut child);
            let _ = child.wait();
        }
    }
}

/// Kill the child and, on Unix, everything in its process group. The group is
/// created at spawn (`process_group(0)`), so a helper the server started dies
/// with it instead of keeping the stdout pipe open.
#[cfg(unix)]
fn kill_tree(child: &mut Child) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    let pid = child.id() as i32;
    // Negative pid = the process group whose id is `pid`.
    unsafe {
        kill(-pid, SIGKILL);
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn kill_tree(child: &mut Child) {
    let _ = child.kill();
}

struct StdioTransport {
    child: Mutex<ManagedChild>,
    /// `None` once the transport is being torn down: dropping the write half is
    /// how a well-behaved server is told to exit (EOF on stdin).
    stdin: Mutex<Option<ChildStdin>>,
    reader: Reader,
}

impl StdioTransport {
    fn spawn(command: &str, args: &[String]) -> Result<Self, String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        // Own process group, so the whole server subtree can be killed on
        // teardown. A server that spawned a helper inheriting its stdout would
        // otherwise keep our reader pipe open long after the server exited.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn {command:?} failed: {e}"))?;
        let stdin = child.stdin.take().ok_or("no stdin pipe")?;
        let stdout = child.stdout.take().ok_or("no stdout pipe")?;
        Ok(StdioTransport {
            child: Mutex::new(ManagedChild::new(child)),
            stdin: Mutex::new(Some(stdin)),
            reader: Reader::new(BufReader::new(stdout)),
        })
    }

    fn request(
        &self,
        body: Value,
        id: u64,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, String> {
        self.send(&body)?;
        match self.reader.wait(id, timeout, cancel)? {
            Waited::Reply(v) => Ok(v),
            Waited::Cancelled => Err(CANCELLED.into()),
        }
    }

    /// Write one message without waiting for an answer.
    fn notify(&self, body: Value) -> Result<(), String> {
        self.send(&body)
    }

    fn send(&self, body: &Value) -> Result<(), String> {
        {
            let mut guard = lock(&self.stdin, "stdin")?;
            let stdin = guard.as_mut().ok_or("the connection is shutting down")?;
            let line = serde_json::to_string(&body).map_err(|e| e.to_string())?;
            stdin
                .write_all(line.as_bytes())
                .and_then(|_| stdin.write_all(b"\n"))
                .and_then(|_| stdin.flush())
                .map_err(|e| format!("write to server failed: {e}"))?;
        }
        Ok(())
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        // Close stdin first so a well-behaved server exits on EOF, then give it
        // a moment before the child is killed. Without the wait, every session
        // would SIGKILL the server even when it would have shut down cleanly.
        // Dropping the write half closes the pipe; the child sees EOF.
        if let Ok(mut stdin) = self.stdin.lock() {
            *stdin = None;
        }
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            let done = match self.child.lock() {
                Ok(mut c) => matches!(c.child_mut().map(|c| c.try_wait()), Some(Ok(Some(_)))),
                Err(_) => true,
            };
            if done || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // Anything still running is killed when `ManagedChild` drops with the
        // rest of the transport.
    }
}

/// Marker error for a cancelled call. The pool turns it into `[cancelled]`,
/// matching the other tools, and drops the connection.
const CANCELLED: &str = "[cancelled]";

/// Streamable HTTP transport: POST one JSON-RPC message, read one reply. A
/// server may answer with plain JSON or with an SSE stream; both are handled,
/// and an SSE stream is read incrementally so a server that keeps the response
/// open cannot wedge us.
///
/// Tools are called from a synchronous context, but `reqwest` may not even be
/// *built* inside a Tokio runtime: the blocking client panics outright, and a
/// runtime cannot be started inside a runtime either. So every request runs on
/// a scoped worker thread with a fresh current-thread runtime — the same
/// arrangement `tools::web` uses for its HTTP work.
struct HttpTransport {
    url: String,
    token: Option<String>,
    /// Legacy streamable-HTTP sessions send an id that later requests must
    /// echo. Modern (stateless) servers never send one.
    session_id: Mutex<Option<String>>,
}

impl HttpTransport {
    fn new(url: &str, token: Option<String>) -> Result<Self, String> {
        Ok(HttpTransport {
            url: url.to_string(),
            token,
            session_id: Mutex::new(None),
        })
    }

    /// Build a client inside the runtime that will drive it.
    ///
    /// This is deliberately per request. A `reqwest::Client` keeps pooled
    /// connections and timers registered with the runtime that built it, and
    /// reusing it from a later runtime hangs (the same reason
    /// `tools::web::client` builds fresh). The timeout is applied per request
    /// by the caller, so only the connect deadline belongs here.
    fn client(&self) -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS))
            .build()
            .map_err(|e| e.to_string())
    }

    fn request(
        &self,
        body: Value,
        extra_headers: &[(String, String)],
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, String> {
        let session = lock(&self.session_id, "session")?.clone();
        run_http(|| async {
            let mut req = self
                .client()?
                .post(&self.url)
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .timeout(timeout)
                .json(&body);
            if let Some(t) = &self.token {
                req = req.bearer_auth(t);
            }
            for (k, v) in extra_headers {
                req = req.header(k.as_str(), v.as_str());
            }
            if let Some(sid) = &session {
                req = req.header("mcp-session-id", sid.as_str());
            }
            let resp = match send(req, cancel).await {
                Ok(r) => r,
                Err(Sent::Cancelled) => return Err(CANCELLED.to_string()),
                Err(Sent::Failed(e)) if e.is_timeout() => {
                    return Err(format!(
                        "timed out after {}s waiting for a reply",
                        timeout.as_secs()
                    ))
                }
                Err(Sent::Failed(e)) => return Err(format!("http request failed: {e}")),
            };
            if let Some(sid) = resp
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
            {
                if let Ok(mut guard) = self.session_id.lock() {
                    *guard = Some(sid);
                }
            }
            let status = resp.status();
            let ctype = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(format!("authentication rejected (HTTP {status})"));
            }
            if !status.is_success() {
                // A 4xx/5xx without a JSON-RPC body is the transport's own
                // answer. It is reported as a tagged protocol error so the
                // connect policy falls back to the legacy handshake — which is
                // how a streamable-HTTP server that does not know
                // `server/discover` behaves.
                let peek: String = resp
                    .text()
                    .await
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect::<String>()
                    .replace('\n', " ");
                return Err(http_error(
                    HTTP_BAD_REQUEST,
                    format!("HTTP {status}: {}", peek.trim()),
                ));
            }
            if ctype.contains("text/event-stream") {
                let id = body.get("id").and_then(Value::as_u64);
                return read_sse_reply(resp, id, cancel).await;
            }
            let text = resp.text().await.map_err(|e| e.to_string())?;
            let reply: RpcReply = serde_json::from_str(text.trim()).map_err(|e| {
                format!(
                    "invalid JSON response: {e}: {}",
                    text.trim().chars().take(200).collect::<String>()
                )
            })?;
            finish(reply)
        })
    }

    /// POST a notification and discard the answer. A server may reply with an
    /// empty 202, a JSON-RPC ack, or nothing at all; none of it is a reply to
    /// a request we made, so it is never parsed as one — but it does get a
    /// deadline, since waiting for an answer nobody promised would hang the
    /// worker thread.
    fn notify(&self, body: Value, timeout: Duration) -> Result<(), String> {
        let session = lock(&self.session_id, "session")?.clone();
        run_http(|| async {
            let mut req = self
                .client()?
                .post(&self.url)
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .timeout(timeout)
                .json(&body);
            if let Some(t) = &self.token {
                req = req.bearer_auth(t);
            }
            if let Some(sid) = &session {
                req = req.header("mcp-session-id", sid.as_str());
            }
            req.send().await.map_err(|e| {
                if e.is_timeout() {
                    format!(
                        "timed out after {}s sending a notification",
                        timeout.as_secs()
                    )
                } else {
                    format!("http request failed: {e}")
                }
            })?;
            Ok(())
        })
    }
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        // Best effort, and never blocking long: a legacy session is expected to
        // be closed explicitly, but a server that does not care is fine too.
        let Ok(mut guard) = self.session_id.lock() else {
            return;
        };
        let Some(sid) = guard.take() else {
            return;
        };
        let url = self.url.clone();
        run_http(|| async move {
            let Ok(client) = reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .build()
            else {
                return;
            };
            if let Err(e) = client
                .delete(&url)
                .header("mcp-session-id", sid)
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                crate::debug!("mcp: session DELETE failed: {e}");
            }
        });
    }
}

/// How often a waiting request checks the cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(100);

/// Why a request did not produce a response.
enum Sent {
    /// The caller asked to stop.
    Cancelled,
    /// Transport level failure (connect, TLS, timeout).
    Failed(reqwest::Error),
}

/// Send a request while staying responsive to cancellation. The future stays
/// pinned across polls, so a cancel check never throws away a request that is
/// on the wire: either the reply is read, or the call is abandoned.
async fn send(
    req: reqwest::RequestBuilder,
    cancel: Option<&AtomicBool>,
) -> Result<reqwest::Response, Sent> {
    let fut = req.send();
    tokio::pin!(fut);
    loop {
        tokio::select! {
            r = &mut fut => return r.map_err(Sent::Failed),
            _ = tokio::time::sleep(CANCEL_POLL) => {
                if cancelled(cancel) {
                    return Err(Sent::Cancelled);
                }
            }
        }
    }
}

/// Turn a decoded reply into a result or a tagged error.
fn finish(reply: RpcReply) -> Result<Value, String> {
    if let Some(e) = reply.error {
        return Err(rpc_error(e.code, e.message, e.data));
    }
    reply
        .result
        .ok_or_else(|| "malformed reply: neither result nor error".to_string())
}

/// Read an SSE body until the first complete JSON-RPC message arrives.
///
/// The accumulation works on bytes, not on `String`: a frame boundary can fall
/// between two chunks and a separator may be either `\n\n` or `\r\n\r\n`,
/// so searching the raw buffer is the only way to not miss a frame. Text
/// decoding happens per frame, where a partially received character cannot
/// matter.
async fn read_sse_reply(
    mut body: reqwest::Response,
    id: Option<u64>,
    cancel: Option<&AtomicBool>,
) -> Result<Value, String> {
    let mut buf: Vec<u8> = Vec::new();
    let mut seen = 0usize;
    loop {
        if cancelled(cancel) {
            return Err(CANCELLED.into());
        }
        // Every complete frame already buffered, not just the first: a
        // notification and the reply often arrive in one chunk, and the next
        // read may never come on a stream the server keeps open.
        while let Some(frame) = take_frame(&mut buf) {
            if let Some(reply) = reply_from_frame(&frame, id)? {
                return Ok(reply);
            }
        }
        // With a cancel flag the read is polled in short slices so a silent
        // server cannot make `/stop` wait for the full request timeout.
        let next = if cancel.is_some() {
            match tokio::time::timeout(CANCEL_POLL, body.chunk()).await {
                Ok(r) => r,
                Err(_) => continue,
            }
        } else {
            body.chunk().await
        };
        let Some(chunk) = next.map_err(|e| e.to_string())? else {
            // The stream ended. One last frame may still be sitting
            // unterminated in the buffer (a server that omits the final blank
            // line).
            break;
        };
        seen += chunk.len();
        if seen > MAX_LINE_BYTES {
            return Err("server sent an oversized message".into());
        }
        buf.extend_from_slice(&chunk);
    }
    // The last chunk can complete several frames at once: take them one by
    // one, then whatever is left unterminated.
    while let Some(frame) = take_frame(&mut buf) {
        if let Some(reply) = reply_from_frame(&frame, id)? {
            return Ok(reply);
        }
    }
    let tail = std::mem::take(&mut buf);
    if let Some(reply) = reply_from_frame(&tail, id)? {
        return Ok(reply);
    }
    Err("the server ended the stream without a reply".into())
}

/// Whether `cancel` has been raised.
fn cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false)
}

/// Remove and return the first complete frame from `buf`, if there is one. A
/// frame ends at the first blank line.
fn take_frame(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let lf = find_subslice(buf, b"\n\n").map(|i| (i, i + 2));
    let crlf = find_subslice(buf, b"\r\n\r\n").map(|i| (i, i + 4));
    let (end, consume) = match (lf, crlf) {
        (Some(a), Some(b)) => {
            if a.0 <= b.0 {
                a
            } else {
                b
            }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let frame = buf[..end].to_vec();
    buf.drain(..consume);
    Some(frame)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Decode one frame. `Ok(None)` means "not our reply": a comment, a
/// keepalive, a notification, or a server-to-client request. Those are
/// ordinary on a streamable-HTTP stream and must not abort the wait.
///
/// A frame that *is* addressed to us is parsed strictly: `Err` means it claims
/// to be our reply but is not usable.
fn reply_from_frame(frame: &[u8], id: Option<u64>) -> Result<Option<Value>, String> {
    let text = String::from_utf8_lossy(frame);
    let value = match parse_sse_frame(&text) {
        Some(v) => v,
        // No `data:` line: try the whole frame as bare JSON (a server that
        // answers with `application/json` but a misleading content type).
        None => match serde_json::from_str::<Value>(text.trim()) {
            Ok(v) if v.is_object() => v,
            _ => return Ok(None),
        },
    };
    // Notifications (no id) and replies to other ids are not ours. The stdio
    // reader skips them the same way.
    if value.get("id").and_then(Value::as_u64) != id {
        return Ok(None);
    }
    let reply: RpcReply =
        serde_json::from_value(value).map_err(|e| format!("malformed reply: {e}"))?;
    finish(reply).map(Some)
}

/// The JSON payload of one SSE frame, concatenating its `data:` lines the way
/// the SSE spec requires. Comments and event names are ignored.
fn parse_sse_frame(frame: &str) -> Option<Value> {
    let mut data = String::new();
    for line in frame.lines() {
        let line = line.trim_end();
        if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data.is_empty() {
        return None;
    }
    serde_json::from_str(data.trim()).ok()
}

fn lock<'a, T>(m: &'a Mutex<T>, what: &str) -> Result<MutexGuard<'a, T>, String> {
    m.lock().map_err(|_| format!("{what} lock poisoned"))
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// The `_meta` envelope every modern request must carry. Omitting it is
/// `-32602` at the server, so it is added centrally, never per call site.
fn meta_envelope(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientInfo": {
            "name": CLIENT_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// Assemble a request in the given era. In the modern era the envelope is
/// mandatory on *every* request, not just the first; an explicit `_meta` in
/// `params` wins so a caller can carry extra metadata.
fn assemble_request(id: u64, method: &str, params: &Value, era: Era) -> Value {
    let mut params = params.clone();
    if era == Era::Modern {
        if let Some(obj) = params.as_object_mut() {
            if !obj.contains_key("_meta") {
                obj.insert("_meta".into(), meta_envelope(LATEST_MODERN));
            }
        }
    }
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Era {
    /// 2026-07-28: stateless, envelope and headers on every request.
    Modern,
    /// A handshake-era revision.
    Legacy,
}

struct Session {
    era: Era,
    transport: TransportHandle,
    next_id: u64,
    server_info: Option<String>,
}

impl Session {
    fn connect(spec: &ServerSpec) -> Result<Self, String> {
        let timeout = spec.connect_timeout();
        let transport = match &spec.transport {
            Transport::Stdio { command, args } => {
                TransportHandle::Stdio(StdioTransport::spawn(command, args)?)
            }
            Transport::Http { url, token } => {
                TransportHandle::Http(HttpTransport::new(url, token.clone())?)
            }
        };
        let mut session = Session {
            era: Era::Legacy,
            transport,
            next_id: 1,
            server_info: None,
        };
        session.negotiate(spec, timeout)?;
        Ok(session)
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn envelope(version: &str) -> Value {
        meta_envelope(version)
    }

    /// The HTTP headers that must mirror the request (`mcp-protocol-version`,
    /// `mcp-method`, and `mcp-name` for the name-bearing methods). A mismatch
    /// is `-32020` at the server, so they are derived from the body rather than
    /// passed in by the caller.
    fn headers_for(method: &str, params: &Value, version: &str) -> Vec<(String, String)> {
        let mut h = vec![
            ("mcp-protocol-version".into(), version.into()),
            ("mcp-method".into(), method.into()),
        ];
        if method == "tools/call" {
            if let Some(name) = params.get("name").and_then(Value::as_str) {
                h.push(("mcp-name".into(), name.into()));
            }
        }
        h
    }

    /// Probe `server/discover`, then handshake if that is not positive evidence
    /// of a modern server.
    fn negotiate(&mut self, spec: &ServerSpec, timeout: Duration) -> Result<(), String> {
        match self.discover(LATEST_MODERN, timeout) {
            Ok(result) => {
                if self.adopt_modern(&result) {
                    self.era = Era::Modern;
                    crate::debug!(
                        "mcp {}: modern session ({}){}",
                        spec.name,
                        LATEST_MODERN,
                        self.info_suffix()
                    );
                    return Ok(());
                }
                // Answered discover but advertises no version we speak: an
                // explicit legacy advertisement, so handshake below.
                crate::debug!("mcp {}: discover named no modern version", spec.name);
            }
            Err(e) => {
                if let Some(code) = rpc_code(&e) {
                    if code == UNSUPPORTED_PROTOCOL_VERSION {
                        // The one outcome with positive evidence: the server
                        // names what it accepts.
                        if let Some(version) = best_modern(&e) {
                            let result = self.discover(&version, timeout).map_err(|e2| {
                                format!("{}: server/discover at {version} failed: {e2}", spec.name)
                            })?;
                            if self.adopt_modern(&result) {
                                self.era = Era::Modern;
                                crate::debug!(
                                    "mcp {}: modern session ({version}){}",
                                    spec.name,
                                    self.info_suffix()
                                );
                                return Ok(());
                            }
                        }
                    } else if code == -32601 || code == -32001 || code == -32602 {
                        // Method not found, timeout, bad params: exactly the
                        // denylist that means "legacy".
                    } else if is_mcp_protocol_wide(code) {
                        // A real protocol failure (auth, forbidden, parse):
                        // surface it instead of hiding it behind a handshake.
                        return Err(format!("{}: server/discover failed: {e}", spec.name));
                    }
                } else if e == CANCELLED {
                    return Err(CANCELLED.into());
                } else if http_code(&e).is_some() {
                    // A bare HTTP rejection (typically a legacy
                    // streamable-HTTP server answering an unknown method with
                    // 4xx) is era evidence, exactly like a JSON-RPC method
                    // error: handshake instead.
                } else {
                    // A transport failure is not era evidence either way, but
                    // it is also not something a handshake will fix. Report the
                    // original error rather than a confusing double failure.
                    return Err(format!("{}: cannot reach server: {e}", spec.name));
                }
            }
        }
        self.handshake(spec, timeout)
    }

    /// Codes that are a verdict on the server rather than on the method.
    fn info_suffix(&self) -> String {
        match &self.server_info {
            Some(s) => format!(" [{s}]"),
            None => String::new(),
        }
    }

    fn discover(&mut self, version: &str, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id();
        let params = json!({"_meta": Self::envelope(version)});
        let body = self.request_body(id, "server/discover", &params, Era::Modern);
        self.transport.request(
            body,
            &Self::headers_for("server/discover", &params, version),
            id,
            timeout,
            None,
        )
    }

    /// Handshake-era connect, followed by the `initialized` notification the
    /// legacy protocol expects.
    fn handshake(&mut self, spec: &ServerSpec, timeout: Duration) -> Result<(), String> {
        let id = self.next_id();
        let params = json!({
            "protocolVersion": HANDSHAKE_VERSIONS[0],
            "capabilities": {},
            "clientInfo": { "name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION") },
        });
        let body = self.request_body(id, "initialize", &params, Era::Legacy);
        let result = self
            .transport
            .request(body, &[], id, timeout, None)
            .map_err(|e| format!("{}: neither modern nor legacy connect: {e}", spec.name))?;
        if let Some(v) = result.get("protocolVersion").and_then(Value::as_str) {
            crate::debug!("mcp {}: legacy session ({v})", spec.name);
        }
        self.server_info = result
            .get("serverInfo")
            .and_then(|s| s.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string);
        self.era = Era::Legacy;
        // The legacy protocol requires this notification before any other
        // request. It has no id and no reply; a failure is not fatal, since
        // plenty of servers ignore it.
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        if let Err(e) = self.transport.notify(note, timeout) {
            crate::debug!("mcp {}: notifications/initialized failed: {e}", spec.name);
        }
        Ok(())
    }

    /// True if a discover result names a version this client speaks. The
    /// `_meta.serverInfo` stamp is display-only, so its shape is never a reason
    /// to reject a connect.
    fn adopt_modern(&mut self, result: &Value) -> bool {
        if let Some(name) = result
            .get("_meta")
            .and_then(|m| m.get("io.modelcontextprotocol/serverInfo"))
            .and_then(|s| s.get("name"))
            .and_then(Value::as_str)
        {
            self.server_info = Some(name.to_string());
        }
        result
            .get("supportedVersions")
            .and_then(Value::as_array)
            .map(|vs| {
                vs.iter()
                    .filter_map(Value::as_str)
                    .any(|v| MODERN_VERSIONS.contains(&v))
            })
            .unwrap_or(false)
    }

    /// Assemble a request in the session era (see [`assemble_request`]).
    fn request_body(&self, id: u64, method: &str, params: &Value, era: Era) -> Value {
        assemble_request(id, method, params, era)
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, String> {
        let era = self.era;
        let version = LATEST_MODERN;
        let id = self.next_id();
        let body = self.request_body(id, method, &params, era);
        let headers = match era {
            Era::Modern => Self::headers_for(method, &params, version),
            Era::Legacy => Vec::new(),
        };
        self.transport.request(body, &headers, id, timeout, cancel)
    }

    /// `tools/list`, following pagination. `nextCursor` is opaque, so the only
    /// correct thing to do with it is send it back unchanged.
    ///
    /// It runs only at startup, so it is bounded by the connect deadline, not
    /// the call timeout: a server that negotiates and then never answers must
    /// not hold up the start for minutes.
    fn list_tools(&mut self, spec: &ServerSpec) -> Result<Vec<RemoteTool>, String> {
        let timeout = spec.connect_timeout();
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let mut params = match self.era {
                Era::Modern => json!({"_meta": Self::envelope(LATEST_MODERN)}),
                Era::Legacy => json!({}),
            };
            if let Some(c) = &cursor {
                params["cursor"] = json!(c);
            }
            let result = self
                .request("tools/list", params, timeout, None)
                .map_err(|e| format!("{}: tools/list failed: {e}", spec.name))?;
            for t in result
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(tool) = parse_tool(t, &spec.name) {
                    tools.push(tool);
                }
            }
            match result.get("nextCursor").and_then(Value::as_str) {
                Some(c) if !c.is_empty() => cursor = Some(c.to_string()),
                _ => break,
            }
        }
        Ok(tools)
    }

    /// `tools/call`. A tool-level failure is an outcome with `is_error`, not an
    /// `Err`: the protocol asks servers to report those inside the result so
    /// the model can see and correct them, and hiding it behind an error would
    /// lose that.
    fn call_tool(
        &mut self,
        name: &str,
        arguments: &Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<CallOutcome, String> {
        let params = match self.era {
            Era::Modern => json!({
                "name": name,
                "arguments": arguments,
                "_meta": Self::envelope(LATEST_MODERN),
            }),
            Era::Legacy => json!({ "name": name, "arguments": arguments }),
        };
        let result = self.request("tools/call", params, timeout, cancel)?;
        Ok(parse_call_result(&result))
    }
}

/// Codes that mean the server itself rejected us, so a legacy fallback would
/// only produce a second, more confusing error.
fn is_mcp_protocol_wide(code: i64) -> bool {
    // JSON-RPC: parse error, invalid request, invalid params, internal error,
    // and the MCP auth/forbidden family. Method-level codes are deliberately
    // not here.
    matches!(code, -32700 | -32600 | -32602 | -32603)
        || (-32099..=-32000).contains(&code) && !matches!(code, -32001 | -32022)
}

/// The newest modern version from a `-32022` payload's `supported` list.
fn best_modern(err: &str) -> Option<String> {
    rpc_data(err)?
        .get("supported")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|v| MODERN_VERSIONS.contains(v))
        .max()
        .map(str::to_string)
}

/// One advertised tool, or `None` if it has no usable name. A nameless entry is
/// skipped rather than failing the listing: one broken tool must not hide the
/// server's others.
fn parse_tool(value: &Value, server: &str) -> Option<RemoteTool> {
    let name = value.get("name")?.as_str()?.to_string();
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let input_schema = value
        .get("inputSchema")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    Some(RemoteTool {
        exposed: exposed_name(server, &name),
        name,
        description,
        input_schema,
    })
}

/// The name the model sees. The `mcp__` prefix keeps a remote tool from ever
/// colliding with a built-in (`bash`, `read`, …), and the server segment makes
/// the origin readable in a status line. The tool segment is sanitised to the
/// character set providers accept for function names; an MCP name may legally
/// contain dots, spaces or slashes.
pub(crate) fn exposed_name(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{}", sanitize_tool(tool))
}

fn sanitize_tool(tool: &str) -> String {
    let mut out: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // A name that starts with a digit is rejected by some providers too.
    if out
        .chars()
        .next()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false)
    {
        out.insert(0, '_');
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// Split an exposed name back into (server, tool). Only the first separator
/// after the prefix is structural: a tool name may itself contain `__`.
///
/// Routing goes through the pool's table, not through parsing, so this is used
/// for display (a status line, a log entry) and by the tests that pin the
/// naming scheme.
pub(crate) fn split_exposed(exposed: &str) -> Option<(&str, &str)> {
    let rest = exposed.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

fn parse_call_result(value: &Value) -> CallOutcome {
    let mut text = String::new();
    let mut extras = Vec::new();
    for block in value
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
            }
            other => extras.push(describe_block(other, block)),
        }
    }
    CallOutcome {
        text,
        structured: value.get("structuredContent").cloned(),
        is_error: value
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        extras,
    }
}

/// A short placeholder for a non-text block. The bytes are never forwarded: a
/// resource blob is not something the model can act on, and an image belongs on
/// the vision path rather than in a tool result.
fn describe_block(kind: &str, block: &Value) -> String {
    let mime = block.get("mimeType").and_then(Value::as_str).unwrap_or("?");
    // base64 payloads: 4 characters are 3 bytes.
    let bytes = block
        .get("data")
        .or_else(|| block.get("blob"))
        .and_then(Value::as_str)
        .map(|d| d.len() * 3 / 4)
        .unwrap_or(0);
    match kind {
        "image" => format!("[image {mime}, {bytes} bytes]"),
        "audio" => format!("[audio {mime}, {bytes} bytes]"),
        "resource" | "resource_link" => format!("[resource {mime}, {bytes} bytes]"),
        "" => "[unknown content block]".into(),
        other => format!("[{other} content block]"),
    }
}

// ---------------------------------------------------------------------------
// Pool
// ---------------------------------------------------------------------------

/// A connected server. The advertised tool list is kept in the pool's
/// [`ToolInfo`] table, not here: a call routes by exposed name, and re-listing
/// on every reconnect would let what the model sees drift from what it was
/// told.
struct Client {
    session: Session,
    /// Set when a call was cancelled or failed: the session may still be
    /// holding an unread reply, so it must not be reused. The pool reconnects
    /// on the next call.
    broken: bool,
}

/// Tool schema + routing info captured at connect time. Kept separately from
/// the live sessions so the advertised tool set stays stable: a server that
/// lists different tools after a reconnect cannot silently change what the
/// model saw.
#[derive(Clone)]
struct ToolInfo {
    spec: Value,
    server: String,
    remote_name: String,
}

/// A server's session behind its own lock. A call holds this lock across its
/// network I/O, so a slow or hanging server delays only calls to itself; the
/// pool's table lock is never held for more than a lookup.
type Slot = Arc<Mutex<Client>>;

/// All configured servers.
pub(crate) struct Pool {
    specs: HashMap<String, ServerSpec>,
    clients: Mutex<HashMap<String, Slot>>,
    /// Grows when a server that failed at startup comes up later.
    tools: Mutex<Vec<ToolInfo>>,
    /// Servers that did not come up at startup and are retried in the
    /// background (see [`Pool::spawn_retries`]).
    pending: Mutex<HashMap<String, Pending>>,
    /// Tools dropped by the `THEGAN_MCP_MAX_TOOLS` cap, for a startup warning.
    dropped: AtomicUsize,
}

/// A server that did not come up, waiting for its next attempt.
struct Pending {
    error: String,
    next: Instant,
    delay: Duration,
}

/// First retry of a server that failed at startup, doubling up to the cap.
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(600);

impl Pool {
    /// Connect every configured server. `None` when nothing is configured, so
    /// the registry can skip the whole path.
    pub(crate) fn from_env() -> Option<Pool> {
        let specs = match ServerSpec::from_env() {
            Ok(s) => s,
            Err(e) => {
                crate::error!("mcp: configuration is invalid: {e}");
                return None;
            }
        };
        if specs.is_empty() {
            return None;
        }
        Some(Self::connect_all(specs))
    }

    /// Whether `THEGAN_MCP_SERVERS` holds anything at all — regardless of
    /// whether it parsed and connected. `/mcp` needs the difference between
    /// "nothing configured" and "configured but broken".
    pub(crate) fn configured_from_env() -> bool {
        std::env::var("THEGAN_MCP_SERVERS")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    }

    fn connect_all(specs: Vec<ServerSpec>) -> Pool {
        // Connect in declaration order so log lines and the tool cap are
        // deterministic.
        let order: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
        let pool = Pool::assemble(
            specs.into_iter().map(|s| (s.name.clone(), s)).collect(),
            HashMap::new(),
            Vec::new(),
        );
        for name in &order {
            let spec = &pool.specs[name];
            if let Err(e) = pool.bring_up(spec) {
                // One broken third-party server must not keep the agent from
                // starting. It is retried in the background, so a server that
                // was merely late (still starting, network not up yet) joins
                // the run instead of being lost until a restart.
                crate::error!(
                    "mcp: {} not connected: {e}; retrying in {}s",
                    spec.name,
                    RETRY_FIRST.as_secs()
                );
                pool.defer(name, e, RETRY_FIRST);
            }
        }
        pool
    }

    fn assemble(
        specs: HashMap<String, ServerSpec>,
        clients: HashMap<String, Slot>,
        tools: Vec<ToolInfo>,
    ) -> Pool {
        Pool {
            specs,
            clients: Mutex::new(clients),
            tools: Mutex::new(tools),
            pending: Mutex::new(HashMap::new()),
            dropped: AtomicUsize::new(0),
        }
    }

    /// Connect one server, list its tools and register both. Returns how many
    /// tools it contributes.
    fn bring_up(&self, spec: &ServerSpec) -> Result<usize, String> {
        let mut session = Session::connect(spec)?;
        let listed = session
            .list_tools(spec)
            .map_err(|e| format!("lists no tools: {e}"))?;
        crate::info!(
            "mcp: {} connected over {}{} with {} tool(s)",
            spec.name,
            describe_transport(&spec.transport),
            session
                .server_info
                .as_deref()
                .map(|s| format!(" [{s}]"))
                .unwrap_or_default(),
            listed.len()
        );
        let accepted = self.admit(spec, session.server_info.as_deref(), &listed)?;
        let client = Client {
            session,
            broken: false,
        };
        lock(&self.clients, "the MCP client table")?
            .insert(spec.name.clone(), Arc::new(Mutex::new(client)));
        Ok(accepted)
    }

    /// Add one server's tools to the advertised set: capped per server, so one
    /// chatty server cannot starve the others, and never under a name that is
    /// already taken.
    fn admit(
        &self,
        spec: &ServerSpec,
        server_info: Option<&str>,
        listed: &[RemoteTool],
    ) -> Result<usize, String> {
        let max = env_secs("THEGAN_MCP_MAX_TOOLS", DEFAULT_MAX_TOOLS as u64) as usize;
        let mut tools = lock(&self.tools, "the MCP tool table")?;
        let mut used: HashSet<String> = tools
            .iter()
            .filter_map(|t| t.spec["function"]["name"].as_str().map(str::to_string))
            .collect();
        let mut accepted = 0usize;
        for tool in listed {
            if accepted >= max {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if !used.insert(tool.exposed.clone()) {
                // Two servers (or two tool names that sanitise to the same
                // thing) must never produce one ambiguous name.
                crate::error!(
                    "mcp: {} tool {:?} collides with an already registered name {:?}; skipped",
                    spec.name,
                    tool.name,
                    tool.exposed
                );
                self.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            accepted += 1;
            tools.push(ToolInfo {
                spec: json!({
                    "type": "function",
                    "function": {
                        "name": tool.exposed,
                        "description": tool_description(tool, spec, server_info),
                        "parameters": tool.input_schema,
                    }
                }),
                server: spec.name.clone(),
                remote_name: tool.name.clone(),
            });
        }
        // Stable order (by exposed name) so two runs advertise the same prompt.
        tools.sort_by_key(|t| {
            t.spec["function"]["name"]
                .as_str()
                .unwrap_or("")
                .to_string()
        });
        Ok(accepted)
    }

    fn defer(&self, name: &str, error: String, delay: Duration) {
        if let Ok(mut pending) = lock(&self.pending, "the MCP retry table") {
            pending.insert(
                name.to_string(),
                Pending {
                    error,
                    next: Instant::now() + delay,
                    delay,
                },
            );
        }
    }

    /// Try every pending server whose retry is due (every one with `force`).
    /// Returns when the next attempt is due, `None` once nothing is pending.
    pub(crate) fn retry_pending(&self, force: bool) -> Option<Instant> {
        let now = Instant::now();
        let mut due: Vec<String> = {
            let pending = lock(&self.pending, "the MCP retry table").ok()?;
            pending
                .iter()
                .filter(|(_, p)| force || p.next <= now)
                .map(|(name, _)| name.clone())
                .collect()
        };
        due.sort();
        for name in due {
            let Some(spec) = self.specs.get(&name) else {
                continue;
            };
            let outcome = self.bring_up(spec);
            let Ok(mut pending) = lock(&self.pending, "the MCP retry table") else {
                return None;
            };
            match outcome {
                Ok(_) => {
                    pending.remove(&name);
                }
                Err(e) => {
                    let delay = pending
                        .get(&name)
                        .map(|p| (p.delay * 2).min(RETRY_MAX))
                        .unwrap_or(RETRY_FIRST);
                    crate::debug!(
                        "mcp: {name} still not connected: {e}; next try in {}s",
                        delay.as_secs()
                    );
                    pending.insert(
                        name,
                        Pending {
                            error: e,
                            next: Instant::now() + delay,
                            delay,
                        },
                    );
                }
            }
        }
        lock(&self.pending, "the MCP retry table")
            .ok()?
            .values()
            .map(|p| p.next)
            .min()
    }

    /// Retry the servers that failed at startup on a background thread, off
    /// the path of any turn: a connect can take the full connect timeout. The
    /// thread holds only a weak reference, so it ends with the pool, and it
    /// ends as soon as every server is up.
    pub(crate) fn spawn_retries(pool: &Arc<Pool>) {
        let idle = lock(&pool.pending, "the MCP retry table")
            .map(|p| p.is_empty())
            .unwrap_or(true);
        if idle {
            return;
        }
        let weak = Arc::downgrade(pool);
        let spawned = std::thread::Builder::new()
            .name("mcp-retry".into())
            .spawn(move || loop {
                let next = match weak.upgrade() {
                    Some(pool) => pool.retry_pending(false),
                    None => return,
                };
                let Some(next) = next else { return };
                let wait = next.saturating_duration_since(Instant::now());
                std::thread::sleep(wait.max(Duration::from_secs(1)));
            });
        if let Err(e) = spawned {
            crate::error!("mcp: cannot start the retry thread: {e}");
        }
    }

    /// Log the outcome of the startup connect. Called once by the CLI so the
    /// line lands in the journal whether or not tools are used.
    pub(crate) fn report(&self) {
        let dropped = self.dropped.load(Ordering::Relaxed);
        if dropped > 0 {
            crate::info!(
                "mcp: {} tool(s) dropped (THEGAN_MCP_MAX_TOOLS={}, collisions)",
                dropped,
                env_secs("THEGAN_MCP_MAX_TOOLS", DEFAULT_MAX_TOOLS as u64)
            );
        }
        if let Ok(clients) = self.clients.lock() {
            if clients.is_empty() {
                crate::error!("mcp: no server connected");
            }
        }
    }

    /// Tool specs for the model, in a stable order.
    pub(crate) fn specs(&self) -> Vec<Value> {
        match lock(&self.tools, "the MCP tool table") {
            Ok(tools) => tools.iter().map(|t| t.spec.clone()).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// One line per configured server for `/mcp`: transport, how many tools it
    /// contributes and whether its session is currently usable. A server that
    /// is disconnected here is not an error — the next call reconnects — but a
    /// server that never connects is worth seeing without reading the journal.
    pub(crate) fn health(&self) -> String {
        let mut names: Vec<&String> = self.specs.keys().collect();
        names.sort();
        // The table lock is only ever held for a lookup, so a busy state here
        // means a *server* is in the middle of a call — `/mcp` must not block
        // the Telegram poll loop behind that, so it reports the state instead
        // of waiting for the lock.
        let clients = self.clients.try_lock();
        let clients = clients.ok();
        let tools = self.tools.lock().map(|t| t.clone()).unwrap_or_default();
        let pending = self.pending.lock().ok();
        let now = Instant::now();
        let mut out = format!("MCP servers: {}\n", names.len());
        for name in names {
            let spec = &self.specs[name];
            let n_tools = tools.iter().filter(|t| t.server == *name).count();
            let waiting = pending.as_ref().and_then(|p| p.get(name));
            let state = match (waiting, clients.as_ref().and_then(|c| c.get(name))) {
                (Some(p), _) => format!(
                    "not connected, next try in {}s: {}",
                    p.next.saturating_duration_since(now).as_secs(),
                    p.error
                ),
                (None, None) if clients.is_none() => "busy (a call is in progress)".into(),
                (None, None) => "not connected yet".into(),
                (None, Some(slot)) => match slot.try_lock() {
                    Err(_) => "busy (a call is in progress)".into(),
                    Ok(client) if client.broken => "broken (reconnects on the next call)".into(),
                    Ok(_) => "connected".into(),
                },
            };
            out.push_str(&format!(
                "  {name}: {} tool(s), {state}\n    {}\n",
                n_tools,
                describe_transport(&spec.transport)
            ));
        }
        let dropped = self.dropped.load(Ordering::Relaxed);
        if dropped > 0 {
            out.push_str(&format!("{dropped} tool(s) dropped by the cap.\n"));
        }
        out.trim_end().to_string()
    }

    /// Route a call to the owning server and render the outcome for the model.
    pub(crate) fn call(&self, exposed: &str, args: &Value, cancel: &AtomicBool) -> String {
        let info = match lock(&self.tools, "the MCP tool table") {
            Ok(tools) => tools
                .iter()
                .find(|t| t.spec["function"]["name"] == exposed)
                .cloned(),
            Err(e) => return format!("error: {e}"),
        };
        let Some(info) = info else {
            return format!("error: no MCP server offers {exposed:?}");
        };
        let server = info.server.clone();
        let remote = info.remote_name.clone();
        let Some(spec) = self.specs.get(&server) else {
            return format!("error: MCP server {server:?} is not configured");
        };
        // Only this server's session is locked for the call: another server's
        // slow answer must not hold up this one.
        let slot = match self.slot(&server, spec) {
            Ok(slot) => slot,
            Err(e) => return format!("error: MCP server {server:?} is unavailable: {e}"),
        };
        let Ok(mut client) = slot.lock() else {
            return format!("error: MCP server {server:?} is unusable");
        };
        // Reconnect a session that was dropped after a cancellation, or one
        // that died. A failed reconnect is reported rather than retried on
        // every call.
        if client.broken {
            match reconnect(&server, spec) {
                Ok(fresh) => *client = fresh,
                Err(e) => return format!("error: MCP server {server:?} is unavailable: {e}"),
            }
        }
        match client
            .session
            .call_tool(&remote, args, spec.timeout(), Some(cancel))
        {
            Ok(outcome) => {
                let rendered = outcome.render();
                if outcome.is_error {
                    // The protocol's own convention: a tool that failed says so
                    // inside the result, and the model is expected to see it.
                    format!("error reported by {server}: {rendered}")
                } else {
                    rendered
                }
            }
            Err(e) if e == CANCELLED => {
                // The reply will still arrive; the session cannot be trusted
                // with it, so it is dropped and rebuilt on the next call.
                client.broken = true;
                CANCELLED.to_string()
            }
            Err(e) => {
                // A JSON-RPC error is a complete, in-order answer: the session
                // is healthy and the model is meant to see the error. Only
                // transport-level failures leave the stream in doubt.
                if rpc_code(&e).is_none() {
                    client.broken = true;
                }
                format!("error: mcp {server}: {e}")
            }
        }
    }

    /// The session slot for one server, connecting it if the pool has none
    /// (startup may have failed, or a session may never have been built). The
    /// table lock is held for the lookup only — the connect runs without it, so
    /// a slow handshake cannot stall every other server.
    fn slot(&self, server: &str, spec: &ServerSpec) -> Result<Slot, String> {
        let existing = self
            .clients
            .lock()
            .map_err(|_| "the MCP client table is poisoned".to_string())?
            .get(server)
            .cloned();
        if let Some(slot) = existing {
            return Ok(slot);
        }
        let slot: Slot = Arc::new(Mutex::new(reconnect(server, spec)?));
        let mut clients = self
            .clients
            .lock()
            .map_err(|_| "the MCP client table is poisoned".to_string())?;
        match clients.entry(server.to_string()) {
            // Another call won the race: use its session and let ours go (the
            // guard above is dropped before this slot, so its close-out is not
            // run under the table lock).
            Entry::Occupied(entry) => Ok(entry.get().clone()),
            Entry::Vacant(entry) => Ok(entry.insert(slot).clone()),
        }
    }
}

/// Rebuild a session that was dropped after a cancellation. The tool list is
/// not re-fetched: the exposed names the model was given must keep working, and
/// a server that renamed a tool in the meantime is expected to say so when the
/// call arrives.
fn reconnect(server: &str, spec: &ServerSpec) -> Result<Client, String> {
    let session = Session::connect(spec)?;
    crate::debug!("mcp: reconnected {server}");
    Ok(Client {
        session,
        broken: false,
    })
}

/// The description a model sees. It names the server, because a model choosing
/// between dozens of namespaced tools needs to know where each one comes from,
/// and the exposed name alone is only a hint.
fn tool_description(tool: &RemoteTool, spec: &ServerSpec, server_info: Option<&str>) -> String {
    let mut d = format!("MCP tool '{}' on server '{}'", tool.name, spec.name);
    if let Some(s) = server_info {
        d.push_str(&format!(" ({s})"));
    }
    d.push('.');
    if !tool.description.trim().is_empty() {
        d.push(' ');
        d.push_str(tool.description.trim());
    }
    d
}

fn describe_transport(t: &Transport) -> String {
    match t {
        Transport::Stdio { command, .. } => format!("stdio: {command}"),
        Transport::Http { url, .. } => format!("http: {url}"),
    }
}

/// Is this a tool name this module owns?
pub(crate) fn is_mcp_tool(name: &str) -> bool {
    name.starts_with("mcp__")
}

/// Parse the model's argument JSON. A non-object is a caller mistake and is
/// reported as such; the arguments themselves pass through unchanged, since the
/// server validates them against its own schema.
pub(crate) fn parse_args(raw: &str) -> Result<Value, String> {
    let v: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    if v.is_object() {
        Ok(v)
    } else {
        Err("arguments must be a JSON object".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `std::env` is process-global; the tests that mutate it must not run
    /// concurrently or they observe each other's values.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn spec(name: &str) -> ServerSpec {
        ServerSpec::parse(&format!("{name}=stdio:true")).unwrap()
    }

    fn tool(name: &str, server: &str) -> RemoteTool {
        RemoteTool {
            name: name.into(),
            exposed: exposed_name(server, name),
            description: String::new(),
            input_schema: json!({"type": "object"}),
        }
    }

    #[test]
    fn parses_stdio_spec() {
        let s =
            ServerSpec::parse("fixture=stdio:/usr/bin/python3 /opt/x/mcp.py --verbose").unwrap();
        assert_eq!(s.name, "fixture");
        match s.transport {
            Transport::Stdio { command, args } => {
                assert_eq!(command, "/usr/bin/python3");
                assert_eq!(args, vec!["/opt/x/mcp.py", "--verbose"]);
            }
            _ => panic!("wrong transport"),
        }
    }

    #[test]
    fn parses_quoted_stdio_spec() {
        let s = ServerSpec::parse("f=stdio:'/opt/my dir/mcp' \"two words\" plain").unwrap();
        match s.transport {
            Transport::Stdio { command, args } => {
                assert_eq!(command, "/opt/my dir/mcp");
                assert_eq!(args, vec!["two words", "plain"]);
            }
            _ => panic!("wrong transport"),
        }
    }

    #[test]
    fn parses_http_spec_with_token() {
        let s = ServerSpec::parse("remote=http:https://example.com/mcp#s3cret").unwrap();
        match s.transport {
            Transport::Http { url, token } => {
                assert_eq!(url, "https://example.com/mcp");
                assert_eq!(token.as_deref(), Some("s3cret"));
            }
            _ => panic!("wrong transport"),
        }
        let s = ServerSpec::parse("r=http://127.0.0.1:8765/mcp").unwrap();
        match s.transport {
            Transport::Http { url, token } => {
                assert_eq!(url, "http://127.0.0.1:8765/mcp");
                assert_eq!(token, None);
            }
            _ => panic!("wrong transport"),
        }
    }

    #[test]
    fn rejects_bad_specs() {
        assert!(ServerSpec::parse("nope").is_err());
        assert!(ServerSpec::parse("=stdio:x").is_err());
        assert!(ServerSpec::parse("Bad Case=stdio:x").is_err());
        assert!(ServerSpec::parse("a=carrier pigeon").is_err());
        assert!(ServerSpec::parse("a=stdio:").is_err());
        assert!(ServerSpec::parse("a=http:ftp://x").is_err());
        assert!(ServerSpec::parse("a=stdio:x").is_ok());
        // A trailing fragment that is only '#' is not a token.
        let s = ServerSpec::parse("a=http:https://x/mcp#").unwrap();
        match s.transport {
            Transport::Http { url, token } => {
                assert_eq!(url, "https://x/mcp#");
                assert_eq!(token, None);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn shlex_handles_quotes_and_escapes() {
        assert_eq!(shlex("a b").unwrap(), vec!["a", "b"]);
        assert_eq!(shlex("'a b'").unwrap(), vec!["a b"]);
        assert_eq!(shlex("\"a\\\"b\"").unwrap(), vec!["a\"b"]);
        assert_eq!(shlex("a\\ b").unwrap(), vec!["a b"]);
        assert_eq!(shlex("  spaced   out  ").unwrap(), vec!["spaced", "out"]);
        // No shell: metacharacters are plain characters.
        assert_eq!(shlex("a; rm -rf /").unwrap(), vec!["a;", "rm", "-rf", "/"]);
        assert!(shlex("'unterminated").is_err());
        assert!(shlex("trailing\\").is_err());
    }

    #[test]
    fn exposed_names_round_trip() {
        assert_eq!(exposed_name("fixture", "echo"), "mcp__fixture__echo");
        assert_eq!(
            split_exposed("mcp__fixture__echo"),
            Some(("fixture", "echo"))
        );
        // A tool name may itself contain the separator; only the first split
        // after the prefix is structural.
        assert_eq!(split_exposed("mcp__srv__a__b"), Some(("srv", "a__b")));
        assert_eq!(split_exposed("bash"), None);
        assert_eq!(split_exposed("mcp__x__"), None);
        assert_eq!(split_exposed("mcp____y"), None);
    }

    #[test]
    fn exposed_names_are_provider_safe_and_unique() {
        // MCP names may contain characters providers reject in function names.
        assert_eq!(exposed_name("srv", "foo.bar baz"), "mcp__srv__foo_bar_baz");
        assert_eq!(exposed_name("srv", "a/b"), "mcp__srv__a_b");
        assert_eq!(exposed_name("srv", "9lives"), "mcp__srv___9lives");
        // The old scheme collided: `a__b` + `c` vs `a` + `b__c`. Server names
        // may no longer contain `__`, and tool names are sanitised, so the
        // mapping is injective for legal server names.
        assert!(ServerSpec::parse("a__b=stdio:x").is_err());
        assert_ne!(exposed_name("a", "b__c"), exposed_name("a", "b_c"));
    }

    #[test]
    fn split_servers_honours_quotes() {
        // A quoted `;` belongs to the command, not to the server list.
        let v = split_servers("a=stdio:python x.py --sep ';' ; b=stdio:true").unwrap();
        assert_eq!(v, vec!["a=stdio:python x.py --sep ';'", "b=stdio:true"]);
        let v = split_servers("a=stdio:'/opt/my dir/mcp' ; b=http://h/mcp").unwrap();
        assert_eq!(v, vec!["a=stdio:'/opt/my dir/mcp'", "b=http://h/mcp"]);
        // Escaped separators outside quotes stay literal too.
        let v = split_servers(r"a=stdio:x a\;b; b=stdio:y").unwrap();
        assert_eq!(v, vec![r"a=stdio:x a\;b", "b=stdio:y"]);
        assert!(split_servers("a=stdio:'unterminated").is_err());
    }

    #[test]
    fn connect_timeout_is_not_derived_from_call_timeout() {
        let _guard = env_lock();
        std::env::set_var("THEGAN_MCP_CONNECT_TIMEOUT", "20");
        std::env::set_var("THEGAN_MCP_TIMEOUT_SLOW", "300");
        std::env::set_var("THEGAN_MCP_SERVERS", "slow=stdio:x");
        let spec = ServerSpec::from_env().unwrap().remove(0);
        assert_eq!(spec.timeout, Some(Duration::from_secs(300)));
        assert_eq!(spec.connect_timeout(), Duration::from_secs(20));
        std::env::remove_var("THEGAN_MCP_CONNECT_TIMEOUT");
        std::env::remove_var("THEGAN_MCP_TIMEOUT_SLOW");
        std::env::remove_var("THEGAN_MCP_SERVERS");
    }

    #[test]
    fn rpc_and_http_errors_are_tagged_separately() {
        let rpc = rpc_error(-32602, "Invalid params".into(), None);
        assert_eq!(rpc_code(&rpc), Some(-32602));
        assert_eq!(http_code(&rpc), None);

        let http = http_error(400, "HTTP 400: nope".into());
        assert_eq!(http_code(&http), Some(400));
        assert_eq!(rpc_code(&http), None);
        assert_eq!(http_code("connection refused"), None);
    }

    #[test]
    fn notify_does_not_wait_for_a_reply() {
        // `cat` echoes stdin to stdout. If notify waited for a reply it would
        // block until the timeout, because the echoed notification carries no
        // id we would ever match.
        let transport = StdioTransport::spawn("cat", &[]).unwrap();
        let start = Instant::now();
        transport
            .notify(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "notify blocked for {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn notify_times_out_instead_of_blocking() {
        use std::io::Read;
        use std::net::TcpListener;
        // A server that accepts the notification and then says nothing: without
        // a deadline the worker thread — and the tool call waiting for it —
        // would hang until the server goes away.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            std::thread::sleep(Duration::from_secs(30));
        });
        let transport = HttpTransport::new(&format!("http://{addr}/mcp"), None).unwrap();
        let start = Instant::now();
        let err = transport
            .notify(
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                Duration::from_millis(300),
            )
            .expect_err("the notification must not wait forever");
        assert!(err.contains("timed out"), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "notify blocked for {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn modern_requests_carry_the_envelope_on_every_call() {
        let params = json!({"name": "echo", "arguments": {"text": "hi"}});
        // The envelope is inserted when absent…
        let req = request_with(&params, Era::Modern, 7);
        assert_eq!(req["id"], 7);
        assert_eq!(
            req["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            LATEST_MODERN
        );
        assert_eq!(
            req["params"]["_meta"]["io.modelcontextprotocol/clientInfo"]["name"],
            CLIENT_NAME
        );
        // …and an explicit one is respected rather than overwritten.
        let explicit = json!({"_meta": {"x": 1}});
        let req = request_with(&explicit, Era::Modern, 8);
        assert_eq!(req["params"]["_meta"], json!({"x": 1}));
        // Legacy requests stay bare.
        let req = request_with(&params, Era::Legacy, 9);
        assert!(req["params"].get("_meta").is_none());
    }

    /// `Session::request_body` without a live transport.
    fn request_with(params: &Value, era: Era, id: u64) -> Value {
        let mut params = params.clone();
        if era == Era::Modern {
            if let Some(obj) = params.as_object_mut() {
                if !obj.contains_key("_meta") {
                    obj.insert("_meta".into(), Session::envelope(LATEST_MODERN));
                }
            }
        }
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params})
    }

    #[test]
    fn headers_mirror_the_request() {
        let params = json!({"name": "echo", "arguments": {}});
        let h = Session::headers_for("tools/call", &params, LATEST_MODERN);
        let get = |k: &str| {
            h.iter()
                .find(|(a, _)| a == k)
                .map(|(_, b)| b.as_str())
                .unwrap_or("")
        };
        assert_eq!(get("mcp-protocol-version"), LATEST_MODERN);
        assert_eq!(get("mcp-method"), "tools/call");
        assert_eq!(get("mcp-name"), "echo");

        let h = Session::headers_for("tools/list", &json!({}), LATEST_MODERN);
        assert!(h.iter().all(|(k, _)| k != "mcp-name"));
    }

    #[test]
    fn best_modern_picks_the_newest_mutual_version() {
        let e = rpc_error(
            UNSUPPORTED_PROTOCOL_VERSION,
            "Unsupported protocol version".into(),
            Some(json!({"supported": ["2025-06-18", "2026-07-28"], "requested": "2026-01-01"})),
        );
        assert_eq!(best_modern(&e).as_deref(), Some("2026-07-28"));

        let e = rpc_error(
            UNSUPPORTED_PROTOCOL_VERSION,
            "Unsupported protocol version".into(),
            Some(json!({"supported": ["2025-06-18", "2025-11-25"]})),
        );
        assert_eq!(best_modern(&e), None);

        // No data object at all: not actionable.
        assert_eq!(best_modern(&rpc_error(-32022, "x".into(), None)), None);
    }

    #[test]
    fn error_tagging_round_trips() {
        let e = rpc_error(-32601, "Method not found".into(), Some(json!("tools/nope")));
        assert_eq!(rpc_code(&e), Some(-32601));
        assert_eq!(rpc_data(&e), Some(json!("tools/nope")));
        // A transport failure is not tagged.
        assert_eq!(rpc_code("connection refused"), None);
        assert_eq!(rpc_data("connection refused"), None);
    }

    #[test]
    fn legacy_denylist_matches_the_reference_policy() {
        // The codes that mean "legacy server, handshake instead".
        for code in [-32601, -32001] {
            assert!(!is_mcp_protocol_wide(code), "{code} must fall back");
        }
        assert!(!is_mcp_protocol_wide(-32022), "-32022 has its own branch");
        // A bare HTTP rejection is tagged separately from a JSON-RPC error
        // and is handled by the connect policy's own branch.
        assert!(http_code(&http_error(400, "HTTP 400".into())).is_some());
        assert_eq!(rpc_code(&http_error(400, "HTTP 400".into())), None);
        // Auth/forbidden and malformed requests are verdicts on us, not era.
        for code in [-32021, -32700, -32600] {
            assert!(is_mcp_protocol_wide(code), "{code} must not fall back");
        }
        // But -32602 (invalid params) is in *both* sets by design: the connect
        // path treats it as era evidence, since a legacy server rejects the
        // envelope as bad params.
        assert!(is_mcp_protocol_wide(-32602));
    }

    #[test]
    fn parses_modern_call_result() {
        let v = json!({
            "content": [{"type": "text", "text": "hi"}],
            "isError": false,
            "structuredContent": {"result": "hi"},
            "resultType": "complete"
        });
        let o = parse_call_result(&v);
        assert_eq!(o.text, "hi");
        assert!(!o.is_error);
        assert_eq!(o.structured, Some(json!({"result": "hi"})));
        assert!(o.extras.is_empty());
        assert_eq!(o.render(), "hi\nstructured: {\"result\":\"hi\"}");
    }

    #[test]
    fn parses_legacy_call_result_without_structured() {
        let v = json!({"content": [{"type": "text", "text": "hello"}]});
        let o = parse_call_result(&v);
        assert_eq!(o.text, "hello");
        assert_eq!(o.structured, None);
        assert!(!o.is_error);
        assert_eq!(o.render(), "hello");
    }

    #[test]
    fn renders_multiple_text_blocks_and_image_content() {
        let v = json!({
            "content": [
                {"type": "text", "text": "line one"},
                {"type": "text", "text": "line two"},
                {"type": "image", "mimeType": "image/png", "data": "AAAA"}
            ],
            "isError": true
        });
        let o = parse_call_result(&v);
        let r = o.render();
        assert!(r.starts_with("line one\nline two\n"), "{r}");
        assert!(r.contains("[image image/png, 3 bytes]"), "{r}");
        assert!(o.is_error);
    }

    #[test]
    fn describes_resource_and_unknown_blocks() {
        assert_eq!(
            describe_block(
                "resource",
                &json!({"type": "resource", "mimeType": "text/plain", "blob": "AAAAAAAA"})
            ),
            "[resource text/plain, 6 bytes]"
        );
        assert_eq!(describe_block("", &json!({})), "[unknown content block]");
        assert_eq!(
            describe_block("someFutureThing", &json!({})),
            "[someFutureThing content block]"
        );
    }

    #[test]
    fn renders_empty_result_marker() {
        let o = parse_call_result(&json!({"content": []}));
        assert_eq!(o.render(), "(empty result)");
    }

    #[test]
    fn parses_tool_with_schema_and_without() {
        let t = parse_tool(
            &json!({
                "name": "echo",
                "description": "echo it",
                "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}
            }),
            "fx",
        )
        .unwrap();
        assert_eq!(t.exposed, "mcp__fx__echo");
        assert_eq!(t.input_schema["type"], "object");

        // A missing schema degrades to a permissive object rather than a
        // schema-less function that some providers reject outright.
        let t2 = parse_tool(&json!({"name": "bare"}), "fx").unwrap();
        assert_eq!(t2.input_schema["type"], "object");
        assert!(t2.description.is_empty());

        // Nameless entries are skipped.
        assert!(parse_tool(&json!({"description": "x"}), "fx").is_none());
        // A non-string name is not usable either.
        assert!(parse_tool(&json!({"name": 7}), "fx").is_none());
    }

    #[test]
    fn parses_sse_frames() {
        let frame =
            ": keepalive\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}";
        assert_eq!(parse_sse_frame(frame).unwrap()["id"], 1);
        // Multi-line data is concatenated, as the SSE spec requires.
        let frame = "data: {\"jsonrpc\":\"2.0\",\ndata: \"id\":2,\"result\":{}}";
        assert_eq!(parse_sse_frame(frame).unwrap()["id"], 2);
        assert!(parse_sse_frame(": only a comment").is_none());
        assert!(parse_sse_frame("data: not json").is_none());
    }

    #[test]
    fn sse_stream_skips_notifications_and_foreign_ids() {
        // A logging notification before the reply is ordinary on a
        // streamable-HTTP stream; it must not abort the wait.
        let note = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{}}";
        assert!(reply_from_frame(note, Some(1)).unwrap().is_none());

        let foreign = b"data: {\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{}}";
        assert!(reply_from_frame(foreign, Some(1)).unwrap().is_none());

        let ours = b"data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}";
        assert_eq!(
            reply_from_frame(ours, Some(1)).unwrap(),
            Some(json!({"ok": true}))
        );

        // A frame that is addressed to us but malformed is still an error.
        let bad = b"data: {\"jsonrpc\":\"2.0\",\"id\":1}";
        assert!(reply_from_frame(bad, Some(1)).is_err());
    }

    #[test]
    fn finish_maps_errors_and_results() {
        let reply: RpcReply =
            serde_json::from_value(json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}}))
                .unwrap();
        assert_eq!(finish(reply).unwrap(), json!({"ok": true}));

        let reply: RpcReply = serde_json::from_value(
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "nope"}}),
        )
        .unwrap();
        let e = finish(reply).unwrap_err();
        assert_eq!(rpc_code(&e), Some(-32601));

        let reply: RpcReply = serde_json::from_value(json!({"jsonrpc": "2.0", "id": 1})).unwrap();
        assert!(finish(reply)
            .unwrap_err()
            .contains("neither result nor error"));
    }

    #[test]
    fn reply_with_extra_fields_is_accepted() {
        // A newer server must not break the parser: unknown fields are dropped
        // and `resultType` is not required by the client.
        let reply: RpcReply = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "result": {"content": [{"type": "text", "text": "x"}], "resultType": "complete"},
            "someFutureField": [1, 2]
        }))
        .unwrap();
        assert!(finish(reply).is_ok());
    }

    #[test]
    fn read_line_capped_enforces_the_limit() {
        let long = format!("{}\n", "x".repeat(100));
        let mut r = std::io::Cursor::new(long.into_bytes());
        let mut buf = Vec::new();
        assert_eq!(read_line_capped(&mut r, &mut buf, 1024).unwrap(), 101);

        let mut r = std::io::Cursor::new(b"short\nnext\n".to_vec());
        assert_eq!(read_line_capped(&mut r, &mut buf, 1024).unwrap(), 6);
        assert_eq!(buf, b"short\n");
        assert_eq!(read_line_capped(&mut r, &mut buf, 1024).unwrap(), 5);

        // An unterminated line over the cap is an error, not unbounded growth.
        let mut r = std::io::Cursor::new(vec![b'x'; 5000]);
        let err = read_line_capped(&mut r, &mut buf, 1000).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(buf.len() <= 1100, "buffer grew to {}", buf.len());
    }

    #[test]
    fn reader_delivers_messages_and_skips_noise() {
        // A server that logs to stdout must not break the stream.
        let input = b"not json\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"a\":1}}\n";
        let reader = Reader::new(BufReader::new(std::io::Cursor::new(input.to_vec())));
        match reader.wait(1, Duration::from_secs(2), None).unwrap() {
            Waited::Reply(v) => assert_eq!(v, json!({"a": 1})),
            Waited::Cancelled => panic!("unexpected cancellation"),
        }
    }

    #[test]
    fn reader_skips_replies_to_other_ids_and_notifications() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{\"wrong\":true}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"result\":{\"right\":true}}\n"
        );
        let reader = Reader::new(BufReader::new(std::io::Cursor::new(
            input.as_bytes().to_vec(),
        )));
        match reader.wait(5, Duration::from_secs(2), None).unwrap() {
            Waited::Reply(v) => assert_eq!(v, json!({"right": true})),
            Waited::Cancelled => panic!("unexpected cancellation"),
        }
    }

    #[test]
    fn reader_reports_closed_stream() {
        let reader = Reader::new(BufReader::new(std::io::Cursor::new(Vec::new())));
        let e = reader.wait(1, Duration::from_secs(2), None).unwrap_err();
        assert!(e.contains("closed"), "{e}");
    }

    #[test]
    fn reader_honours_cancel() {
        // Nothing will ever be sent: only cancellation can end this wait.
        let (_tx, rx) = mpsc::channel::<ReaderEvent>();
        let reader = Reader { rx, handle: None };
        let cancel = AtomicBool::new(true);
        match reader
            .wait(1, Duration::from_secs(30), Some(&cancel))
            .unwrap()
        {
            Waited::Cancelled => {}
            Waited::Reply(_) => panic!("expected cancellation"),
        }
    }

    #[test]
    fn reader_times_out_without_cancel() {
        let (_tx, rx) = mpsc::channel::<ReaderEvent>();
        let reader = Reader { rx, handle: None };
        let e = reader
            .wait(1, Duration::from_millis(150), None)
            .unwrap_err();
        assert!(e.contains("timed out"), "{e}");
    }

    #[test]
    fn parses_semicolon_separated_servers_from_env() {
        let _guard = env_lock();
        std::env::set_var(
            "THEGAN_MCP_SERVERS",
            "a=stdio:echo hi; b=http:http://127.0.0.1:9/mcp; ",
        );
        let specs = ServerSpec::from_env().unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name, "a");
        assert_eq!(specs[1].name, "b");
        std::env::remove_var("THEGAN_MCP_SERVERS");
    }

    #[test]
    fn rejects_duplicate_server_names() {
        let _guard = env_lock();
        std::env::set_var("THEGAN_MCP_SERVERS", "a=stdio:x; a=stdio:y");
        let e = ServerSpec::from_env().unwrap_err();
        assert!(e.contains("duplicate"), "{e}");
        std::env::remove_var("THEGAN_MCP_SERVERS");
    }

    #[test]
    fn no_servers_configured_is_not_an_error() {
        let _guard = env_lock();
        std::env::remove_var("THEGAN_MCP_SERVERS");
        assert!(ServerSpec::from_env().unwrap().is_empty());
        assert!(Pool::from_env().is_none());
    }

    #[test]
    fn per_server_timeout_from_env() {
        let _guard = env_lock();
        std::env::set_var("THEGAN_MCP_TIMEOUT_MY_SRV", "7");
        std::env::set_var("THEGAN_MCP_SERVERS", "my-srv=stdio:x");
        let specs = ServerSpec::from_env().unwrap();
        assert_eq!(specs[0].timeout, Some(Duration::from_secs(7)));
        std::env::remove_var("THEGAN_MCP_TIMEOUT_MY_SRV");
        std::env::remove_var("THEGAN_MCP_SERVERS");
    }

    #[test]
    fn parse_args_requires_an_object() {
        assert!(parse_args("{\"a\":1}").is_ok());
        assert!(parse_args("[1,2]").is_err());
        assert!(parse_args("not json").is_err());
    }

    #[test]
    fn is_mcp_tool_recognises_the_prefix_only() {
        assert!(is_mcp_tool("mcp__fx__echo"));
        assert!(!is_mcp_tool("bash"));
        // A built-in name that merely contains the prefix elsewhere is ours to
        // keep working; only a leading prefix routes to MCP.
        assert!(!is_mcp_tool("read__mcp__x"));
    }

    #[test]
    fn pool_without_clients_reports_cleanly() {
        let pool = Pool::assemble(HashMap::new(), HashMap::new(), Vec::new());
        assert!(pool.specs().is_empty());
        let cancel = AtomicBool::new(false);
        let msg = pool.call("mcp__x__y", &json!({}), &cancel);
        assert!(msg.contains("no MCP server offers"), "{msg}");
    }

    #[test]
    fn a_hanging_server_does_not_block_the_others() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        // "slow" accepts the request and never answers; "fast" answers it.
        let slow = TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_addr = slow.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = slow.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            std::thread::sleep(Duration::from_secs(60));
        });
        let fast = TcpListener::bind("127.0.0.1:0").unwrap();
        let fast_addr = fast.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = fast.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let body = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"fast reply"}]}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });
        // Sessions without a handshake, so the transports talk to the mocks.
        let session = |url: &str| Session {
            era: Era::Legacy,
            transport: TransportHandle::Http(HttpTransport::new(url, None).unwrap()),
            next_id: 1,
            server_info: None,
        };
        let client = |url: &str| {
            Arc::new(Mutex::new(Client {
                session: session(url),
                broken: false,
            }))
        };
        let slow_url = format!("http://{slow_addr}/mcp");
        let fast_url = format!("http://{fast_addr}/mcp");
        let tool_info = |server: &str, name: &str| ToolInfo {
            spec: json!({
                "type": "function",
                "function": { "name": exposed_name(server, name) }
            }),
            server: server.to_string(),
            remote_name: name.to_string(),
        };
        let pool = Arc::new(Pool::assemble(
            HashMap::from([
                (
                    "slow".to_string(),
                    ServerSpec::parse(&format!("slow=http:{slow_url}")).unwrap(),
                ),
                (
                    "fast".to_string(),
                    ServerSpec::parse(&format!("fast=http:{fast_url}")).unwrap(),
                ),
            ]),
            HashMap::from([
                ("slow".to_string(), client(&slow_url)),
                ("fast".to_string(), client(&fast_url)),
            ]),
            vec![tool_info("slow", "x"), tool_info("fast", "y")],
        ));

        let cancel = Arc::new(AtomicBool::new(false));
        let hanging = {
            let pool = Arc::clone(&pool);
            let cancel = Arc::clone(&cancel);
            std::thread::spawn(move || pool.call(&exposed_name("slow", "x"), &json!({}), &cancel))
        };
        // Let the hanging call reach the wire before the second one starts.
        std::thread::sleep(Duration::from_millis(300));

        let start = Instant::now();
        let out = pool.call(
            &exposed_name("fast", "y"),
            &json!({}),
            &AtomicBool::new(false),
        );
        let waited = start.elapsed();
        assert!(out.contains("fast reply"), "{out}");
        assert!(
            waited < Duration::from_secs(5),
            "the healthy server waited {waited:?} for the hanging one"
        );

        // The hanging call ends on the cancel flag, not on its timeout.
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(hanging.join().unwrap(), CANCELLED);
    }

    #[test]
    fn pool_specs_are_stable_and_capped() {
        // The cap is applied at connect time; verify the ordering rule and the
        // description text without a live server.
        let spec = spec("fx");
        let t = tool("echo", "fx");
        let d = tool_description(&t, &spec, Some("thegan-mcp-fixture"));
        assert!(
            d.starts_with("MCP tool 'echo' on server 'fx' (thegan-mcp-fixture)."),
            "{d}"
        );

        let mut t2 = tool("described", "fx");
        t2.description = "  Do a thing.  ".into();
        let d = tool_description(&t2, &spec, None);
        assert!(d.ends_with("Do a thing."), "{d}");
    }

    /// Serve one SSE response whose whole body arrives in a single chunk;
    /// `close` decides whether the server ends the stream afterwards.
    fn serve_sse_once(body: &'static str, close: bool) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 65536];
            let _ = std::io::Read::read(&mut s, &mut buf);
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
            let _ = std::io::Write::write_all(
                &mut s,
                format!("{head}{:x}\r\n{body}\r\n", body.len()).as_bytes(),
            );
            if close {
                let _ = std::io::Write::write_all(&mut s, b"0\r\n\r\n");
            } else {
                std::thread::sleep(Duration::from_secs(30));
            }
        });
        url
    }

    fn read_sse_from(
        url: String,
    ) -> Result<Result<serde_json::Value, String>, tokio::time::error::Elapsed> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let resp = reqwest::Client::new().post(&url).send().await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), read_sse_reply(resp, Some(7), None)).await
        })
    }

    const SSE_NOTE: &str =
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n";
    const SSE_REPLY: &str = "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";

    /// a notification and the reply arrive in one chunk and the server
    /// keeps the stream open. Only one frame is taken per network read, so
    /// the buffered reply waits for a chunk that never comes.
    #[test]
    fn an_sse_reply_already_buffered_is_not_left_waiting() {
        let body: &'static str = Box::leak(format!("{SSE_NOTE}{SSE_REPLY}").into_boxed_str());
        let result = read_sse_from(serve_sse_once(body, false));
        assert!(
            matches!(result, Ok(Ok(_))),
            "reply already in the buffer was not returned: {result:?}"
        );
    }

    /// two notifications and the reply arrive in one chunk, then the
    /// stream ends. After the first frame, the rest is parsed as *one* frame:
    /// the `data:` lines are glued together and the reply is lost.
    #[test]
    fn several_sse_frames_at_the_end_of_a_stream_are_all_parsed() {
        let body: &'static str =
            Box::leak(format!("{SSE_NOTE}{SSE_NOTE}{SSE_REPLY}").into_boxed_str());
        let result = read_sse_from(serve_sse_once(body, true));
        assert!(
            matches!(result, Ok(Ok(_))),
            "reply lost at the end of the stream: {result:?}"
        );
    }

    /// A minimal MCP server over HTTP (legacy handshake) with one tool,
    /// `echo`. While `up` is false it answers 503, like a server that is
    /// still starting when thegan does.
    fn late_http_server(up: Arc<AtomicBool>) -> String {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let reply = match (up.load(Ordering::SeqCst), request["method"].as_str()) {
                    (false, _) => None,
                    (true, Some("initialize")) => Some(json!({"protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}}, "serverInfo": {"name": "late", "version": "1"}})),
                    (true, Some("tools/list")) => Some(json!({"tools": [{"name": "echo",
                        "description": "Echo the text.", "inputSchema": {"type": "object"}}]})),
                    (true, Some("tools/call")) => Some(json!({"content": [{"type": "text",
                        "text": format!("echo: {}", request["params"]["arguments"]["text"].as_str().unwrap_or(""))}]})),
                    (true, _) => Some(Value::Null),
                };
                let response = match reply {
                    None => "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
                    Some(_) if request.get("id").is_none() => {
                        "HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
                    }
                    Some(result) => {
                        let body = if result.is_null() {
                            json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32601, "message": "no such method"}})
                        } else {
                            json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                        }
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        url
    }

    /// A server that is down at startup is retried, and its tools appear once
    /// it is up. Before, it stayed off until a restart: its tools were never
    /// registered, so no call could reach the lazy reconnect.
    #[test]
    fn a_server_that_was_down_at_startup_joins_later() {
        let up = Arc::new(AtomicBool::new(false));
        let url = late_http_server(up.clone());
        let pool = Pool::connect_all(vec![ServerSpec::parse(&format!("late=http:{url}")).unwrap()]);
        assert!(
            pool.specs().is_empty(),
            "precondition: the server is down at startup"
        );
        assert!(pool.health().contains("next try in"), "{}", pool.health());

        up.store(true, Ordering::SeqCst);
        assert!(
            pool.retry_pending(true).is_none(),
            "nothing should be pending any more"
        );
        let names: Vec<String> = pool
            .specs()
            .iter()
            .filter_map(|s| s["function"]["name"].as_str().map(str::to_string))
            .collect();
        assert_eq!(names, vec![exposed_name("late", "echo")]);
        let reply = pool.call(
            &exposed_name("late", "echo"),
            &json!({"text": "hi"}),
            &AtomicBool::new(false),
        );
        assert!(reply.contains("echo: hi"), "{reply}");
        assert!(pool.health().contains("connected"), "{}", pool.health());
    }
}
