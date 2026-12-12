//! Telegram channel.
//!
//! Long-poll `getUpdates`, reply with `sendMessage`. While a turn runs, a
//! placeholder shows a live status line; the finished answer replaces it.
//! Hand-rolled against the Bot API — no SDK.
//!
//! A model turn runs in its own task, so the poll loop stays responsive:
//! commands — above all `/stop` — take effect immediately even while a turn is
//! in flight. One turn runs at a time.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;
use std::sync::Mutex as StdMutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(windows)]
use tokio::net::{TcpListener, TcpStream};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;

use crate::agent::{Agent, Message, Part, Provider};
use crate::cli::Command;
use crate::config::{turn_timeout, Config};
use crate::memory::Memory;
use crate::status::{distill_notice, memory_footer, merge_usage, status_footer, STOPPED};

const MAX_LEN: usize = 4000;
/// Markdown chunk size; HTML escaping/tags add overhead below Telegram's 4096.
const MD_CHUNK: usize = 3300;
const POLL_TIMEOUT: u32 = 30;
/// Cap on queued messages while a turn runs; beyond this new messages are
/// rejected instead of growing the queue without bound.
const MAX_QUEUE: usize = 64;
/// Grace period for a /stop-cancelled turn to exit before it is aborted, so a
/// task that ignores the cancel flags can never hold the agent lock forever.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// Minimum gap between two status-message edits.
const EDIT_INTERVAL: Duration = Duration::from_millis(1200);
/// Telegram clears the "typing…" indicator after ~5 s, so we refresh it.
const TYPING_INTERVAL: Duration = Duration::from_secs(4);
/// How often the placeholder's elapsed clock is refreshed during a turn.
const DRAFT_TICK: Duration = Duration::from_secs(5);
/// How often the service looks for `spawn` jobs that have reached a terminal
/// state. Short enough to feel immediate, cheap enough not to matter.
const JOB_POLL: Duration = Duration::from_secs(10);

/// Where `--send` finds the running service: a Unix socket path on Unix, the
/// loopback port file on Windows.
fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("THEGAN_SOCKET") {
        return PathBuf::from(p);
    }
    #[cfg(unix)]
    let default = PathBuf::from("/tmp/thegan.sock");
    #[cfg(windows)]
    let default = std::env::temp_dir().join("thegan.sock");
    default
}

/// Send a message into the already running Telegram agent process.
#[cfg(unix)]
pub async fn send_to_running(text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("usage: thegan --send \"<message>\"".to_string());
    }
    let mut stream = UnixStream::connect(socket_path())
        .await
        .map_err(|e| format!("cannot connect to running agent: {e}"))?;
    stream
        .write_all(text.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    // Closing the write half marks the end: a message may span lines.
    stream.shutdown().await.map_err(|e| e.to_string())?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_to_string(&mut reply)
        .await
        .map_err(|e| e.to_string())?;
    if reply.trim() == "OK" {
        Ok(())
    } else {
        Err(reply.trim().to_string())
    }
}

/// Send a message into the already running Telegram agent process. Windows has
/// no Unix sockets in std, so the service listens on a loopback TCP port and
/// publishes the port number in `socket_path()`.
#[cfg(windows)]
pub async fn send_to_running(text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("usage: thegan --send \"<message>\"".to_string());
    }
    let port = std::fs::read_to_string(socket_path())
        .map_err(|e| format!("cannot find the running agent: {e}"))?;
    let addr = format!("127.0.0.1:{}", port.trim());
    let mut stream = TcpStream::connect(&addr)
        .await
        .map_err(|e| format!("cannot connect to running agent: {e}"))?;
    stream
        .write_all(text.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    // Closing the write half marks the end: a message may span lines.
    stream.shutdown().await.map_err(|e| e.to_string())?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_to_string(&mut reply)
        .await
        .map_err(|e| e.to_string())?;
    if reply.trim() == "OK" {
        Ok(())
    } else {
        Err(reply.trim().to_string())
    }
}

/// Largest message `--send` may hand over.
const MAX_SEND_TEXT: u64 = 1024 * 1024;

/// Read one `--send` message: everything up to EOF, without trailing newlines.
/// An oversized one is refused rather than cut short.
async fn read_sent_message(r: impl tokio::io::AsyncRead + Unpin) -> Result<String, String> {
    let mut text = String::new();
    r.take(MAX_SEND_TEXT + 1)
        .read_to_string(&mut text)
        .await
        .map_err(|e| e.to_string())?;
    if text.len() as u64 > MAX_SEND_TEXT {
        return Err("message too large".to_string());
    }
    text.truncate(text.trim_end_matches(['\r', '\n']).len());
    if text.is_empty() {
        return Err("empty message".to_string());
    }
    Ok(text)
}

#[cfg(unix)]
async fn socket_listener(tx: mpsc::Sender<String>) -> Result<(), String> {
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    let listener =
        UnixListener::bind(&path).map_err(|e| format!("socket bind {}: {e}", path.display()))?;
    loop {
        let (stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let tx = tx.clone();
        tokio::spawn(async move {
            let (r, mut w) = stream.into_split();
            let result = async {
                let text = read_sent_message(r).await?;
                tx.send(text)
                    .await
                    .map_err(|_| "agent is stopping".to_string())
            }
            .await;
            let response = if result.is_ok() { "OK\n" } else { "ERROR\n" };
            let _ = w.write_all(response.as_bytes()).await;
        });
    }
}

#[cfg(windows)]
async fn socket_listener(tx: mpsc::Sender<String>) -> Result<(), String> {
    // Loopback TCP, bound to an ephemeral port; the port number is written to
    // `socket_path()` so `thegan --send` can reach the running service.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("socket bind: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let path = socket_path();
    std::fs::write(&path, port.to_string())
        .map_err(|e| format!("socket file {}: {e}", path.display()))?;
    loop {
        let (stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let tx = tx.clone();
        tokio::spawn(async move {
            let (r, mut w) = stream.into_split();
            let result = async {
                let text = read_sent_message(r).await?;
                tx.send(text)
                    .await
                    .map_err(|_| "agent is stopping".to_string())
            }
            .await;
            let response = if result.is_ok() { "OK\n" } else { "ERROR\n" };
            let _ = w.write_all(response.as_bytes()).await;
        });
    }
}

#[derive(Deserialize)]
struct Updates {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error_code: Option<i64>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    result: Vec<Update>,
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<TgMessage>,
}

#[derive(Deserialize)]
struct TgMessage {
    chat: Chat,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    date: i64,
    #[serde(default)]
    photo: Option<Vec<PhotoSize>>,
    #[serde(default)]
    document: Option<FileMeta>,
    #[serde(default)]
    audio: Option<FileMeta>,
    #[serde(default)]
    voice: Option<FileMeta>,
    #[serde(default)]
    video: Option<FileMeta>,
    #[serde(default)]
    video_note: Option<FileMeta>,
    #[serde(default)]
    sticker: Option<FileMeta>,
}

/// One rendition of a photo. Telegram sends several sizes, ascending.
#[derive(Deserialize)]
struct PhotoSize {
    file_id: String,
    #[serde(default)]
    file_size: i64,
}

/// A generic Telegram file (document, audio, voice, video, …). Only the fields
/// we care about are declared; the rest are ignored.
#[derive(Deserialize)]
struct FileMeta {
    file_id: String,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    file_size: i64,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
}

/// How an attachment should be handled once fetched.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    /// Inline it as vision content (when `THEGAN_VISION` is on).
    Image,
    /// Save it and mention the path; the model reads it with its tools.
    File,
}

/// A pending attachment: what to fetch and how to treat it.
#[derive(Clone)]
struct MediaRef {
    file_id: String,
    name: Option<String>,
    mime: Option<String>,
    size: i64,
    kind: MediaKind,
}

impl TgMessage {
    /// The one attachment to fetch: a photo, document, audio, voice, video or
    /// sticker. Photos never carry a MIME type, so JPEG is assumed (Telegram's
    /// format); image documents keep their declared type.
    fn media(&self) -> Option<MediaRef> {
        if let Some(photos) = &self.photo {
            if let Some(p) = photos.iter().max_by_key(|p| p.file_size) {
                return Some(MediaRef {
                    file_id: p.file_id.clone(),
                    name: None,
                    mime: Some("image/jpeg".into()),
                    size: p.file_size,
                    kind: MediaKind::Image,
                });
            }
        }
        if let Some(d) = &self.document {
            return Some(media_of(d, MediaKind::File));
        }
        if let Some(v) = &self.video {
            return Some(media_of(v, MediaKind::File));
        }
        if let Some(v) = &self.audio {
            return Some(media_of(v, MediaKind::File));
        }
        if let Some(v) = &self.voice {
            return Some(MediaRef {
                file_id: v.file_id.clone(),
                name: v.file_name.clone(),
                mime: v.mime_type.clone().or_else(|| Some("audio/ogg".into())),
                size: v.file_size,
                kind: MediaKind::File,
            });
        }
        if let Some(v) = &self.video_note {
            return Some(MediaRef {
                file_id: v.file_id.clone(),
                name: v.file_name.clone(),
                mime: v.mime_type.clone().or_else(|| Some("video/mp4".into())),
                size: v.file_size,
                kind: MediaKind::File,
            });
        }
        if let Some(s) = &self.sticker {
            return Some(MediaRef {
                file_id: s.file_id.clone(),
                name: None,
                mime: Some("image/webp".into()),
                size: s.file_size,
                kind: MediaKind::File,
            });
        }
        None
    }
}

/// Build a `MediaRef` from a file field, treating a declared image type as an
/// inline-able image.
fn media_of(f: &FileMeta, fallback: MediaKind) -> MediaRef {
    let kind = match f.mime_type.as_deref() {
        Some(m) if m.starts_with("image/") => MediaKind::Image,
        _ => fallback,
    };
    MediaRef {
        file_id: f.file_id.clone(),
        name: f.file_name.clone(),
        mime: f.mime_type.clone(),
        size: f.file_size,
        kind,
    }
}

/// Aborts the wrapped task when dropped, so helper tasks (typing indicator,
/// editor) can never outlive a turn that was aborted or timed out.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Messages older than this (seconds, `THEGAN_MAX_AGE`) are dropped on
/// arrival: after a long outage we must not replay stale commands with a
/// full shell behind them.
fn max_age_secs() -> i64 {
    std::env::var("THEGAN_MAX_AGE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&s| s > 0)
        .unwrap_or(600)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A turn (or compaction) running in the background, cancellable via `/stop`.
struct Running {
    stop: watch::Sender<bool>,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<()>,
    started: Instant,
    /// Accumulated utility-model (status summariser) cost for this turn, so the
    /// timeout path can fold it into the footer too. `None` for `/compact`.
    utility_cost: Option<Arc<std::sync::Mutex<f64>>>,
}

fn base(cfg: &Config) -> String {
    format!("{}/bot{}", api_root(), cfg.telegram_token)
}

/// Telegram API root (no token, no trailing slash). `THEGAN_API_BASE`
/// overrides it, mostly to point tests at a mock.
fn api_root() -> String {
    std::env::var("THEGAN_API_BASE")
        .map(|b| b.trim_end_matches('/').to_string())
        .unwrap_or_else(|_| "https://api.telegram.org".to_string())
}

/// Telegram API client. A request timeout is essential: a hung `editMessageText`
/// or `sendMessage` must never wedge a turn.
fn api_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Render a `reqwest` failure with the request URL scrubbed.
///
/// `reqwest::Error`'s `Display` appends the URL it was made for, and every
/// Telegram URL carries the bot token in its path (`/bot<token>/…`). That text
/// reaches the journal and chat replies, so it must never be formatted raw —
/// the same `replace` [`tg_post`] and `send_file_with` already apply.
fn tg_err(e: &reqwest::Error, url: &str) -> String {
    e.to_string().replace(url, "<telegram>")
}

/// Base URL for downloading a file by its `file_path` (Bot API `getFile`).
/// Fetch one attachment and build the user turn for it. Images become
/// multimodal content (when `THEGAN_VISION` is on); everything else — and any
/// attachment when vision is off — yields a plain-text turn naming the saved
/// file, which the model opens with its own tools. `Ok(None)` means the
/// message carried nothing to act on. `root` is the Telegram API root.
async fn user_message(
    client: &reqwest::Client,
    cfg: &Config,
    root: &str,
    m: &TgMessage,
) -> Result<Option<Message>, String> {
    let text = m.text.clone().filter(|t| !t.is_empty());
    let caption = m.caption.clone().filter(|t| !t.is_empty());
    let Some(media) = m.media() else {
        return Ok(text.map(|t| Message::user(&t)));
    };

    let base_text = caption.or(text).unwrap_or_else(|| match media.kind {
        MediaKind::Image => "(Bild empfangen)".to_string(),
        MediaKind::File => "(Datei empfangen)".to_string(),
    });

    if media.size > 0 && media.size as u64 > cfg.max_upload_bytes {
        return Err(format!(
            "Datei ist zu groß ({} MB; Limit {} MB)",
            media.size / 1_048_576,
            cfg.max_upload_bytes / 1_048_576
        ));
    }

    let (data, path) = download_attachment(client, cfg, root, &media).await?;
    let mime = media
        .mime
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let note = format!(
        "\n\n[Attachment saved: {} ({}, {} bytes)]",
        path.display(),
        mime,
        data.len()
    );

    if media.kind == MediaKind::Image && cfg.vision {
        let parts = vec![
            Part::Text(format!("{base_text}{note}")),
            Part::Image {
                mime,
                data: base64_encode(&data),
            },
        ];
        return Ok(Some(Message::user_parts(parts)));
    }
    Ok(Some(Message::user(&format!("{base_text}{note}"))))
}

/// Download an attachment via `getFile` and save it under the upload dir.
/// Returns the raw bytes and the saved path.
async fn download_attachment(
    client: &reqwest::Client,
    cfg: &Config,
    root: &str,
    media: &MediaRef,
) -> Result<(Vec<u8>, PathBuf), String> {
    let url = format!("{}/bot{}/getFile", root, cfg.telegram_token);
    let resp = client
        .post(&url)
        .json(&json!({ "file_id": media.file_id }))
        .send()
        .await
        .map_err(|e| format!("getFile: {}", tg_err(&e, &url)))?;
    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("getFile: bad reply: {}", tg_err(&e, &url)))?;
    if v["ok"].as_bool() != Some(true) {
        return Err(format!(
            "getFile: {}",
            v["description"].as_str().unwrap_or("unknown error")
        ));
    }
    let file_path = v["result"]["file_path"]
        .as_str()
        .ok_or("getFile: keine file_path")?;
    let unique = v["result"]["file_unique_id"].as_str().unwrap_or("file");

    let file_url = format!("{}/file/bot{}/{}", root, cfg.telegram_token, file_path);
    let mut resp = client
        .get(&file_url)
        .send()
        .await
        .map_err(|e| format!("download: {}", tg_err(&e, &file_url)))?
        .error_for_status()
        .map_err(|e| format!("download: {}", tg_err(&e, &file_url)))?;
    // Hard cap on the actual body: the declared file_size can be 0 (unknown)
    // or wrong, and an unbounded .bytes() would buffer whatever arrives.
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("download: {}", tg_err(&e, &file_url)))?
    {
        if bytes.len() + chunk.len() > cfg.max_upload_bytes as usize {
            return Err(format!(
                "Datei überschreitet das Limit von {} MB",
                cfg.max_upload_bytes / 1_048_576
            ));
        }
        bytes.extend_from_slice(&chunk);
    }

    std::fs::create_dir_all(&cfg.upload_dir).map_err(|e| format!("mkdir: {e}"))?;
    let name = media
        .name
        .as_deref()
        .filter(|n| !n.trim().is_empty())
        .map(|n| format!("{}-{}", now_secs(), sanitize(n)))
        .unwrap_or_else(|| {
            format!(
                "{}-{}.{}",
                now_secs(),
                sanitize(unique),
                extension_for(file_path, &media.mime)
            )
        });
    let path = cfg.upload_dir.join(name);
    std::fs::write(&path, &bytes).map_err(|e| format!("write: {e}"))?;
    crate::info!(
        "saved attachment {} ({} bytes)",
        path.display(),
        bytes.len()
    );
    Ok((bytes, path))
}

/// Keep a filename safe: drop any path components and unusual characters.
fn sanitize(name: &str) -> String {
    let base = std::path::Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').to_string();
    if cleaned.is_empty() {
        "file".to_string()
    } else {
        cleaned
    }
}

/// Best extension for a saved file: prefer the one Telegram reported, fall
/// back to the MIME type.
fn extension_for(file_path: &str, mime: &Option<String>) -> String {
    if let Some(ext) = std::path::Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
    {
        let e = ext.to_ascii_lowercase();
        if e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()) {
            return e;
        }
    }
    match mime.as_deref() {
        Some("image/jpeg") => "jpg",
        Some("image/png") => "png",
        Some("image/webp") => "webp",
        Some("image/gif") => "gif",
        Some("application/pdf") => "pdf",
        Some("audio/ogg") => "ogg",
        Some("audio/mpeg") => "mp3",
        Some("video/mp4") => "mp4",
        _ => "bin",
    }
    .to_string()
}

/// Standard base64 (RFC 4648, with padding). Hand-rolled to keep the
/// dependency list at four crates.
fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Resolves when the process should stop: SIGTERM or SIGINT on Unix, Ctrl-C on
/// Windows.
#[cfg(unix)]
async fn wait_for_shutdown() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut intr = signal(SignalKind::interrupt()).expect("SIGINT handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = intr.recv() => {}
    }
}

#[cfg(windows)]
async fn wait_for_shutdown() {
    // Windows has no SIGTERM; Ctrl-C is the closest equivalent.
    let _ = tokio::signal::ctrl_c().await;
}

/// Run the long-poll loop forever.
pub async fn serve(cfg: &Config, agent: Agent) -> Result<(), String> {
    let client = api_client();
    set_commands(&client, cfg).await;
    learn_username(&client, cfg).await;
    let started_at = Instant::now();

    // Exit cleanly on SIGTERM/SIGINT (Unix) or Ctrl-C (Windows) so the current
    // history can be mined for durable memory first.
    let shutdown_sig = wait_for_shutdown();
    tokio::pin!(shutdown_sig);

    // Resume where we left off. Without this, a restart re-fetches the update
    // that was in flight (its `offset` was never confirmed) and answers it
    // twice. On a fresh start we skip whatever is already queued instead of
    // replaying old commands.
    let saved = read_offset();
    // Whether a cursor already existed tells the boot notice a first start
    // apart from a restart, so `resumed` is read before any offset is created.
    let resumed = saved.is_some();
    let mut offset: i64 = match saved {
        Some(o) => o,
        None => {
            let next = match last_update_id(&client, cfg).await {
                Ok(Some(id)) => id + 1,
                Ok(None) => 0,
                Err(e) => {
                    crate::error!(
                        "telegram: could not look up the newest update ({e}); starting at 0 and replaying the backlog"
                    );
                    0
                }
            };
            write_offset(next);
            next
        }
    };
    crate::info!(
        "serving: model {}, max_turns {}, compact_at {} tok",
        cfg.model,
        cfg.max_turns,
        cfg.compact_threshold
    );
    let (warn, notice) = cfg.compaction_notice();
    if warn {
        crate::warn!("{notice}");
    } else {
        crate::info!("{notice}");
    }
    crate::info!("telegram updates from offset {offset}");

    // Tell the owner a fresh process took over: deploys, host reboots and
    // crashes are otherwise invisible from the chat side. Best effort — a
    // notice that cannot be delivered must never delay the first poll.
    if cfg.boot_notice {
        match cfg.allowed_chat {
            Some(chat) => {
                let note = boot_notice(cfg, offset, resumed);
                if let Err(e) = send_message_id(&client, cfg, chat, &note).await {
                    crate::error!("boot notice failed: {e}");
                }
            }
            None => crate::info!("boot notice skipped: no THEGAN_CHAT configured"),
        }
    }

    // Live MCP health for the lock-free `/mcp` report. The pool is shared
    // with the agent's tool registry; health() uses try_lock internally.
    let mcp_pool = agent.mcp_pool();
    let agent = Arc::new(Mutex::new(agent));
    // Mirror of the few facts the read-only commands need, refreshed at every
    // turn end (and after a model switch), so they can be answered while the
    // agent lock is held by a running turn.
    let view = StdMutex::new(crate::agent::StatusView {
        started: Some(started_at),
        model: cfg.model.clone(),
        provider: cfg.api.label().to_string(),
        history: 0,
        last: None,
    });
    let view = &view;
    // Daily maintenance: once every 24h the service mines the new part of the
    // conversation and then folds staged proposals into the profile. Idle time
    // never triggers it; the event-driven distillation on compaction, /new and
    // shutdown stays in place so history that is about to be discarded is not
    // lost. The ticker runs whenever memory is enabled, whether
    // THEGAN_CURATE_AUTO applies the curation or stages it for /approve.
    if cfg.memory.enabled {
        let curate_cfg = cfg.clone();
        let agent = agent.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(24 * 60 * 60));
            ticker.tick().await;
            let mut last_len = 0usize;
            loop {
                ticker.tick().await;
                // 1. Mine the new tail. Non-blocking: an arriving turn wins,
                //    and the next daily run picks up the larger tail.
                if let Ok(mut a) = agent.try_lock() {
                    let (provider, model) = (a.provider(), a.model().to_string());
                    if let Some((len, result)) = a.distill_idle(last_len).await {
                        last_len = len;
                        match result {
                            Ok((facts, usage)) if facts > 0 => {
                                let footer = memory_footer(provider.label(), &model, &usage);
                                let _ = send_message(&curate_cfg, &distill_notice(facts, &footer))
                                    .await;
                            }
                            // A billed call that found nothing new still
                            // belongs in the chat; a short-circuited call
                            // (no tokens, no price) stays silent.
                            Ok((_, usage)) if usage.total_tokens > 0 || usage.cost.is_some() => {
                                let footer = memory_footer(provider.label(), &model, &usage);
                                let _ = send_message(
                                    &curate_cfg,
                                    &format!(
                                        "Memory distilling finished: nothing new to remember.\n{footer}"
                                    ),
                                )
                                .await;
                            }
                            Ok(_) => {}
                            Err(e) => crate::error!("memory: daily distillation failed: {e}"),
                        }
                    }
                } else {
                    crate::info!("memory: daily distillation skipped; a turn holds the agent");
                }
                // 2. Fold staged proposals in, the same job --curate runs.
                let mem = Memory::new(curate_cfg.memory.clone());
                if !mem.needs_curation() {
                    crate::info!("memory: no staged proposals; skipping daily curation");
                    continue;
                }
                let provider =
                    Provider::new(curate_cfg.api, &curate_cfg.api_key, &curate_cfg.model);
                match mem.curate(&provider).await {
                    Ok((report, usage)) => {
                        crate::info!("memory: daily curation: {report}");
                        let footer = memory_footer(provider.label(), &curate_cfg.model, &usage);
                        let _ = send_message(&curate_cfg, &curate_notice(&report, &footer)).await;
                    }
                    Err(e) => crate::error!("memory: daily curation failed: {e}"),
                }
            }
        });
    }
    let (send_tx, mut send_rx) = mpsc::channel::<String>(MAX_QUEUE);
    let _socket_task = tokio::spawn(async move {
        if let Err(e) = socket_listener(send_tx).await {
            crate::error!("send socket listener stopped: {e}");
        }
    });
    // Jobs live next to the configured memory dir, so a custom
    // THEGAN_MEMORY_DIR is honored without spawn re-reading the environment.
    let jobs_root = crate::tools::spawn::jobs_root(&cfg.memory.dir);
    // A finished job must not replay into the chat after a restart: mark the
    // whole backlog as reported once, then only look at what finishes later.
    if cfg.job_notify {
        crate::tools::spawn::prime(&jobs_root);
    }
    let mut job_tick = tokio::time::interval(JOB_POLL);
    job_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The long poll in flight. It outlives loop iterations: `select!` below
    // wakes for timers and finished turns, and a request recreated each time
    // would never complete on a link slower than those wake-ups.
    let mut poll = None;
    let mut current: Option<Running> = None;
    let mut stopping: Option<(Running, Instant)> = None;
    let mut queue: VecDeque<(i64, TgMessage)> = VecDeque::new();

    loop {
        while let Ok(text) = send_rx.try_recv() {
            let message = TgMessage {
                chat: Chat {
                    id: cfg.allowed_chat.unwrap_or(0),
                },
                text: Some(text),
                caption: None,
                date: now_secs(),
                photo: None,
                document: None,
                audio: None,
                voice: None,
                video: None,
                video_note: None,
                sticker: None,
            };
            let chat_id = message.chat.id;
            if current.as_ref().is_some_and(|r| !r.handle.is_finished()) {
                if queue.len() < MAX_QUEUE {
                    queue.push_back((chat_id, message));
                    let _ = send_message_id(
                        &client,
                        cfg,
                        chat_id,
                        &format!("🕓 Queued ({} waiting). Send /stop to cancel.", queue.len()),
                    )
                    .await;
                } else {
                    let _ = send_message_id(
                        &client,
                        cfg,
                        chat_id,
                        &format!("🕓 Queue full ({MAX_QUEUE}). Send /stop to cancel."),
                    )
                    .await;
                }
            } else {
                queue.push_back((chat_id, message));
            }
        }
        // Reap a stopped turn that did not exit in time: abort it so it can
        // never hold the agent lock while every later turn times out.
        if let Some((r, at)) = &stopping {
            if r.handle.is_finished() {
                stopping = None;
            } else if at.elapsed() > STOP_GRACE {
                crate::error!(
                    "stopped turn did not exit within {}s — aborting",
                    STOP_GRACE.as_secs()
                );
                r.handle.abort();
                stopping = None;
            }
        }
        // Reap a finished turn; force-stop one that overstayed its welcome, so
        // a wedged task can never leave the bot "busy" forever.
        if let Some(r) = &current {
            if r.handle.is_finished() {
                current = None;
            } else if r.started.elapsed() > turn_timeout() {
                crate::error!("turn exceeded {}s — cancelling", turn_timeout().as_secs());
                let r = current.take().expect("current turn exists");
                r.cancel.store(true, Ordering::Relaxed);
                let _ = r.stop.send(true);
                r.handle.abort();
                // The utility-model charge lives in the turn task, so read it
                // before the handle is consumed and fold it in below.
                let utility = r.utility_cost.clone();
                // Wait until run_turn has released the agent lock so the
                // partial stats from the last provider call are available.
                let _ = r.handle.await;
                let (mut stats, provider) = {
                    let a = agent.lock().await;
                    (a.last_stats().cloned(), a.provider_label())
                };
                if let Some(uc) = utility.as_ref() {
                    if let Some(stats) = stats.as_mut() {
                        if let Ok(cost) = uc.lock() {
                            if *cost > 0.0 {
                                stats.cost += *cost;
                                stats.cost_known = true;
                            }
                        }
                    }
                }
                if let Some(c) = cfg.allowed_chat {
                    let mut notice = "⏹ Turn timed out and was stopped.".to_string();
                    if let Some(stats) = stats.as_ref() {
                        if let Some(footer) = status_footer(stats, &provider, cfg) {
                            notice.push_str("\n\n");
                            notice.push_str(&footer);
                        }
                    }
                    let _ = send_message_id(&client, cfg, c, &notice).await;
                }
            }
        }

        // Start the next queued message once the agent is free.
        if current.is_none() {
            if let Some((qchat, qmsg)) = queue.pop_front() {
                current = Some(spawn_turn(cfg, &client, &agent, qchat, qmsg));
            }
        }

        let url = format!("{}/getUpdates", base(cfg));
        // `offset` only moves once an answer is processed, so a request kept
        // from an earlier iteration still asks for the right updates.
        let request = poll.get_or_insert_with(|| {
            Box::pin(
                client
                    .post(&url)
                    .json(&json!({ "timeout": POLL_TIMEOUT, "offset": offset }))
                    .timeout(Duration::from_secs(POLL_TIMEOUT as u64 + 20))
                    .send(),
            )
        });
        let response = tokio::select! {
            _ = &mut shutdown_sig => return shutdown(&client, cfg, &agent, &mut current, &mut stopping).await,
            // A `spawn` job reached a terminal state: hand the news to the
            // agent as a normal turn, exactly like an incoming message. All
            // jobs that finished in one tick share one notice, so a batch of
            // endings costs one agent turn instead of one per job. The
            // notified marker is written only after the notice is queued; if
            // the queue is full or we crash first, the job is reported again
            // rather than silently lost.
            _ = job_tick.tick(), if cfg.job_notify => {
                if let Some(chat) = cfg.allowed_chat {
                    let finished = crate::tools::spawn::poll(&jobs_root);
                    if !finished.is_empty() {
                        // One notice per batch of endings. If a notice is
                        // already waiting behind the running turn, merge the
                        // new jobs into it instead of queueing another turn.
                        let merged = queue
                            .iter_mut()
                            .find(|(_, m)| m.text.as_deref().is_some_and(is_job_notice))
                            .map(|(_, m)| {
                                if let Some(text) = m.text.as_mut() {
                                    *text = job_notice_append(text, &finished);
                                }
                            })
                            .is_some();
                        if !merged && queue.len() < MAX_QUEUE {
                            queue.push_back((chat, TgMessage {
                                chat: Chat { id: chat },
                                text: Some(job_notice(&finished)),
                                caption: None,
                                date: now_secs(),
                                photo: None,
                                document: None,
                                audio: None,
                                voice: None,
                                video: None,
                                video_note: None,
                                sticker: None,
                            }));
                        } else if !merged {
                            // Queue full: leave the jobs unmarked and retry
                            // on the next tick rather than losing the notice.
                            continue;
                        }
                        for job in &finished {
                            crate::tools::spawn::mark_notified(&jobs_root, &job.name, &job.outcome);
                        }
                    }
                }
                continue;
            },
            // Wake as soon as the running (or stopping) turn ends and once a
            // second to enforce the turn timeout and the stop grace period.
            _ = async {
                let handle = current
                    .as_mut()
                    .map(|r| &mut r.handle)
                    .or_else(|| stopping.as_mut().map(|(r, _)| &mut r.handle));
                match handle {
                    Some(h) => {
                        tokio::select! {
                            _ = h => {}
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        }
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                // A finished turn is when the mirror becomes stale; refresh it
                // here (the lock is free again) so the next `/status` matches
                // what the agent would print.
                if let Ok(a) = agent.try_lock() {
                    // The lock is free exactly when no turn holds it, which is
                    // also when the mirror can be refreshed.
                    if let Ok(mut v) = view.lock() {
                        *v = a.status_view(started_at);
                    }
                }
                continue;
            },
            Some(text) = send_rx.recv() => {
                let message = TgMessage {
                    chat: Chat { id: cfg.allowed_chat.unwrap_or(0) },
                    text: Some(text), caption: None, date: now_secs(), photo: None,
                    document: None, audio: None, voice: None, video: None,
                    video_note: None, sticker: None,
                };
                if queue.len() < MAX_QUEUE {
                    queue.push_back((cfg.allowed_chat.unwrap_or(0), message));
                }
                continue;
            },
            r = request => r,
        };
        poll = None;

        let updates: Updates = match response {
            Ok(r) => match r.json().await {
                Ok(u) => u,
                Err(e) => {
                    crate::error!("bad updates payload: {}", tg_err(&e, &url));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            },
            Err(e) => {
                crate::error!("poll failed: {}", tg_err(&e, &url));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        // Telegram can answer with `ok: false` instead of a result list — most
        // often a 409 Conflict when a second process polls the same bot token.
        // Report the real cause instead of a bare deserialisation failure.
        if !updates.ok {
            crate::error!(
                "telegram getUpdates rejected: {} (code {})",
                updates.description.as_deref().unwrap_or("unknown error"),
                updates.error_code.unwrap_or(0)
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }

        for update in updates.result {
            // Persist before handling the update: at-most-once, so a restart
            // mid-turn can never execute the same command twice.
            offset = update.update_id + 1;
            write_offset(offset);
            let Some(message) = update.message else {
                continue;
            };
            if let Some(allowed) = cfg.allowed_chat {
                if message.chat.id != allowed {
                    continue;
                }
            }
            let chat_id = message.chat.id;
            if message.date > 0 && now_secs() - message.date > max_age_secs() {
                crate::info!(
                    "dropping stale message from chat {chat_id} ({}s old)",
                    now_secs() - message.date
                );
                continue;
            }

            // The slash-command surface is text-only; an attachment-only or
            // captioned message falls straight through to a turn below.
            let text = message.text.clone().filter(|t| !t.is_empty());
            if let Some(text) = text.as_deref() {
                crate::info!("← chat {chat_id}: {}", crate::log::snippet(text, 200));

                // One table in `crate::commands` decides what a leading slash
                // means: which commands exist on this surface, how many
                // arguments they take and which of them need the agent lock.
                // Nothing is inferred from the raw text here.
                if let Some(parsed) =
                    crate::commands::parse(text, crate::commands::Surface::Telegram)
                {
                    let command = match parsed {
                        Ok(command) => command,
                        Err(reply) => {
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                            continue;
                        }
                    };
                    let spec = crate::commands::spec_of(&command);

                    // `/stop` is Telegram-specific and needs no lock, so it
                    // works even while a turn is mid-flight.
                    if matches!(command, Command::Stop) {
                        let dropped = queue.len();
                        queue.clear();
                        let notice = match current.take() {
                            Some(r) => {
                                r.cancel.store(true, Ordering::Relaxed);
                                let _ = r.stop.send(true);
                                crate::info!("/stop: cancelling running turn");
                                // Keep watching it: if it ignores the flags,
                                // the loop aborts it after STOP_GRACE instead
                                // of detaching a task that may hold the lock.
                                stopping = Some((r, Instant::now()));
                                if dropped > 0 {
                                    Some(format!("Stopping. {dropped} queued message(s) dropped."))
                                } else {
                                    None
                                }
                            }
                            None if stopping.is_some() => Some("Already stopping.".to_string()),
                            None if dropped > 0 => Some(format!(
                                "Nothing is running. {dropped} queued message(s) dropped."
                            )),
                            None => Some("Nothing is running.".to_string()),
                        };
                        if let Some(notice) = notice {
                            let _ = send_message_id(&client, cfg, chat_id, &notice).await;
                        }
                        continue;
                    }

                    // A non-blocking report answers immediately, even while a
                    // turn runs: it changes nothing and never waits for the
                    // lock, because its state is mirrored in `view`.
                    let instant = match &command {
                        Command::Status => mirrored_status(cfg, view).map(InstantReport::Reply),
                        other => instant_report(other, cfg, &mcp_pool),
                    };
                    if let Some(instant) = instant {
                        match instant {
                            InstantReport::Reply(reply) => {
                                let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                            }
                            InstantReport::Jobs { all } => {
                                spawn_jobs_report(cfg, &client, chat_id, all);
                            }
                        }
                        continue;
                    }

                    if is_busy(&current) {
                        let _ = send_message_id(&client, cfg, chat_id, busy(spec)).await;
                        continue;
                    }

                    // From here the command takes the agent lock; a lock that
                    // is somehow still held must not stall the poll loop.
                    let Ok(mut a) = agent.try_lock() else {
                        let _ = send_message_id(&client, cfg, chat_id, busy(spec)).await;
                        continue;
                    };

                    // Only commands that actually write the memory log are
                    // blocked by memory settings. `/help`, `/model`, `/new`,
                    // `/compact`, `/jobs`, `/mcp` and `/memory` stay usable
                    // with memory off; `/memory` reports that state.
                    if spec.is_some_and(|s| s.needs.memory) {
                        if let Some(note) = a.memory_write_block() {
                            let _ = send_message_id(&client, cfg, chat_id, note).await;
                            continue;
                        }
                    }

                    match command {
                        Command::New { forget } => {
                            if !forget && a.memory_log_off() {
                                // Say it here rather than dropping the fact
                                // quietly: `/new` without memory on simply
                                // clears, and the reply must not promise more.
                                crate::info!("/new: memory log off, nothing to distil");
                            }
                            let (dropped, done) = a.reset(!forget);
                            let distilling = done.is_some();
                            let provider = a.provider_label();
                            let model = a.active_model();
                            let reply = new_session_reply(dropped, forget, distilling);
                            if let Ok(mut v) = view.lock() {
                                v.history = 0;
                            }
                            // The lock is released before the (awaited) reply
                            // send; the background distillation reports on its
                            // own once the model call returns.
                            let notify =
                                distilling.then(|| (client.clone(), cfg.clone(), provider, model));
                            drop(a);
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                            if let Some((bg_client, bg_cfg, provider, model)) = notify {
                                if let Some(done) = done {
                                    tokio::spawn(async move {
                                        let message = match done.await {
                                            Ok(Ok((facts, usage))) => distill_notice(
                                                facts,
                                                &memory_footer(&provider, &model, &usage),
                                            ),
                                            Ok(Err(e)) => {
                                                format!("Memory distilling failed: {e}")
                                            }
                                            Err(_) => {
                                                "Memory distilling was cancelled.".to_string()
                                            }
                                        };
                                        let _ =
                                            send_message_id(&bg_client, &bg_cfg, chat_id, &message)
                                                .await;
                                    });
                                }
                            }
                        }
                        Command::Compact => {
                            drop(a);
                            current = Some(spawn_compact(cfg, &client, &agent, chat_id));
                        }
                        Command::Model(None) => {
                            let reply = a.model_list();
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Model(Some(arg)) => {
                            let reply = match a.set_model(&arg) {
                                Ok(msg) => {
                                    crate::config::write_model_choice(&format!(
                                        "{}:{}",
                                        a.provider_label(),
                                        a.active_model()
                                    ));
                                    format!(
                                        "{msg}\nSaved \u{2014} this applies after a restart too."
                                    )
                                }
                                Err(e) => format!("error: {e}"),
                            };
                            if let Ok(mut v) = view.lock() {
                                v.model = a.active_model();
                                v.provider = a.provider_label();
                            }
                            drop(a);
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Remember(text) => {
                            let reply = a.remember(&text).unwrap_or_else(|e| format!("error: {e}"));
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Forget(key) => {
                            let reply = a.forget(&key).unwrap_or_else(|e| format!("error: {e}"));
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Promote(id) => {
                            let reply = a.promote(&id).unwrap_or_else(|e| format!("error: {e}"));
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Approve => {
                            let reply = a.approve().unwrap_or_else(|e| format!("error: {e}"));
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Reject => {
                            let reply = a.reject().unwrap_or_else(|e| format!("error: {e}"));
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Memory => {
                            let reply = a.memory_status();
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Status => {
                            let reply = a.status_report(started_at);
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Cost(days) => {
                            let reply = a.cost_report(days.unwrap_or(7));
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Jobs { all } => {
                            // The report snapshots the job directory and only
                            // then talks to the utility model, so the (bounded)
                            // description call can run on its own task: a slow
                            // model cannot stall `/stop` or the next message.
                            let root = a.jobs_root();
                            let cfg_jobs = cfg.clone();
                            let client_jobs = client.clone();
                            tokio::spawn(async move {
                                let reply =
                                    crate::tools::spawn::report(&cfg_jobs, &root, all).await;
                                let _ =
                                    send_message_id(&client_jobs, &cfg_jobs, chat_id, &reply).await;
                            });
                            drop(a);
                        }
                        Command::Mcp => {
                            let reply = a.mcp_report();
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        Command::Help => {
                            let reply = crate::commands::help(crate::commands::Surface::Telegram);
                            let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                        }
                        // Telegram-only or CLI-only arms never reach this match.
                        Command::Stop | Command::Exit => {}
                    }
                    continue;
                }
            }

            // A model turn (or `/compact`) runs concurrently — one at a time;
            // extra messages are queued rather than rejected. The attachment
            // download happens inside the turn task, not here: a slow fetch
            // must not block the poll loop (/stop stays responsive).
            if current.as_ref().is_some_and(|r| !r.handle.is_finished()) {
                if queue.len() >= MAX_QUEUE {
                    let _ = send_message_id(
                        &client,
                        cfg,
                        chat_id,
                        &format!("🕓 Queue full ({MAX_QUEUE}). Send /stop to cancel."),
                    )
                    .await;
                    continue;
                }
                queue.push_back((chat_id, message));
                let _ = send_message_id(
                    &client,
                    cfg,
                    chat_id,
                    &format!("🕓 Queued ({} waiting). Send /stop to cancel.", queue.len()),
                )
                .await;
                continue;
            }
            current = Some(spawn_turn(cfg, &client, &agent, chat_id, message));
        }
    }
}

/// True while a turn or compaction is running *or just spawned* (its task may
/// not hold the agent lock yet, so `try_lock` alone would race).
fn is_busy(current: &Option<Running>) -> bool {
    current.as_ref().is_some_and(|r| !r.handle.is_finished())
}

/// Reply when a command needs the agent while a turn is running.
fn busy(spec: Option<&'static crate::commands::Spec>) -> &'static str {
    match spec {
        Some(spec) if spec.needs.blocking => {
            "Busy — a turn is running. Send /stop to cancel it, then repeat the command."
        }
        _ => "Busy — a turn holds the agent. Send /stop, then try again.",
    }
}

/// A read-only command that can be answered while a turn holds the agent lock.
#[derive(Debug)]
enum InstantReport {
    Reply(String),
    /// `/jobs` needs a directory snapshot and possibly a utility-model call,
    /// so it runs on its own task instead of blocking the poll loop.
    Jobs {
        all: bool,
    },
}

/// The commands that never need the agent lock: spend, job list and MCP
/// diagnosis. `None` means "not an instant command" — then the caller takes
/// the lock as usual.
fn instant_report(
    command: &Command,
    cfg: &Config,
    mcp_pool: &Option<Arc<crate::tools::mcp::Pool>>,
) -> Option<InstantReport> {
    match command {
        Command::Cost(days) => Some(InstantReport::Reply(crate::agent::cost_report(
            cfg,
            days.unwrap_or(7),
        ))),
        Command::Mcp => {
            let health = mcp_pool.as_ref().map(|pool| pool.health());
            Some(InstantReport::Reply(crate::agent::mcp_report(
                health.as_deref(),
            )))
        }
        Command::Jobs { all } => Some(InstantReport::Jobs { all: *all }),
        _ => None,
    }
}

/// Snapshot the job directory and render the report off the poll loop. The
/// utility-model descriptions can take seconds; `/stop` must stay responsive.
fn spawn_jobs_report(cfg: &Config, client: &reqwest::Client, chat_id: i64, all: bool) {
    let root = crate::tools::spawn::jobs_root(&cfg.memory.dir);
    let cfg_jobs = cfg.clone();
    let client_jobs = client.clone();
    tokio::spawn(async move {
        let reply = crate::tools::spawn::report(&cfg_jobs, &root, all).await;
        let _ = send_message_id(&client_jobs, &cfg_jobs, chat_id, &reply).await;
    });
}

/// `/status` needs the session's history size and last-turn figures. Both live
/// behind the agent lock, so the poll loop keeps the mirror `view` up to date
/// and reads it here — non-blocking, and a report that changes nothing.
fn mirrored_status(cfg: &Config, view: &StdMutex<crate::agent::StatusView>) -> Option<String> {
    let v = view.lock().ok()?;
    Some(crate::agent::status_report(cfg, &v))
}

/// The `/new` reply. It says exactly what happened: a distillation is only
/// announced when one actually started (memory log on, facts to distil), and a
/// no-op never invents a cost line.
fn new_session_reply(dropped: usize, forget: bool, distilling: bool) -> String {
    let head = format!("New session. History cleared ({dropped} messages dropped");
    if forget {
        format!("{head}; nothing remembered).")
    } else if distilling {
        format!("{head}; durable facts distilled in the background).")
    } else {
        format!("{head}; nothing to distil).")
    }
}

/// Spawn a streamed model turn in the background.
fn spawn_turn(
    cfg: &Config,
    client: &reqwest::Client,
    agent: &Arc<Mutex<Agent>>,
    chat_id: i64,
    m: TgMessage,
) -> Running {
    let (stop, stop_rx) = watch::channel(false);
    let cancel = Arc::new(AtomicBool::new(false));
    let utility_cost = Arc::new(std::sync::Mutex::new(0.0));
    let handle = tokio::spawn(run_turn(
        cfg.clone(),
        client.clone(),
        agent.clone(),
        chat_id,
        m,
        stop_rx,
        cancel.clone(),
        utility_cost.clone(),
    ));
    Running {
        stop,
        cancel,
        handle,
        started: Instant::now(),
        utility_cost: Some(utility_cost),
    }
}

/// Spawn a `/compact` in the background.
fn spawn_compact(
    cfg: &Config,
    client: &reqwest::Client,
    agent: &Arc<Mutex<Agent>>,
    chat_id: i64,
) -> Running {
    let (stop, stop_rx) = watch::channel(false);
    let cancel = Arc::new(AtomicBool::new(false));
    let handle = tokio::spawn(run_compact(
        cfg.clone(),
        client.clone(),
        agent.clone(),
        chat_id,
        stop_rx,
    ));
    Running {
        stop,
        cancel,
        handle,
        started: Instant::now(),
        utility_cost: None,
    }
}

/// On SIGTERM/SIGINT: cancel any running turn (bounded), then distill memory.
async fn shutdown(
    client: &reqwest::Client,
    cfg: &Config,
    agent: &Arc<Mutex<Agent>>,
    current: &mut Option<Running>,
    stopping: &mut Option<(Running, Instant)>,
) -> Result<(), String> {
    let _ = client;
    crate::info!("signal: stopping turn and distilling memory");
    if let Some((r, _)) = stopping.take() {
        r.handle.abort();
    }
    if let Some(r) = current.take() {
        r.cancel.store(true, Ordering::Relaxed);
        let _ = r.stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), r.handle).await;
    }
    // Best effort: never let shutdown hang on a busy turn or a slow provider.
    let done = tokio::time::timeout(Duration::from_secs(20), async {
        let mut a = agent.lock().await;
        let provider = a.provider_label();
        let model = a.active_model();
        let result = a.distill_on_shutdown().await;
        (provider, model, result)
    })
    .await;
    match done {
        Ok((provider, model, Some(Ok((facts, usage))))) => {
            let message = distill_notice(facts, &memory_footer(&provider, &model, &usage));
            if let Some(chat) = cfg.allowed_chat {
                let _ = send_message_id(client, cfg, chat, &message).await;
            }
        }
        Ok((_, _, Some(Err(e)))) => crate::error!("memory distill on shutdown failed: {e}"),
        Ok(_) => {}
        Err(_) => crate::error!("shutdown: distill skipped (still busy after 20s)"),
    }
    // Last act: leave the marker the next start reads as "exited on purpose".
    write_shutdown_marker();
    Ok(())
}

/// One streamed model turn, in the background. Cancellable via `stop`.
// The control channels are deliberately separate arguments: bundling them
// into a struct would only move the same eight values one level down.
#[allow(clippy::too_many_arguments)]
async fn run_turn(
    cfg: Config,
    client: reqwest::Client,
    agent: Arc<Mutex<Agent>>,
    chat_id: i64,
    m: TgMessage,
    mut stop: watch::Receiver<bool>,
    cancel: Arc<AtomicBool>,
    utility_cost: Arc<std::sync::Mutex<f64>>,
) {
    // Build the user turn here (not in the poll loop): the attachment download
    // can take tens of seconds and must not block /stop or queueing.
    let user = match user_message(&client, &cfg, &api_root(), &m).await {
        Ok(Some(u)) => u,
        Ok(None) => return,
        Err(e) => {
            crate::error!("attachment failed: {e}");
            let _ = send_message_id(
                &client,
                &cfg,
                chat_id,
                &format!("Could not load the attachment: {e}"),
            )
            .await;
            match m.text.clone().filter(|t| !t.is_empty()) {
                Some(t) => Message::user(&t),
                None => return,
            }
        }
    };
    if m.text.as_deref().unwrap_or("").is_empty() {
        crate::info!(
            "← chat {chat_id}: [attachment] {}",
            crate::log::snippet(&user.text_content(), 200)
        );
    }
    // Plain text of the turn, for the status-line summariser.
    let request = user.text_content();
    // A failed placeholder (e.g. a 429 that outlived the retry) must not drop
    // the message: the turn runs anyway and the answer is sent fresh.
    let msg_id = match send_plain(&client, &cfg, chat_id, working_status(&cfg.language)).await {
        Ok(id) => Some(id),
        Err(e) => {
            crate::error!("could not open reply message ({e}); answering without placeholder");
            None
        }
    };

    let started = Instant::now();
    let _typing = AbortOnDrop(tokio::spawn(typing_loop(
        cfg.clone(),
        client.clone(),
        chat_id,
    )));
    let (tx, rx) = mpsc::channel::<String>(64);
    let mut editor =
        msg_id.map(|id| tokio::spawn(edit_loop(cfg.clone(), client.clone(), chat_id, id, rx)));

    // While the turn runs the placeholder carries exactly one thing: the
    // summarised status line and its clock. No streamed answer text (that
    // looked like a half-finished reply), no tool syntax. The finished reply
    // replaces the placeholder when the turn ends.
    let draft = Arc::new(std::sync::Mutex::new(Draft::new(started)));
    {
        let mut d = draft.lock().unwrap_or_else(|e| e.into_inner());
        d.status = working_status(&cfg.language).to_string();
    }
    let tx_tool = tx.clone();
    // Tool labels are collected here; a utility model turns them into one
    // human-readable status line every `summary_interval` seconds.
    let use_summary = !cfg.utility_model.is_empty();
    let pending: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let summarizer = AbortOnDrop(tokio::spawn(summary_loop(
        cfg.clone(),
        request,
        pending.clone(),
        notify.clone(),
        draft.clone(),
        utility_cost.clone(),
        tx.clone(),
        use_summary,
    )));
    // Keeps the status clock ticking between tool calls.
    let ticker = AbortOnDrop(tokio::spawn(ticker_loop(draft.clone(), tx.clone())));
    drop(tx);
    let pending_cb = pending.clone();
    let notify_cb = notify.clone();
    let draft_tool = draft.clone();

    let mut a = agent.lock().await;
    let outcome = tokio::select! {
        r = a.run_turn_stream_msg(
            user,
            // Streamed text is deliberately dropped: the answer arrives once,
            // complete, at the end of the turn.
            |_delta| {},
            |label| {
                // Without the summariser the line names the tool only; the
                // command itself never reaches the chat.
                let status = if use_summary {
                    None
                } else {
                    let tool = label.split_whitespace().next().unwrap_or("");
                    Some(if tool.is_empty() {
                        working_status(&cfg.language).to_string()
                    } else {
                        format!("⚙ {tool} …")
                    })
                };
                if use_summary {
                    if let Ok(mut p) = pending_cb.lock() {
                        p.push(label.to_string());
                    }
                    notify_cb.notify_one();
                }
                if let Some(status) = status {
                    let snap = {
                        let mut d = draft_tool.lock().unwrap_or_else(|e| e.into_inner());
                        d.status = status;
                        d.render()
                    };
                    let _ = tx_tool.try_send(snap);
                }
            },
            &cancel,
        ) => Some(r),
        _ = stop.changed() => None,
    };
    let mut stats = a.last_stats().cloned();
    if let Some(ref mut stats) = stats {
        if let Ok(cost) = utility_cost.lock() {
            if *cost > 0.0 {
                stats.cost += *cost;
                stats.cost_known = true;
            }
        }
    }
    let distillations = a.take_completed_distillations();
    // The live provider label, not the startup config: `/model` may have moved
    // this session to another backend mid-conversation.
    let provider = a.provider_label();
    let model = a.active_model();
    drop(a);
    // Close the update channel *before* waiting for the editor: it exits only
    // once every sender is gone. Dropping them at the end of the function (as
    // the borrows would otherwise do) deadlocks here forever.
    drop(tx_tool);
    // Both helper tasks own a sender. Aborting their guards drops those
    // senders, which is what lets edit_loop observe the closed channel and
    // exit. Dropping only `tx_tool` leaves the ticker alive until the end of
    // the function, so the editor always waits out the 10 s timeout.
    drop(summarizer);
    drop(ticker);

    if let Some(ed) = editor.as_mut() {
        if tokio::time::timeout(Duration::from_secs(10), &mut *ed)
            .await
            .is_err()
        {
            crate::error!("reply editor did not stop; aborting it");
            ed.abort();
        }
    }

    let mut reply = match outcome {
        None => {
            crate::info!("turn cancelled by /stop");
            "⏹ Stopped.".to_string()
        }
        Some(Ok(reply)) => {
            crate::info!(
                "✓ replied {} chars in {:.1}s",
                reply.chars().count(),
                started.elapsed().as_secs_f64()
            );
            crate::info!("↩ {reply}");
            reply
        }
        Some(Err(e)) if e == STOPPED => {
            crate::info!("turn cancelled by /stop");
            "⏹ Stopped.".to_string()
        }
        Some(Err(e)) => {
            crate::error!("turn failed: {e}");
            format!("error: {e}")
        }
    };
    if let Some(stats) = stats.as_ref() {
        // Account for the turn (utility-model cost already folded in) before
        // the footer is rendered, so `/cost` and the budget line agree.
        a_cost(&agent, stats).await;
        if let Some(footer) = status_footer(stats, &provider, &cfg) {
            reply.push_str("\n\n");
            reply.push_str(&footer);
        }
    }
    if let Err(e) = finalize(&client, &cfg, chat_id, msg_id, &reply).await {
        crate::error!("could not finalize reply: {e}");
    }
    // Over budget: one notice per UTC day, so the spend stays visible without
    // nagging. Never a hard stop — the turn already ran.
    if let Some(notice) = crate::cost::budget_notice(&cfg, "chat") {
        let _ = send_message_id(&client, &cfg, chat_id, &notice).await;
    }
    // A single turn can run several distillations (one per automatic
    // compaction). Report them as one line instead of a burst of notices, and
    // stay silent for pure short-circuits (no facts, no tokens).
    if !distillations.is_empty() {
        let facts: usize = distillations.iter().map(|(f, _)| *f).sum();
        let usage = merge_usage(distillations.iter().map(|(_, u)| u));
        if facts > 0 || usage.total_tokens > 0 {
            let message = distill_notice(facts, &memory_footer(&provider, &model, &usage));
            let _ = send_message_id(&client, &cfg, chat_id, &message).await;
        }
    }
}

/// Record a finished turn in the cost log. The agent lock is taken briefly;
/// a poisoned lock is logged and skipped rather than losing the reply.
async fn a_cost(agent: &Arc<Mutex<Agent>>, stats: &crate::agent::TurnStats) {
    match agent.try_lock() {
        Ok(a) => a.record_turn_cost(stats),
        Err(_) => match tokio::time::timeout(Duration::from_secs(2), agent.lock()).await {
            Ok(a) => a.record_turn_cost(stats),
            Err(_) => crate::error!("cost: could not record the turn (agent busy)"),
        },
    }
}

/// `/compact` in the background (it makes a model call), cancellable via `stop`.
async fn run_compact(
    cfg: Config,
    client: reqwest::Client,
    agent: Arc<Mutex<Agent>>,
    chat_id: i64,
    mut stop: watch::Receiver<bool>,
) {
    let _typing = AbortOnDrop(tokio::spawn(typing_loop(
        cfg.clone(),
        client.clone(),
        chat_id,
    )));
    let mut a = agent.lock().await;
    let outcome = tokio::select! {
        r = a.compact_now() => Some(r),
        _ = stop.changed() => None,
    };
    // `/model` may have switched since startup: footers follow the live
    // provider/model, not the config the process booted with.
    let provider = a.provider_label();
    let model = a.active_model();
    drop(a);

    let reply = match outcome {
        None => "⏹ Stopped.".to_string(),
        Some(Ok((before, after, usage))) if after < before => {
            format!(
                "Compacted: {before} → {after} messages.\n{}",
                crate::status::memory_footer(&provider, &model, &usage)
            )
        }
        Some(Ok(_)) => "Nothing to compact yet (history is already short).".to_string(),
        Some(Err(e)) => format!("compaction failed: {e}"),
    };
    crate::info!("/compact: {reply}");
    let _ = send_message_id(&client, &cfg, chat_id, &reply).await;
}

/// One-line accounting for a memory distillation call.
/// The curation counterpart of [`distill_notice`].
pub(crate) fn curate_notice(report: &str, footer: &str) -> String {
    format!("Memory curation finished: {report}\n{footer}")
}

/// Send a message to the configured chat, used by `--curate` reports.
pub async fn send_message(cfg: &Config, text: &str) -> Result<(), String> {
    let chat = cfg
        .allowed_chat
        .ok_or("THEGAN_CHAT is required to send a message")?;
    let client = api_client();
    for part in crate::tgmd::chunk_md(text, MD_CHUNK) {
        send_rich(&client, cfg, chat, &part).await?;
    }
    Ok(())
}

/// Publish the slash commands so Telegram renders a menu button. The list comes
/// from the shared table, so the menu cannot advertise a command the parser
/// rejects (or miss one). A failure is logged rather than ignored: the menu is
/// the only place a user sees the command surface without asking for it.
async fn set_commands(client: &reqwest::Client, cfg: &Config) {
    let url = format!("{}/setMyCommands", base(cfg));
    if let Err(e) = post_commands(client, &url).await {
        crate::error!("{e}");
    }
}

/// The request behind [`set_commands`]. `url` carries the bot token, so the
/// error never repeats it.
async fn post_commands(client: &reqwest::Client, url: &str) -> Result<(), String> {
    let commands: Vec<serde_json::Value> = crate::commands::telegram_menu()
        .into_iter()
        .map(|(command, description)| json!({ "command": command, "description": description }))
        .collect();
    let sent = client
        .post(url)
        .json(&json!({ "commands": commands }))
        .send()
        .await;
    match sent {
        Ok(r) if r.status().is_success() => Ok(()),
        Ok(r) => Err(format!("setMyCommands: Telegram answered {}", r.status())),
        Err(e) => Err(format!("setMyCommands failed: {}", tg_err(&e, url))),
    }
}

/// Learn the bot's own username once at startup, so a command addressed to a
/// different bot in a group chat is left alone.
async fn learn_username(client: &reqwest::Client, cfg: &Config) {
    let url = format!("{}/getMe", base(cfg));
    match fetch_username(client, &url).await {
        Ok(name) => {
            crate::commands::set_bot_username(&name);
            crate::info!("telegram: @{name}");
        }
        Err(e) => crate::error!("{e}"),
    }
}

/// The request behind [`learn_username`]. `url` carries the bot token, so the
/// error never repeats it.
async fn fetch_username(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let r = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("getMe failed: {}", tg_err(&e, url)))?;
    r.json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|v| v["result"]["username"].as_str().map(str::to_string))
        .ok_or_else(|| "getMe: unexpected answer; @-suffixed commands stay accepted".to_string())
}

/// Where the Telegram update cursor is remembered between restarts. This is a
/// position marker, not conversation state: history still dies with the
/// process.
fn offset_file() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("thegan").join("offset")
}

fn read_offset() -> Option<i64> {
    std::fs::read_to_string(offset_file())
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Path of the "clean shutdown" marker, kept next to the update cursor.
fn shutdown_marker_file() -> PathBuf {
    offset_file().with_file_name("shutdown")
}

/// Record that this process is exiting on purpose. The next start compares the
/// marker against the wall clock, so a deploy reads as "clean" while a SIGKILL
/// or a panic (which cannot run any code) reads as "unexpected".
fn write_shutdown_marker() {
    let path = shutdown_marker_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, epoch_secs().to_string());
}

/// Consume the marker left by the previous run. `None` means it did not exit
/// through `shutdown()` — crash, SIGKILL or host power loss.
fn take_shutdown_marker() -> Option<u64> {
    let path = shutdown_marker_file();
    let raw = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    raw.trim().parse().ok()
}

fn epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Human "how long ago" for the boot notice, coarse on purpose: nobody needs
/// seconds once the gap is hours.
fn fmt_ago(secs: u64) -> String {
    match secs {
        0..=90 => format!("{secs}s"),
        s if s < 5400 => format!("{} min", (s + 30) / 60),
        s => format!("{} h", (s + 1800) / 3600),
    }
}

/// Prefix shared by all job notices, so a later batch can find and extend one
/// that is still waiting in the queue.
const JOB_NOTICE_PREFIX: &str = "\u{2699}\u{fe0f} spawned job";

fn is_job_notice(text: &str) -> bool {
    text.starts_with(JOB_NOTICE_PREFIX)
}

/// The message the agent gets when one or more `spawn` jobs stop running. It
/// lands in the chat as its own turn, so it also tells the owner what
/// happened; the agent is expected to pick the news up from there
/// (`spawn action=list`). Several jobs in one tick share one notice, so a
/// batch of endings costs one agent turn instead of one per job.
fn job_notice(jobs: &[crate::tools::spawn::FinishedJob]) -> String {
    match jobs {
        [job] => format!(
            "{JOB_NOTICE_PREFIX} {} just finished ({}). Have a look.",
            job.name, job.outcome
        ),
        _ => job_notice_append(&format!("{JOB_NOTICE_PREFIX}s just finished:"), jobs),
    }
}

/// Append more finished jobs to a notice that may already be queued, keeping
/// the single-job phrasing readable and avoiding a second agent turn.
fn job_notice_append(existing: &str, jobs: &[crate::tools::spawn::FinishedJob]) -> String {
    let mut entries: Vec<(String, String)> = Vec::new();
    let body = existing
        .strip_prefix(JOB_NOTICE_PREFIX)
        .unwrap_or(existing)
        .trim();
    let body = body.strip_suffix("Have a look.").unwrap_or(body).trim_end();
    // Multi-job form ends in a "- name: outcome" list.
    if let Some(rest) = body.strip_prefix("s just finished:") {
        for line in rest.lines() {
            if let Some((name, outcome)) = line
                .trim()
                .strip_prefix("- ")
                .and_then(|l| l.split_once(": "))
            {
                entries.push((name.to_string(), outcome.to_string()));
            }
        }
    } else {
        // Single-job form: "<name> just finished (<outcome>)."
        let rest = body.strip_suffix('.').unwrap_or(body);
        if let Some(rest) = rest.strip_suffix(')') {
            if let Some((name, outcome)) = rest.split_once(" just finished (") {
                entries.push((name.trim().to_string(), outcome.to_string()));
            }
        }
    }
    entries.extend(jobs.iter().map(|j| (j.name.clone(), j.outcome.clone())));
    let mut out = format!("{JOB_NOTICE_PREFIX}s just finished:");
    for (name, outcome) in entries {
        out.push_str(&format!("\n- {name}: {outcome}"));
    }
    out.push_str("\nHave a look.");
    out
}

/// The startup message: one line of identity, one line of provenance, so the
/// chat can tell a routine deploy from a crash at a glance.
fn boot_notice(cfg: &Config, offset: i64, resumed: bool) -> String {
    let mut s = format!(
        "\u{1f504} Thegan restarted\nv{} \u{b7} {} {} \u{b7} {} \u{b7} PID {}\nTelegram offset {}",
        env!("CARGO_PKG_VERSION"),
        cfg.api.label(),
        cfg.model,
        crate::status::hostname(),
        std::process::id(),
        offset
    );
    match take_shutdown_marker() {
        Some(t) => s.push_str(&format!(
            "\nPrevious run: clean shutdown ({} ago)",
            fmt_ago(epoch_secs().saturating_sub(t))
        )),
        None if resumed => s.push_str(
            "\nPrevious run: unexpected exit (no shutdown marker) \u{2014} crash or kill.",
        ),
        None => s.push_str("\nFirst start \u{2014} no previous marker."),
    }
    s
}

fn write_offset(offset: i64) {
    let path = offset_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Atomic like the memory store: a crash mid-write must not leave a torn
    // offset file behind.
    let tmp = path.with_extension("tmp");
    let res = std::fs::write(&tmp, offset.to_string()).and_then(|_| std::fs::rename(&tmp, &path));
    if let Err(e) = res {
        crate::error!("could not persist offset: {e}");
    }
}

/// The id of the newest queued update, if any (used to skip a fresh backlog).
async fn last_update_id(client: &reqwest::Client, cfg: &Config) -> Result<Option<i64>, String> {
    let url = format!("{}/getUpdates", base(cfg));
    let resp = client
        .post(&url)
        .json(&json!({ "offset": -1 }))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| tg_err(&e, &url))?;
    let updates: Updates = resp.json().await.map_err(|e| tg_err(&e, &url))?;
    Ok(updates.result.last().map(|u| u.update_id))
}

/// Keep Telegram's "typing…" indicator lit while a turn is in flight.
/// `sendChatAction` lasts ~5 s, so we refresh just under that. The task is
/// aborted by the caller when the turn finishes.
async fn typing_loop(cfg: Config, client: reqwest::Client, chat_id: i64) {
    loop {
        let _ = send_chat_action(&client, &cfg, chat_id).await;
        tokio::time::sleep(TYPING_INTERVAL).await;
    }
}

async fn send_chat_action(
    client: &reqwest::Client,
    cfg: &Config,
    chat_id: i64,
) -> Result<(), String> {
    let url = format!("{}/sendChatAction", base(cfg));
    client
        .post(&url)
        .json(&json!({ "chat_id": chat_id, "action": "typing" }))
        .send()
        .await
        .map_err(|e| tg_err(&e, &url))?;
    Ok(())
}

/// What the placeholder shows while a turn runs: one status line and a clock.
/// Nothing else — no streamed answer text, no tool syntax. The finished reply
/// replaces the placeholder when the turn ends.
struct Draft {
    status: String,
    started: Instant,
}

/// Static placeholder text in the configured language. Generated status lines
/// are localized by the utility model; these fallbacks must not leak German
/// into an English (or other non-German) chat.
fn working_status(language: &str) -> &'static str {
    match language {
        "de" => "⚙ Arbeitet …",
        _ => "⚙ Working …",
    }
}

fn tool_calls_status(language: &str, count: usize) -> String {
    match language {
        "de" => format!("{count} Tool-Aufrufe …"),
        _ => format!("{count} tool calls …"),
    }
}

impl Draft {
    fn new(started: Instant) -> Self {
        Self {
            status: String::new(),
            started,
        }
    }

    fn render(&self) -> String {
        let status = self.status.trim_end();
        if status.is_empty() {
            return String::new();
        }
        format!("{status} · {}s", self.started.elapsed().as_secs())
    }
}

/// Keep the status line's clock moving so a busy turn never looks frozen.
/// Cheap: no model call, and `edit_loop` drops a snapshot identical to what is
/// already shown.
async fn ticker_loop(draft: Arc<std::sync::Mutex<Draft>>, tx: mpsc::Sender<String>) {
    loop {
        tokio::time::sleep(DRAFT_TICK).await;
        let snap = {
            let d = draft.lock().unwrap_or_else(|e| e.into_inner());
            d.render()
        };
        if snap.is_empty() {
            continue;
        }
        if tx.send(snap).await.is_err() {
            return;
        }
    }
}

/// Every `summary_interval` seconds, summarise the tool calls collected since
/// the last tick with the utility model and push the result as a status line.
/// Silent while no new calls arrived.
// Same trade-off as run_turn: the shared handles stay explicit.
#[allow(clippy::too_many_arguments)]
async fn summary_loop(
    cfg: Config,
    request: String,
    pending: Arc<std::sync::Mutex<Vec<String>>>,
    notify: Arc<tokio::sync::Notify>,
    draft: Arc<std::sync::Mutex<Draft>>,
    utility_cost: Arc<std::sync::Mutex<f64>>,
    tx: mpsc::Sender<String>,
    enabled: bool,
) {
    if !enabled {
        return;
    }
    let provider = crate::agent::Provider::new(cfg.api, &cfg.api_key, &cfg.utility_model);
    let mut previous = String::new();
    let mut first = true;
    loop {
        // Wake as soon as a tool call arrives: a turn that makes no calls never
        // reaches the utility model at all. The wait below is the rate limit —
        // `summary_first` for the turn's first line, then `summary_interval` —
        // and calls that arrive meanwhile fold into the same line.
        notify.notified().await;
        let mut batch: Vec<String> = match pending.lock() {
            Ok(mut p) => std::mem::take(&mut *p),
            Err(_) => return,
        };
        if batch.is_empty() {
            continue;
        }
        let wait = if first {
            cfg.summary_first
        } else {
            cfg.summary_interval
        };
        first = false;
        tokio::time::sleep(Duration::from_secs(wait)).await;
        if let Ok(mut p) = pending.lock() {
            batch.append(&mut p);
        }
        let calls = batch
            .iter()
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        let prompt = format!(
            "User request:\n{}\n\nPrevious status: {}\n\nTool calls since then:\n{}",
            crate::log::snippet(&request, 400),
            if previous.is_empty() {
                "(none)"
            } else {
                &previous
            },
            calls
        );
        // The status line follows `THEGAN_LANGUAGE` (OS locale as fallback,
        // `en` as last resort). The example only appears when it matches the
        // target language, so it never nudges the model into the wrong one.
        let lang = crate::config::language_name(&cfg.language);
        let example = match cfg.language.as_str() {
            "de" => " Beispiel: 'Ich lese die Konfiguration und starte den Dienst neu.'",
            "en" => " Example: 'Reading the configuration and restarting the service.'",
            _ => "",
        };
        let msgs = vec![
            crate::agent::Message::system(&format!(
                "You write a short status line for a chat user while an agent works. \
Summarise the tool calls in clear, human language. \
Always answer in {lang}, even when tool names or commands are English. \
At most 120 characters, present tense, no commands, no paths unless needed, \
no markdown, no quotes. \
Output only the status line.{example}"
            )),
            crate::agent::Message::user(&prompt),
        ];
        let line = match tokio::time::timeout(
            Duration::from_secs(20),
            provider.complete(&msgs, &[]),
        )
        .await
        {
            Ok(Ok((m, usage))) => {
                if let (Ok(mut cost), Some(c)) = (utility_cost.lock(), usage.cost) {
                    *cost += c;
                }
                // Status lines are billed too; they get their own cost record
                // so `/cost` shows what the live status actually costs.
                crate::cost::append(
                    &cfg,
                    &crate::cost::Record::new(
                        "summary",
                        provider.label(),
                        &cfg.utility_model,
                        &usage,
                    ),
                );
                m.text_content().trim().replace('\n', " ")
            }
            _ => String::new(),
        };
        let line = if line.is_empty() {
            tool_calls_status(&cfg.language, batch.len())
        } else {
            crate::log::snippet(&line, 160)
        };
        previous = line.clone();
        let snap = {
            let mut d = draft.lock().unwrap_or_else(|e| e.into_inner());
            d.status = format!("⚙ {line}");
            d.render()
        };
        if tx.send(snap).await.is_err() {
            return;
        }
    }
}

/// Continuously edit the placeholder down to the latest snapshot, throttled.
async fn edit_loop(
    cfg: Config,
    client: reqwest::Client,
    chat_id: i64,
    msg_id: i64,
    mut rx: mpsc::Receiver<String>,
) {
    let interval = EDIT_INTERVAL;
    let mut last = Instant::now() - interval;
    let mut shown = String::new();
    while let Some(snapshot) = rx.recv().await {
        // Tool-status lines ("⚙ …") are shown immediately; streamed answer
        // text is throttled to about one edit per second.
        let is_status = snapshot.starts_with('⚙');
        if !is_status && (last.elapsed() < interval || snapshot == shown) {
            continue;
        }
        last = Instant::now();
        shown = snapshot.clone();
        let _ = edit_text(&client, &cfg, chat_id, msg_id, &snapshot).await;
    }
}

/// Replace the streamed placeholder with the final text, spilling any/// overflow into follow-up messages. `msg_id` is None when the placeholder
/// could not be sent; the answer then goes out as a fresh message.
async fn finalize(
    client: &reqwest::Client,
    cfg: &Config,
    chat_id: i64,
    msg_id: Option<i64>,
    reply: &str,
) -> Result<(), String> {
    let text = if reply.trim().is_empty() {
        "(no output)".to_string()
    } else {
        reply.to_string()
    };
    let parts = crate::tgmd::chunk_md(&text, MD_CHUNK);
    // Formatted edit; on a parse error fall back to plain text. If the edit
    // fails for any other reason, send the answer as a fresh message — a
    // transient API failure must never lose it. "not modified" is harmless.
    let mut delivered = false;
    if let Some(id) = msg_id {
        let html = crate::tgmd::to_html(&parts[0]);
        match edit_html(client, cfg, chat_id, id, &html).await {
            Ok(()) => delivered = true,
            Err(e) if e.contains("parse entities") || e.contains("too long") => {
                delivered = edit_text(client, cfg, chat_id, id, &chunk(&parts[0], MAX_LEN)[0])
                    .await
                    .is_ok();
            }
            Err(e) if e.contains("not modified") => delivered = true,
            Err(e) => crate::error!("final edit failed: {e}"),
        }
    }
    if !delivered {
        send_rich(client, cfg, chat_id, &parts[0]).await?;
    }
    for part in &parts[1..] {
        send_rich(client, cfg, chat_id, part).await?;
    }
    Ok(())
}

/// POST a Bot API call, retrying once on 429 (honoring `retry_after`) or a
/// transient network/5xx failure. Without this, a rate-limited placeholder
/// send silently dropped the user message (the offset is already committed).
async fn tg_post(
    client: &reqwest::Client,
    url: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    const ATTEMPTS: usize = 3;
    let method = url.rsplit('/').next().unwrap_or("request");
    let chat = body.get("chat_id").and_then(|v| v.as_i64());
    let mut last_err = String::new();
    let mut made = 0;
    for attempt in 1..=ATTEMPTS {
        made = attempt;
        match client.post(url).json(body).send().await {
            Ok(r) => {
                let status = r.status();
                // Read the body first: a proxy/Telegram 5xx is often HTML, and
                // parsing it as JSON before looking at the status turned a
                // retryable failure into a silent message loss.
                let text = r.text().await.unwrap_or_default();
                let value: Option<serde_json::Value> = serde_json::from_str(&text).ok();
                if status.is_success() {
                    if let Some(v) = value {
                        return Ok(v);
                    }
                    last_err = format!("{status}: invalid JSON response");
                } else {
                    let detail = value
                        .as_ref()
                        .and_then(|v| v["description"].as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            let snippet = crate::log::snippet(&text, 120);
                            if snippet.is_empty() {
                                "no response body".to_string()
                            } else {
                                snippet
                            }
                        });
                    last_err = format!("{status}: {detail}");
                }
                let retryable =
                    status.is_success() || status.as_u16() == 429 || status.is_server_error();
                if attempt < ATTEMPTS && retryable {
                    let wait = value
                        .as_ref()
                        .and_then(|v| v["parameters"]["retry_after"].as_u64())
                        .unwrap_or(attempt as u64)
                        .clamp(1, 30);
                    crate::info!(
                        "telegram {method}: {last_err}; retry {attempt}/{ATTEMPTS} in {wait}s"
                    );
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    continue;
                }
            }
            Err(e) => {
                // reqwest includes the request URL in its error text, and the
                // Telegram URL carries the bot token. Keep it out of the journal.
                last_err = tg_err(&e, url);
                if attempt < ATTEMPTS {
                    let wait = attempt as u64;
                    crate::info!(
                        "telegram {method}: {last_err}; retry {attempt}/{ATTEMPTS} in {wait}s"
                    );
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    continue;
                }
            }
        }
        break;
    }
    if let Some(chat) = chat {
        crate::error!(
            "telegram {method} for chat {chat} failed after {made} attempt(s): {last_err}"
        );
    } else {
        crate::error!("telegram {method} failed after {made} attempt(s): {last_err}");
    }
    Err(last_err)
}

/// Read timeout for one upload. The normal API client's 30 s is far too short
/// for a 20 MB file on a home uplink, while an upload that never finishes must
/// still die; the turn watchdog (`THEGAN_TURN_TIMEOUT`) stays the outer bound.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(240);

/// Bot API method that renders this kind of file.
fn upload_method(kind: crate::config::FileKind) -> &'static str {
    match kind {
        crate::config::FileKind::Document => "sendDocument",
        crate::config::FileKind::Photo => "sendPhoto",
    }
}

/// Client for uploads: same shape as [`api_client`], longer timeout.
fn upload_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(UPLOAD_TIMEOUT)
        .connect_timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// MIME type for an outgoing file, from its extension.
///
/// Telegram accepts a document of any type, but the type decides how it is
/// shown: without `image/*` a photo arrives as a file, and a named PDF or ZIP
/// gets the right client icon. `None` lets the API guess (it falls back to
/// `application/octet-stream`), which is fine for everything unknown.
fn mime_for_send(path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" => "audio/ogg",
        "m4a" => "audio/mp4",
        "mp4" => "video/mp4",
        _ => return None,
    })
}

/// The file name to send, never empty and never a path.
fn send_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "file".to_string())
}

/// Read the file to upload, enforcing the size cap.
///
/// The read runs on the blocking pool: it is plain `std::fs`, and the async
/// workers must not stall while a multi-megabyte file comes off disk. The cap
/// is checked before the read, so an absurd path (a core dump, a disk image)
/// is rejected instead of being loaded into memory first.
async fn read_for_send(cfg: &Config, path: &str) -> Result<Vec<u8>, String> {
    let limit = cfg.max_send_bytes;
    let path = path.to_string();
    tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let meta = std::fs::metadata(&path).map_err(|e| format!("{path}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{path} is not a regular file"));
        }
        if limit > 0 && meta.len() > limit {
            return Err(format!(
                "{path} is {} bytes; the send limit is {} bytes (THEGAN_MAX_SEND_MB)",
                meta.len(),
                limit
            ));
        }
        std::fs::read(&path).map_err(|e| format!("{path}: {e}"))
    })
    .await
    .map_err(|e| format!("read task: {e}"))?
}

/// Upload a local file into the chat as a document or a photo.
///
/// Hand-rolled against the Bot API: `sendDocument`/`sendPhoto` need
/// `multipart/form-data`, which reqwest's `multipart` feature provides without
/// a second HTTP stack. The file is read once and its bytes are cloned per
/// attempt (`Part` owns them), so a retry after a 5xx costs a copy of the
/// buffer rather than a second read from disk.
pub async fn send_file(
    cfg: &Config,
    path: &str,
    caption: &str,
    kind: crate::config::FileKind,
) -> Result<(i64, String), String> {
    let url = format!("{}/{}", base(cfg), upload_method(kind));
    send_file_with(&upload_client(), cfg, &url, path, caption, kind).await
}

/// The upload itself, against an explicit client and URL. Split out so the
/// tests can point it at a local socket instead of Telegram (the URL is built
/// from `THEGAN_API_BASE`, which is process-wide and racy under `cargo test`).
async fn send_file_with(
    client: &reqwest::Client,
    cfg: &Config,
    url: &str,
    path: &str,
    caption: &str,
    kind: crate::config::FileKind,
) -> Result<(i64, String), String> {
    const ATTEMPTS: usize = 3;
    let chat_id = cfg
        .send_chat
        .ok_or("no chat to send to (set THEGAN_CHAT or THEGAN_SEND_CHAT)")?;
    let name = send_name(path);
    let bytes = read_for_send(cfg, path).await?;
    let mime = mime_for_send(path);
    let field = match kind {
        crate::config::FileKind::Document => "document",
        crate::config::FileKind::Photo => "photo",
    };
    let mut last_err = String::new();
    for attempt in 1..=ATTEMPTS {
        let mut part = reqwest::multipart::Part::stream(reqwest::Body::from(bytes.clone()))
            .file_name(name.clone());
        if let Some(mime) = mime {
            part = part
                .mime_str(mime)
                .map_err(|e| format!("mime {mime}: {e}"))?;
        }
        let mut form = reqwest::multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .part(field, part);
        if !caption.is_empty() {
            form = form.text("caption", caption.to_string());
        }
        let (retryable, delay) = match client.post(url).multipart(form).send().await {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                let value: Option<serde_json::Value> = serde_json::from_str(&text).ok();
                if status.is_success() {
                    if let Some(mid) = value
                        .as_ref()
                        .filter(|v| v["ok"].as_bool() == Some(true))
                        .and_then(|v| v["result"]["message_id"].as_i64())
                    {
                        crate::info!(
                            "→ chat {chat_id}: sent {name} ({}, {} bytes, message {mid})",
                            kind.label(),
                            bytes.len()
                        );
                        return Ok((mid, name));
                    }
                    // A 200 with an unparsable or unexpected body is a proxy
                    // in the way, not a rejection: retry, like `tg_post`.
                    last_err = format!(
                        "{status}: invalid response {}",
                        crate::log::snippet(&text, 120)
                    );
                    (true, attempt as u64)
                } else {
                    let detail = value
                        .as_ref()
                        .and_then(|v| v["description"].as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| crate::log::snippet(&text, 120));
                    last_err = format!("{status}: {detail}");
                    let retry_after = value
                        .as_ref()
                        .and_then(|v| v["parameters"]["retry_after"].as_u64())
                        .unwrap_or(attempt as u64)
                        .clamp(1, 30);
                    (
                        status.as_u16() == 429 || status.is_server_error(),
                        retry_after,
                    )
                }
            }
            Err(e) => {
                // The URL carries the bot token; keep it out of the journal.
                last_err = tg_err(&e, url);
                (true, attempt as u64)
            }
        };
        if attempt < ATTEMPTS && retryable {
            crate::info!(
                "telegram upload {name}: {last_err}; retry {attempt}/{ATTEMPTS} in {delay}s"
            );
            tokio::time::sleep(Duration::from_secs(delay)).await;
            continue;
        }
        break;
    }
    crate::error!(
        "telegram upload {name} for chat {chat_id} failed after {ATTEMPTS} attempt(s): {last_err}"
    );
    Err(format!("could not send {name}: {last_err}"))
}

/// The Telegram channel as seen by the `send_file` tool.
///
/// The tool itself knows nothing about Telegram: it takes the trait object the
/// service installed and hands over a path. That keeps the CLI honest — it has
/// no chat, so it never advertises the tool — and keeps one implementation of
/// the upload in one place.
pub struct TelegramSender {
    cfg: Config,
}

impl TelegramSender {
    pub fn new(cfg: &Config) -> Self {
        TelegramSender { cfg: cfg.clone() }
    }
}

impl crate::config::Sender for TelegramSender {
    fn send_file(
        &self,
        path: &str,
        caption: &str,
        kind: crate::config::FileKind,
    ) -> Result<(i64, String), String> {
        let cfg = self.cfg.clone();
        let path = path.to_string();
        let caption = caption.to_string();
        // The tool loop is synchronous and sits inside the service's own
        // runtime, where a nested `block_on` would panic; the upload therefore
        // runs on its own thread with its own runtime — the same route the web
        // and MCP tools take.
        crate::tools::web::run_http(
            move || async move { send_file(&cfg, &path, &caption, kind).await },
        )
    }
}

/// Send a message, splitting anything longer than Telegram's limit into
/// several messages instead of losing it to "message is too long". Command
/// replies (`/memory`, `/cost`, `/jobs`, `/status`) and notices go through
/// here, so none of them can silently disappear on length.
async fn send_message_id(
    client: &reqwest::Client,
    cfg: &Config,
    chat_id: i64,
    text: &str,
) -> Result<i64, String> {
    let parts = split_for_send(text);
    let mut first = None;
    for part in &parts {
        let id = send_plain(client, cfg, chat_id, part).await?;
        first.get_or_insert(id);
    }
    first.ok_or_else(|| "empty message".to_string())
}

/// Split a command reply or notice into Telegram-sized pieces. Markdown is
/// preferred (so `code` and links survive) and the result is never empty for
/// non-empty input; plain text is the fallback when a reply is one long line
/// without a safe break.
fn split_for_send(text: &str) -> Vec<String> {
    let md = crate::tgmd::chunk_md(text, MAX_LEN);
    if md.iter().all(|p| p.chars().count() <= MAX_LEN) {
        return md;
    }
    chunk(text, MAX_LEN)
}

/// One `sendMessage` call, no splitting — used by [`send_message_id`] for
/// every chunk it produces.
async fn send_plain(
    client: &reqwest::Client,
    cfg: &Config,
    chat_id: i64,
    text: &str,
) -> Result<i64, String> {
    let url = format!("{}/sendMessage", base(cfg));
    let value = tg_post(client, &url, &json!({ "chat_id": chat_id, "text": text })).await?;
    value["result"]["message_id"]
        .as_i64()
        .ok_or_else(|| format!("unexpected reply: {value}"))
}

/// Send Markdown as Telegram HTML, falling back to plain text if rejected.
async fn send_rich(
    client: &reqwest::Client,
    cfg: &Config,
    chat_id: i64,
    md: &str,
) -> Result<i64, String> {
    let url = format!("{}/sendMessage", base(cfg));
    let body =
        json!({ "chat_id": chat_id, "text": crate::tgmd::to_html(md), "parse_mode": "HTML" });
    match tg_post(client, &url, &body).await {
        Ok(value) => value["result"]["message_id"]
            .as_i64()
            .ok_or_else(|| format!("unexpected reply: {value}")),
        Err(e)
            if e.contains("parse entities")
                || e.contains("too long")
                || e.contains("can't parse") =>
        {
            crate::info!("HTML send rejected, falling back to plain: {e}");
            // Send every chunk — keeping only the first 4000 chars would
            // silently drop the rest of an over-long part.
            let mut first = None;
            for part in chunk(md, MAX_LEN) {
                let id = send_plain(client, cfg, chat_id, &part).await?;
                first.get_or_insert(id);
            }
            first.ok_or_else(|| "empty message".to_string())
        }
        Err(e) => Err(e),
    }
}

async fn edit_html(
    client: &reqwest::Client,
    cfg: &Config,
    chat_id: i64,
    msg_id: i64,
    html: &str,
) -> Result<(), String> {
    let url = format!("{}/editMessageText", base(cfg));
    let body =
        json!({ "chat_id": chat_id, "message_id": msg_id, "text": html, "parse_mode": "HTML" });
    tg_post(client, &url, &body).await.map(|_| ())
}

async fn edit_text(
    client: &reqwest::Client,
    cfg: &Config,
    chat_id: i64,
    msg_id: i64,
    text: &str,
) -> Result<(), String> {
    let url = format!("{}/editMessageText", base(cfg));
    let body = json!({ "chat_id": chat_id, "message_id": msg_id, "text": text });
    tg_post(client, &url, &body).await.map(|_| ())
}

/// Split text into chunks of at most `n` characters (Telegram caps at 4096).
fn chunk(text: &str, n: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        if count >= n {
            parts.push(std::mem::take(&mut current));
            count = 0;
        }
        current.push(ch);
        count += 1;
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A long command reply must reach Telegram in several messages: the old
    /// `sendMessage` path sent it whole and Telegram rejected it with
    /// "message is too long", losing the reply entirely.
    #[test]
    fn long_replies_are_split_for_send() {
        let long = "x".repeat(MAX_LEN * 3 + 17);
        let parts = split_for_send(&long);
        assert!(parts.len() >= 4, "got {} part(s)", parts.len());
        assert!(
            parts.iter().all(|p| p.chars().count() <= MAX_LEN),
            "a part exceeds the limit"
        );
        assert_eq!(parts.concat().matches('x').count(), long.len());

        // Normal replies stay a single message.
        assert_eq!(split_for_send("kurz und gut").len(), 1);

        // Markdown survives: a fenced block is closed and reopened across the
        // split instead of being cut in the middle.
        let fence = format!("text\n```\n{}\n```\n", "y".repeat(MAX_LEN * 2));
        let parts = split_for_send(&fence);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.chars().count() <= MAX_LEN));
    }

    #[test]
    fn draft_render_is_status_plus_clock() {
        let mut d = Draft::new(Instant::now());
        assert_eq!(d.render(), "");
        d.status = "⚙ Ich lese die Konfiguration.".into();
        let r = d.render();
        assert!(r.starts_with("⚙ Ich lese die Konfiguration. · "), "{r}");
        assert!(r.ends_with('s'), "{r}");
    }

    #[test]
    fn boot_notice_time_ago_is_coarse_but_readable() {
        assert_eq!(fmt_ago(0), "0s");
        assert_eq!(fmt_ago(90), "90s");
        assert_eq!(fmt_ago(91), "2 min");
        assert_eq!(fmt_ago(5399), "90 min");
        assert_eq!(fmt_ago(5400), "2 h");
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0xff, 0xfe, 0xfd]), "//79");
    }

    fn msg(v: serde_json::Value) -> TgMessage {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn photo_picks_the_largest_rendition() {
        let m = msg(serde_json::json!({
            "chat": { "id": 1 },
            "photo": [
                { "file_id": "small", "file_size": 100 },
                { "file_id": "big", "file_size": 900 }
            ]
        }));
        let media = m.media().unwrap();
        assert_eq!(media.file_id, "big");
        assert!(media.kind == MediaKind::Image);
        assert_eq!(media.mime.as_deref(), Some("image/jpeg"));
    }

    #[test]
    fn image_document_is_inline_able() {
        let m = msg(serde_json::json!({
            "chat": { "id": 1 },
            "document": {
                "file_id": "d", "file_name": "scan.png",
                "mime_type": "image/png", "file_size": 42
            }
        }));
        let media = m.media().unwrap();
        assert!(media.kind == MediaKind::Image);
        assert_eq!(media.name.as_deref(), Some("scan.png"));
    }

    #[test]
    fn pdf_document_is_a_plain_file() {
        let m = msg(serde_json::json!({
            "chat": { "id": 1 },
            "caption": "Rechnung",
            "document": {
                "file_id": "d", "file_name": "rechnung.pdf",
                "mime_type": "application/pdf", "file_size": 10
            }
        }));
        assert!(m.media().unwrap().kind == MediaKind::File);
        assert_eq!(m.caption.as_deref(), Some("Rechnung"));
    }

    #[test]
    fn text_only_message_has_no_media() {
        let m = msg(serde_json::json!({ "chat": { "id": 1 }, "text": "hi" }));
        assert!(m.media().is_none());
    }

    #[test]
    fn extension_prefers_the_reported_suffix_then_mime() {
        assert_eq!(extension_for("photos/file_1.jpg", &None), "jpg");
        assert_eq!(
            extension_for("file", &Some("application/pdf".into())),
            "pdf"
        );
        assert_eq!(extension_for("file", &None), "bin");
    }

    #[test]
    fn sanitize_strips_paths_and_odd_chars() {
        assert_eq!(sanitize("../../etc/passwd"), "passwd");
        assert_eq!(sanitize("my file (1).pdf"), "my_file__1_.pdf");
        assert_eq!(sanitize(""), "file");
    }

    fn test_config(upload_dir: std::path::PathBuf) -> Config {
        Config {
            telegram_token: "TEST".into(),
            api: crate::agent::Api::OpenRouter,
            api_key: "k".into(),
            model: "m".into(),
            models: vec!["m".into()],
            persist_model: true,
            allowed_chat: None,
            system_prompt: String::new(),
            language: "en".into(),
            max_turns: 1,
            context_window: None,
            compact_at_set: false,
            compact_threshold: 1000,
            utility_model: String::new(),
            summary_interval: 15,
            summary_first: 10,
            upload_dir,
            vision: true,
            max_upload_bytes: 1024 * 1024,
            send_chat: Some(1),
            max_send_bytes: 1024 * 1024,
            // Off: tests must not try to reach Telegram on startup.
            boot_notice: false,
            daily_budget: None,
            cost_max_lines: 1000,
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
            // Off: no job-directory watcher in tests.
            job_notify: false,
            memory: crate::config::MemoryConfig {
                enabled: false,
                log_enabled: false,
                dir: std::env::temp_dir().join("thegan-test-mem"),
                core_max_bytes: 0,
                inject_bytes: 0,
                log_max_lines: 0,
                distill_on_new: false,
                distill_on_shutdown: false,
                curate_auto: false,
            },
        }
    }

    /// A throwaway server that records one upload and answers with a message.
    /// Reads until the whole request is in (Content-Length), so the multipart
    /// body — file bytes included — is actually there to be checked.
    fn spawn_upload_mock(
        fail_first: bool,
    ) -> (String, Arc<StdMutex<String>>, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(StdMutex::new(String::new()));
        let seen_srv = seen.clone();
        let handle = std::thread::spawn(move || {
            let mut sorted = false;
            for stream in listener.incoming() {
                let mut stream = match stream {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let mut raw: Vec<u8> = Vec::new();
                let mut buf = [0u8; 4096];
                let mut want = usize::MAX;
                loop {
                    let n = match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    raw.extend_from_slice(&buf[..n]);
                    if want == usize::MAX {
                        if let Some(head) = find_header_end(&raw) {
                            let head_text = String::from_utf8_lossy(&raw[..head]).to_lowercase();
                            let len = head_text
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            want = head + 4 + len;
                        }
                    }
                    if raw.len() >= want {
                        break;
                    }
                }
                seen_srv
                    .lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&raw));
                let (status, body) = if fail_first && !sorted {
                    sorted = true;
                    (
                        "500 Internal Server Error",
                        r#"{"ok":false,"description":"boom"}"#.to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"ok":true,"result":{"message_id":77}}"#.to_string(),
                    )
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
        });
        (base, seen, handle)
    }

    /// Offset just past the `\r\n\r\n` that ends the request headers.
    fn find_header_end(raw: &[u8]) -> Option<usize> {
        raw.windows(4).position(|w| w == b"\r\n\r\n")
    }

    #[tokio::test]
    async fn uploads_a_document_as_multipart() {
        let (base, seen, _srv) = spawn_upload_mock(false);
        let dir = std::env::temp_dir().join(format!("thegan-send-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bericht.txt");
        std::fs::write(&file, b"hallo welt").unwrap();

        let cfg = test_config(dir.clone());
        let url = format!("{base}/sendDocument");
        let (id, name) = send_file_with(
            &api_client(),
            &cfg,
            &url,
            file.to_str().unwrap(),
            "ein Text",
            crate::config::FileKind::Document,
        )
        .await
        .expect("upload");
        assert_eq!(id, 77);
        assert_eq!(name, "bericht.txt");

        let req = seen.lock().unwrap().clone();
        // The multipart body carries the field name, the file name and the
        // bytes; the caption travels as a text field.
        assert!(req.contains("name=\"document\""), "{req}");
        assert!(req.contains("filename=\"bericht.txt\""), "{req}");
        assert!(req.contains("hallo welt"), "{req}");
        assert!(req.contains("name=\"caption\""), "{req}");
        assert!(req.contains("name=\"chat_id\""), "{req}");
        assert!(req.starts_with("POST /sendDocument"), "{req}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn upload_retries_a_500_and_keeps_the_bytes() {
        let (base, seen, _srv) = spawn_upload_mock(true);
        let dir = std::env::temp_dir().join(format!("thegan-send2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("x.bin");
        std::fs::write(&file, b"payload-1234").unwrap();

        let cfg = test_config(dir.clone());
        let url = format!("{base}/sendDocument");
        let (id, _) = send_file_with(
            &api_client(),
            &cfg,
            &url,
            file.to_str().unwrap(),
            "",
            crate::config::FileKind::Document,
        )
        .await
        .expect("retry should succeed");
        assert_eq!(id, 77);
        let req = seen.lock().unwrap().clone();
        // Two attempts, and the second one still carries the file.
        assert_eq!(req.matches("POST /sendDocument").count(), 2, "{req}");
        assert_eq!(req.matches("payload-1234").count(), 2, "{req}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn photo_uses_sendphoto_and_the_right_mime() {
        let (base, seen, _srv) = spawn_upload_mock(false);
        let dir = std::env::temp_dir().join(format!("thegan-send3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bild.png");
        std::fs::write(&file, vec![0x89u8, b'P', b'N', b'G']).unwrap();
        let cfg = test_config(dir.clone());
        let url = format!("{base}/sendPhoto");
        send_file_with(
            &api_client(),
            &cfg,
            &url,
            file.to_str().unwrap(),
            "",
            crate::config::FileKind::Photo,
        )
        .await
        .expect("upload");
        let req = seen.lock().unwrap().clone();
        assert!(req.starts_with("POST /sendPhoto"), "{req}");
        assert!(req.contains("name=\"photo\""), "{req}");
        assert!(req.contains("image/png"), "{req}");
        assert!(req.contains("filename=\"bild.png\""), "{req}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_oversize_file_is_refused_before_it_is_read() {
        let dir = std::env::temp_dir().join(format!("thegan-send4-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("big.bin");
        std::fs::write(&file, vec![0u8; 2048]).unwrap();
        let mut cfg = test_config(dir.clone());
        cfg.max_send_bytes = 1024;
        let err = read_for_send(&cfg, file.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(err.contains("send limit"), "{err}");
        // Directories are not uploadable either.
        let err = read_for_send(&cfg, dir.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(err.contains("regular file"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The live round trip against the real Bot API needs a token and a chat
    /// and is therefore ignored, exactly like the other network tests in this
    /// repo (see `tools/web.rs`). Run it explicitly after a change to the
    /// upload path:
    ///   cargo test -- --ignored live_send_file_round_trip
    /// The chat that receives the test file is the real one — that is the
    /// point of the test, so run it when an unexpected message is acceptable.
    #[tokio::test]
    #[ignore]
    async fn live_send_file_round_trip() {
        let _ = crate::config::load_env_file();
        let Ok(token) = std::env::var("TELEGRAM_TOKEN") else {
            eprintln!("skipped: TELEGRAM_TOKEN is not set");
            return;
        };
        let chat: i64 = std::env::var("THEGAN_CHAT")
            .expect("THEGAN_CHAT")
            .trim()
            .parse()
            .expect("chat id");
        let dir = std::env::temp_dir().join("thegan-live-send");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegan-send-test.png");
        // A 2x2 PNG (green), written byte by byte so the test needs no encoder.
        std::fs::write(&path, PNG_2X2).unwrap();

        let mut cfg = test_config(dir.clone());
        cfg.telegram_token = token;
        cfg.send_chat = Some(chat);
        let (id, name) = send_file(
            &cfg,
            path.to_str().unwrap(),
            "Thegan send_file live test",
            crate::config::FileKind::Photo,
        )
        .await
        .expect("live photo upload");
        assert!(id > 0, "no message id");
        assert_eq!(name, "thegan-send-test.png");

        // The same bytes as a document go through the other Bot API method.
        let (doc_id, _) = send_file(
            &cfg,
            path.to_str().unwrap(),
            "Thegan send_file live test (document)",
            crate::config::FileKind::Document,
        )
        .await
        .expect("live document upload");
        assert!(doc_id > 0);
        crate::info!("live send_file ok: photo message {id}, document message {doc_id}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A 2x2 RGB PNG. Keeping the bytes in the test avoids an encoder
    /// dependency, and Telegram validates the type anyway — a file that is not
    /// really a PNG would be rejected by `sendPhoto` and the test would notice.
    const PNG_2X2: [u8; 72] = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x02, 0x00, 0x00, 0x00, 0xfd,
        0xd4, 0x9a, 0x73, 0x00, 0x00, 0x00, 0x0f, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x60,
        0x38, 0xc1, 0x00, 0x42, 0x10, 0x0a, 0x00, 0x15, 0xee, 0x03, 0x21, 0x11, 0xc9, 0xab, 0x9b,
        0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn mime_and_name_come_from_the_path() {
        assert_eq!(mime_for_send("/tmp/a.PNG"), Some("image/png"));
        assert_eq!(mime_for_send("/tmp/a.pdf"), Some("application/pdf"));
        assert_eq!(mime_for_send("/tmp/a.unknown"), None);
        assert_eq!(mime_for_send("/tmp/noext"), None);
        assert_eq!(send_name("/tmp/some dir/x y.txt"), "x y.txt");
        assert_eq!(send_name("/"), "file");
    }

    /// A throwaway HTTP server: `getFile` returns a fixed path, everything else
    /// is served as the file body. One request per connection.
    fn spawn_mock(file_body: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = match stream {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                let (ctype, body): (&str, Vec<u8>) = if path.contains("/getFile") {
                    (
                        "application/json",
                        br#"{"ok":true,"result":{"file_path":"docs/x.png","file_unique_id":"uniq"}}"#
                            .to_vec(),
                    )
                } else {
                    ("application/octet-stream", file_body.clone())
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        (base, handle)
    }

    /// A proxy/Telegram 5xx can be HTML, not JSON. The status must drive the
    /// retry decision; parsing the body first used to drop the message.
    #[tokio::test]
    async fn tg_post_retries_non_json_502() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let mut stream = match stream {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let first = hits_srv.fetch_add(1, Ordering::SeqCst) == 0;
                let (status, ctype, body) = if first {
                    ("502 Bad Gateway", "text/html", "<html>bad gateway</html>")
                } else {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"ok":true,"result":{"message_id":1}}"#,
                    )
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
            }
        });
        let client = api_client();
        let url = format!("{base}/sendMessage");
        let res = tg_post(&client, &url, &json!({"chat_id": 7, "text": "hi"})).await;
        assert!(res.is_ok(), "expected retry to succeed, got {res:?}");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn downloads_a_photo_and_inlines_it() {
        let bytes = vec![1u8, 2, 3, 4];
        let (base, _server) = spawn_mock(bytes.clone());

        let dir = std::env::temp_dir().join(format!("thegan-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = test_config(dir.clone());
        let client = api_client();
        let m = msg(serde_json::json!({
            "chat": { "id": 1 },
            "caption": "schau mal",
            "photo": [ { "file_id": "p1", "file_size": 4 } ]
        }));

        let user = user_message(&client, &cfg, &base, &m)
            .await
            .unwrap()
            .unwrap();

        let content = user.content.expect("content");
        assert!(content.has_images(), "image should be inlined");
        let text = content.text();
        assert!(text.contains("schau mal"));
        assert!(text.contains("Attachment saved"));
        match &content {
            crate::agent::Content::Parts(parts) => {
                let img = parts
                    .iter()
                    .find_map(|p| match p {
                        Part::Image { mime, data } => Some((mime, data)),
                        _ => None,
                    })
                    .expect("image part");
                assert_eq!(img.0, "image/jpeg");
                assert_eq!(*img.1, base64_encode(&bytes));
            }
            _ => panic!("expected structured content"),
        }
        // The file landed on disk with its bytes intact.
        let saved: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(saved.len(), 1);
        assert_eq!(std::fs::read(&saved[0]).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The startup calls (`setMyCommands`, `getMe`) logged reqwest's raw
    /// error, whose text repeats the URL and with it the bot token.
    #[tokio::test]
    async fn failed_startup_calls_never_show_the_bot_token() {
        // A port nobody listens on: the connect fails before any HTTP happens.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let bot = format!("http://127.0.0.1:{port}/botSECRET-BOT-TOKEN");
        let errors = [
            post_commands(&api_client(), &format!("{bot}/setMyCommands"))
                .await
                .unwrap_err(),
            fetch_username(&api_client(), &format!("{bot}/getMe"))
                .await
                .unwrap_err(),
        ];
        for err in errors {
            assert!(!err.contains("SECRET-BOT-TOKEN"), "token leaked: {err}");
            assert!(err.contains("<telegram>"), "URL not scrubbed: {err}");
        }
    }

    /// The bot token sits in the URL, and `reqwest`'s error text repeats that
    /// URL. An attachment that cannot be fetched must not put the token into
    /// the journal or into the chat reply that reports the failure.
    #[tokio::test]
    async fn a_failed_download_never_shows_the_bot_token() {
        // A port nobody listens on: the connect fails before any HTTP happens.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = std::env::temp_dir().join(format!("thegan-redact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = test_config(dir.clone());
        cfg.telegram_token = "123456:SECRET-BOT-TOKEN".into();
        let base = format!("http://127.0.0.1:{port}");
        let media = MediaRef {
            file_id: "f1".into(),
            name: None,
            mime: None,
            size: 1,
            kind: MediaKind::File,
        };

        // Premise: the raw reqwest error really does carry the URL.
        let url = format!("{base}/bot{}/getFile", cfg.telegram_token);
        let raw = api_client()
            .post(&url)
            .send()
            .await
            .unwrap_err()
            .to_string();
        assert!(raw.contains(&cfg.telegram_token), "no URL in {raw}");

        let err = download_attachment(&api_client(), &cfg, &base, &media)
            .await
            .unwrap_err();
        assert!(!err.contains("SECRET-BOT-TOKEN"), "token leaked: {err}");
        assert!(err.contains("<telegram>"), "URL not scrubbed: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn vision_off_keeps_only_the_saved_path() {
        let (base, _server) = spawn_mock(vec![9u8, 8, 7]);

        let dir = std::env::temp_dir().join(format!("thegan-test-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = test_config(dir.clone());
        cfg.vision = false;
        let client = api_client();
        let m = msg(serde_json::json!({
            "chat": { "id": 1 },
            "document": {
                "file_id": "d", "file_name": "scan.png",
                "mime_type": "image/png", "file_size": 3
            }
        }));

        let user = user_message(&client, &cfg, &base, &m)
            .await
            .unwrap()
            .unwrap();
        let content = user.content.expect("content");
        assert!(!content.has_images());
        assert!(content.text().contains("Attachment saved"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_commands_are_instant() {
        let cfg = test_config(std::env::temp_dir());
        let pool: Option<Arc<crate::tools::mcp::Pool>> = None;
        assert!(matches!(
            instant_report(&Command::Cost(None), &cfg, &pool),
            Some(InstantReport::Reply(_))
        ));
        assert!(matches!(
            instant_report(&Command::Mcp, &cfg, &pool),
            Some(InstantReport::Reply(_))
        ));
        assert!(matches!(
            instant_report(&Command::Jobs { all: true }, &cfg, &pool),
            Some(InstantReport::Jobs { all: true })
        ));
        assert!(instant_report(&Command::Compact, &cfg, &pool).is_none());
        assert!(instant_report(&Command::New { forget: false }, &cfg, &pool).is_none());
    }

    #[test]
    fn memory_policy_only_marks_log_writers() {
        for command in [
            Command::Help,
            Command::Model(None),
            Command::New { forget: false },
            Command::Compact,
            Command::Jobs { all: false },
            Command::Mcp,
            Command::Memory,
        ] {
            let spec = crate::commands::spec_of(&command).unwrap();
            assert!(!spec.needs.memory, "{} must stay usable", spec.name);
        }
        for command in [
            Command::Remember("x".into()),
            Command::Forget("x".into()),
            Command::Promote("x".into()),
        ] {
            let spec = crate::commands::spec_of(&command).unwrap();
            assert!(spec.needs.memory, "{} writes the log", spec.name);
        }
    }

    #[test]
    fn fallback_status_is_not_hardcoded_german() {
        assert_eq!(working_status("de"), "⚙ Arbeitet …");
        assert_eq!(working_status("en"), "⚙ Working …");
        assert_eq!(tool_calls_status("de", 2), "2 Tool-Aufrufe …");
        assert_eq!(tool_calls_status("en", 2), "2 tool calls …");
        assert_eq!(tool_calls_status("fr", 2), "2 tool calls …");
    }

    /// The final reply falls back to plain text for its first Markdown chunk
    /// only, so a chunk must never be longer than one Telegram message.
    #[test]
    fn markdown_chunks_never_exceed_the_message_limit() {
        let long_line = "x".repeat(20_000);
        let inputs = [
            long_line.clone(),
            format!("```\n{long_line}\n```"),
            format!(
                "text\n```rust\n{}\n```\n{long_line}",
                "let a = 1;\n".repeat(900)
            ),
            "ä".repeat(9_999),
        ];
        for text in &inputs {
            for part in crate::tgmd::chunk_md(text, MD_CHUNK) {
                assert!(
                    part.chars().count() <= MAX_LEN,
                    "part of {} chars",
                    part.chars().count()
                );
            }
        }
    }
}

#[cfg(test)]
mod notice_tests {
    use super::*;

    #[test]
    fn notices_use_real_newlines() {
        let footer = "openrouter openai/gpt-5.6-luna t580 | 0 in / 0 out | n/a";
        let d = distill_notice(0, footer);
        assert!(!d.contains('\\'), "literal backslash in notice: {d}");
        assert_eq!(d.lines().count(), 2);
        assert!(d.starts_with("Memory distilling finished: 0 fact(s) added."));
        assert!(d.ends_with(footer));

        let c = curate_notice("3 entries folded", footer);
        assert!(!c.contains('\\'), "literal backslash in notice: {c}");
        assert_eq!(c.lines().count(), 2);
    }

    fn job(name: &str, outcome: &str) -> crate::tools::spawn::FinishedJob {
        crate::tools::spawn::FinishedJob {
            name: name.into(),
            outcome: outcome.into(),
        }
    }

    #[test]
    fn single_job_notice_keeps_its_phrasing() {
        let text = job_notice(&[job("build", "exit 0")]);
        assert_eq!(
            text,
            "\u{2699}\u{fe0f} spawned job build just finished (exit 0). Have a look."
        );
        assert!(is_job_notice(&text));
    }

    #[test]
    fn several_jobs_share_one_notice_and_merge_across_ticks() {
        let first = job_notice(&[job("build", "exit 0")]);
        let merged = job_notice_append(&first, &[job("download", "exit 1")]);
        assert_eq!(
            merged,
            "\u{2699}\u{fe0f} spawned jobs just finished:\n- build: exit 0\n- download: exit 1\nHave a look."
        );
        assert!(is_job_notice(&merged));
        // A third batch appends to the same notice instead of adding a turn.
        let again = job_notice_append(&merged, &[job("tests", "exit 0")]);
        assert_eq!(again.matches("spawned jobs just finished:").count(), 1);
        assert!(again.contains("- tests: exit 0"));
        assert!(again.ends_with("Have a look."));
    }

    /// A slash command queues like any other message, so a queued `/compact`
    /// must still be a `/compact` when it runs — not a prompt for the model.
    /// The dispatch is one table call, and this pins the recognition half.
    #[test]
    fn queued_commands_are_recognised_as_commands() {
        use crate::commands::{parse, Surface};
        assert!(matches!(parse("/compact", Surface::Telegram), Some(Ok(_))));
        assert!(matches!(parse("/help", Surface::Telegram), Some(Ok(_))));
        assert!(parse("compact", Surface::Telegram).is_none());
        assert!(matches!(parse("/HELP", Surface::Telegram), Some(Ok(_))));
        assert!(matches!(
            parse("/jobs@Thegan161161bot all", Surface::Telegram),
            Some(Ok(_))
        ));
    }

    /// A malformed command is answered with the shared usage line, whichever
    /// channel asks — the reply is generated from the table, never hand-written.
    #[test]
    fn bad_arguments_get_the_table_usage_line() {
        use crate::commands::{parse, spec, Surface};
        for (text, name) in [
            ("/new xyz", "new"),
            ("/cost abc", "cost"),
            ("/jobs yesterday", "jobs"),
            ("/status now", "status"),
        ] {
            let reply = match parse(text, Surface::Telegram) {
                Some(Err(e)) => e,
                other => panic!("{text} should be rejected, got {other:?}"),
            };
            let spec = spec(name).unwrap();
            assert!(reply.contains(&spec.usage()), "{text}: {reply}");
        }
    }

    /// `/new` must not claim a distillation that did not start.
    #[test]
    fn new_reply_matches_what_actually_happened() {
        assert_eq!(
            new_session_reply(3, false, true),
            "New session. History cleared (3 messages dropped; durable facts distilled in the background)."
        );
        assert_eq!(
            new_session_reply(3, false, false),
            "New session. History cleared (3 messages dropped; nothing to distil)."
        );
        assert_eq!(
            new_session_reply(3, true, false),
            "New session. History cleared (3 messages dropped; nothing remembered)."
        );
        // A no-op never reports facts that were not extracted.
        for reply in [
            new_session_reply(0, false, false),
            new_session_reply(0, true, false),
        ] {
            assert!(!reply.contains("background"), "{reply}");
        }
    }

    /// The busy reply names what to do, and does not pretend a blocking
    /// command would work: `/compact` needs the whole turn. Read-only
    /// reports are handled before this path.
    #[test]
    fn busy_reply_is_specific() {
        use crate::commands::spec;
        let blocking = busy(spec("compact"));
        assert!(blocking.contains("/stop"), "{blocking}");
        assert!(busy(None).contains("/stop"));
        assert!(blocking.contains("then repeat"));
    }
}
