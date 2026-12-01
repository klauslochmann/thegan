//! Telegram channel.
//!
//! Long-poll `getUpdates`, reply with `sendMessage`. Replies stream: a
//! placeholder message is edited as model tokens arrive, then finalized.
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
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;

use crate::agent::Agent;
use crate::config::Config;

/// Plain-text status footer at the end of a turn: provider, model, context
/// fill, duration and (when prices are configured) cost. No emoji.
pub(crate) fn status_footer(stats: &crate::agent::TurnStats, cfg: &Config) -> Option<String> {
    if matches!(
        std::env::var("THEGAN_STATUS").as_deref(),
        Ok("off") | Ok("0") | Ok("false") | Ok("no")
    ) {
        return None;
    }
    let budget = cfg.compact_threshold.max(1);
    let ratio = stats.context_tokens as f64 / budget as f64;
    let filled = (ratio * 10.0).round().clamp(0.0, 10.0) as usize;
    let bar = format!("{}{}", "#".repeat(filled), "-".repeat(10 - filled));
    let mut line = format!(
        "{} | [{}] {}/{} | {:.1}s | {} call{}",
        hostname(),
        bar,
        fmt_tokens(stats.context_tokens),
        fmt_tokens(budget),
        stats.elapsed_ms as f64 / 1000.0,
        stats.calls,
        if stats.calls == 1 { "" } else { "s" }
    );
    if let Some(cost) = turn_cost(stats) {
        // 4 decimals down to a cent, finer for sub-cent turns so a cheap
        // request does not read as "$0.0000".
        if cost >= 0.01 {
            line.push_str(&format!(" | ${cost:.4}"));
        } else if cost > 0.0 {
            line.push_str(&format!(" | ${cost:.6}"));
        } else {
            line.push_str(" | $0.0000");
        }
    }
    Some(format!("{} {}\n{}", cfg.api.label(), stats.model, line))
}

/// Compact token counts: 812, 12.3k, 1.2m.
fn fmt_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}m", n as f64 / 1_000_000.0),
    }
}

/// Turn cost in USD: the provider's own figure when present, otherwise derived
/// from optional `THEGAN_PRICE_IN` / `THEGAN_PRICE_OUT` (USD per million
/// tokens). None when neither source yields a number.
fn turn_cost(stats: &crate::agent::TurnStats) -> Option<f64> {
    if stats.cost > 0.0 {
        return Some(stats.cost);
    }
    let price = |key: &str| -> f64 {
        std::env::var(key)
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let (inp, out) = (price("THEGAN_PRICE_IN"), price("THEGAN_PRICE_OUT"));
    if inp == 0.0 && out == 0.0 {
        return None;
    }
    Some(
        stats.prompt_tokens as f64 / 1_000_000.0 * inp
            + stats.completion_tokens as f64 / 1_000_000.0 * out,
    )
}

/// Short host name, for the footer.
fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "host".to_string())
}

const MAX_LEN: usize = 4000;
/// Markdown chunk size; HTML escaping/tags add overhead below Telegram's 4096.
const MD_CHUNK: usize = 3300;
const POLL_TIMEOUT: u32 = 30;
/// Minimum gap between two message edits while streaming.
const EDIT_INTERVAL: Duration = Duration::from_millis(1200);
/// Telegram clears the "typing…" indicator after ~5 s, so we refresh it.
const TYPING_INTERVAL: Duration = Duration::from_secs(4);

#[derive(Deserialize)]
struct Updates {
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
    text: Option<String>,
    #[serde(default)]
    date: i64,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
}

/// Aborts the wrapped task when dropped, so helper tasks (typing indicator,
/// editor) can never outlive a turn that was aborted or timed out.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Error text the agent returns when `/stop` interrupts a turn.
pub(crate) const STOPPED: &str = "stopped by /stop";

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
}

fn base(cfg: &Config) -> String {
    // Override for tests: point the client at a mock Bot API.
    if let Ok(b) = std::env::var("THEGAN_API_BASE") {
        return format!("{}/bot{}", b.trim_end_matches('/'), cfg.telegram_token);
    }
    format!("https://api.telegram.org/bot{}", cfg.telegram_token)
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

/// Run the long-poll loop forever.
pub async fn serve(cfg: &Config, agent: Agent) -> Result<(), String> {
    let client = api_client();
    set_commands(&client, cfg).await;

    // Exit cleanly on systemd's SIGTERM (or Ctrl-C) so the current history can
    // be mined for durable memory first.
    let mut sigterm = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut sigint = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;

    // Resume where we left off. Without this, a restart re-fetches the update
    // that was in flight (its `offset` was never confirmed) and answers it
    // twice. On a fresh start we skip whatever is already queued instead of
    // replaying old commands.
    let mut offset: i64 = match read_offset() {
        Some(o) => o,
        None => {
            let next = last_update_id(&client, cfg).await.map_or(0, |id| id + 1);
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
    crate::info!("telegram updates from offset {offset}");

    let agent = Arc::new(Mutex::new(agent));
    let mut current: Option<Running> = None;
    let mut queue: VecDeque<(i64, String)> = VecDeque::new();

    loop {
        // Reap a finished turn; force-stop one that overstayed its welcome, so
        // a wedged task can never leave the bot "busy" forever.
        if let Some(r) = &current {
            if r.handle.is_finished() {
                current = None;
            } else if r.started.elapsed() > turn_timeout() {
                crate::error!("turn exceeded {}s — cancelling", turn_timeout().as_secs());
                r.cancel.store(true, Ordering::Relaxed);
                let _ = r.stop.send(true);
                r.handle.abort();
                if let Some(c) = cfg.allowed_chat {
                    let _ =
                        send_message_id(&client, cfg, c, "⏹ Turn timed out and was stopped.").await;
                }
                current = None;
            }
        }

        // Start the next queued message once the agent is free.
        if current.is_none() {
            if let Some((qchat, qtext)) = queue.pop_front() {
                current = Some(spawn_turn(cfg, &client, &agent, qchat, qtext));
            }
        }

        let url = format!("{}/getUpdates", base(cfg));
        let response = tokio::select! {
            _ = sigterm.recv() => return shutdown(&client, &agent, &mut current).await,
            _ = sigint.recv() => return shutdown(&client, &agent, &mut current).await,
            // Wake as soon as the running turn ends (so a queued message
            // starts immediately instead of after the next 30 s poll) and
            // once a second to enforce the turn timeout.
            _ = async {
                match current.as_mut() {
                    Some(r) => {
                        tokio::select! {
                            _ = &mut r.handle => {}
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        }
                    }
                    None => std::future::pending::<()>().await,
                }
            } => continue,
            r = client
                .post(&url)
                .json(&json!({ "timeout": POLL_TIMEOUT, "offset": offset }))
                .timeout(Duration::from_secs(POLL_TIMEOUT as u64 + 20))
                .send() => r,
        };

        let updates: Updates = match response {
            Ok(r) => match r.json().await {
                Ok(u) => u,
                Err(e) => {
                    crate::error!("bad updates payload: {e}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            },
            Err(e) => {
                crate::error!("poll failed: {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        for update in updates.result {
            // Persist before handling the update: at-most-once, so a restart
            // mid-turn can never execute the same command twice.
            offset = update.update_id + 1;
            write_offset(offset);
            let Some(message) = update.message else {
                continue;
            };
            let Some(text) = message.text else {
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
            crate::info!("← chat {chat_id}: {}", crate::log::snippet(&text, 200));

            // `/stop` cancels the running turn immediately — no lock, so it
            // works even while a turn is mid-flight or the model stream hangs.
            if is_command(&text, "stop") {
                queue.clear();
                match current.take() {
                    Some(r) => {
                        r.cancel.store(true, Ordering::Relaxed);
                        let _ = r.stop.send(true);
                        crate::info!("/stop: cancelling running turn");
                    }
                    None => {
                        let _ = send_message_id(&client, cfg, chat_id, "Nothing is running.").await;
                    }
                }
                continue;
            }

            // `/new` starts a fresh session: drop the history, keep the
            // prompt and profile. By default the dropped tail is distilled for
            // durable memory in the background; `/new forget` skips that.
            if is_command(&text, "new") {
                let forget = text
                    .split_whitespace()
                    .nth(1)
                    .map(|a| a.eq_ignore_ascii_case("forget"))
                    .unwrap_or(false);
                let reply = match agent.try_lock().ok().filter(|_| !is_busy(&current)) {
                    Some(mut a) => {
                        let dropped = a.reset(!forget);
                        crate::info!("/new forget={forget}: {dropped} messages dropped");
                        if forget {
                            format!("New session. History cleared ({dropped} messages dropped, nothing remembered).")
                        } else {
                            format!("New session. History cleared ({dropped} messages dropped; durable facts distilled in the background).")
                        }
                    }
                    None => busy().to_string(),
                };
                let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                continue;
            }

            // `/approve` promotes the curated candidate profile to core.md;
            // `/reject` discards it.
            if is_command(&text, "approve") || is_command(&text, "reject") {
                let approve = is_command(&text, "approve");
                let reply = match agent.try_lock().ok().filter(|_| !is_busy(&current)) {
                    Some(mut a) if a.memory_off() => {
                        let _ = &mut a;
                        "Memory is disabled (THEGAN_MEMORY=off).".to_string()
                    }
                    Some(mut a) => if approve { a.approve() } else { a.reject() }
                        .unwrap_or_else(|e| format!("error: {e}")),
                    None => busy().to_string(),
                };
                let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                continue;
            }

            // `/memory` shows the curated profile and log statistics.
            if is_command(&text, "memory") {
                let reply = match agent.try_lock().ok().filter(|_| !is_busy(&current)) {
                    Some(a) => a.memory_status(),
                    None => busy().to_string(),
                };
                let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                continue;
            }

            // `/remember <text>` appends a durable fact to the log.
            if is_command(&text, "remember") {
                let arg = command_arg(&text);
                let reply = match agent.try_lock().ok().filter(|_| !is_busy(&current)) {
                    Some(a) if a.memory_off() => {
                        "Memory is disabled (THEGAN_MEMORY=off).".to_string()
                    }
                    Some(_) if arg.is_empty() => "usage: /remember <text>".to_string(),
                    Some(a) => a.remember(&arg).unwrap_or_else(|e| format!("error: {e}")),
                    None => busy().to_string(),
                };
                let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                continue;
            }

            // `/forget <id|text>` removes matching log entries.
            if is_command(&text, "forget") {
                let arg = command_arg(&text);
                let reply = match agent.try_lock().ok().filter(|_| !is_busy(&current)) {
                    Some(a) if a.memory_off() => {
                        "Memory is disabled (THEGAN_MEMORY=off).".to_string()
                    }
                    Some(_) if arg.is_empty() => "usage: /forget <id|text>".to_string(),
                    Some(a) => a.forget(&arg).unwrap_or_else(|e| format!("error: {e}")),
                    None => busy().to_string(),
                };
                let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                continue;
            }

            // `/promote <id>` stages a log entry for the curated profile.
            if is_command(&text, "promote") {
                let arg = command_arg(&text);
                let reply = match agent.try_lock().ok().filter(|_| !is_busy(&current)) {
                    Some(a) if a.memory_off() => {
                        "Memory is disabled (THEGAN_MEMORY=off).".to_string()
                    }
                    Some(_) if arg.is_empty() => "usage: /promote <id>".to_string(),
                    Some(a) => a.promote(&arg).unwrap_or_else(|e| format!("error: {e}")),
                    None => busy().to_string(),
                };
                let _ = send_message_id(&client, cfg, chat_id, &reply).await;
                continue;
            }

            // A model turn (or `/compact`) runs concurrently — one at a time;
            // extra messages are queued rather than rejected.
            if current.as_ref().is_some_and(|r| !r.handle.is_finished()) {
                queue.push_back((chat_id, text.clone()));
                let _ = send_message_id(
                    &client,
                    cfg,
                    chat_id,
                    &format!("🕓 Queued ({} waiting). Send /stop to cancel.", queue.len()),
                )
                .await;
                continue;
            }
            current = Some(if is_command(&text, "compact") {
                spawn_compact(cfg, &client, &agent, chat_id)
            } else {
                spawn_turn(cfg, &client, &agent, chat_id, text)
            });
        }
    }
}

/// True while a turn or compaction is running *or just spawned* (its task may
/// not hold the agent lock yet, so `try_lock` alone would race).
fn is_busy(current: &Option<Running>) -> bool {
    current.as_ref().is_some_and(|r| !r.handle.is_finished())
}

/// Reply when a command needs the agent while a turn is running.
fn busy() -> &'static str {
    "Busy — a turn is running. Send /stop to cancel it."
}

/// Hard cap on how long a single turn may run before it is force-stopped.
fn turn_timeout() -> Duration {
    Duration::from_secs(
        std::env::var("THEGAN_TURN_TIMEOUT")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&s| s > 0)
            .unwrap_or(300),
    )
}

/// Spawn a streamed model turn in the background.
fn spawn_turn(
    cfg: &Config,
    client: &reqwest::Client,
    agent: &Arc<Mutex<Agent>>,
    chat_id: i64,
    text: String,
) -> Running {
    let (stop, stop_rx) = watch::channel(false);
    let cancel = Arc::new(AtomicBool::new(false));
    let handle = tokio::spawn(run_turn(
        cfg.clone(),
        client.clone(),
        agent.clone(),
        chat_id,
        text,
        stop_rx,
        cancel.clone(),
    ));
    Running {
        stop,
        cancel,
        handle,
        started: Instant::now(),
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
    }
}

/// On SIGTERM/SIGINT: cancel any running turn (bounded), then distill memory.
async fn shutdown(
    client: &reqwest::Client,
    agent: &Arc<Mutex<Agent>>,
    current: &mut Option<Running>,
) -> Result<(), String> {
    let _ = client;
    crate::info!("signal: stopping turn and distilling memory");
    if let Some(r) = current.take() {
        r.cancel.store(true, Ordering::Relaxed);
        let _ = r.stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), r.handle).await;
    }
    // Best effort: never let shutdown hang on a busy turn or a slow provider.
    let done = tokio::time::timeout(Duration::from_secs(20), async {
        let mut a = agent.lock().await;
        a.distill_on_shutdown().await;
    })
    .await;
    if done.is_err() {
        crate::error!("shutdown: distill skipped (still busy after 20s)");
    }
    Ok(())
}

/// One streamed model turn, in the background. Cancellable via `stop`.
async fn run_turn(
    cfg: Config,
    client: reqwest::Client,
    agent: Arc<Mutex<Agent>>,
    chat_id: i64,
    text: String,
    mut stop: watch::Receiver<bool>,
    cancel: Arc<AtomicBool>,
) {
    let msg_id = match send_message_id(&client, &cfg, chat_id, "…").await {
        Ok(id) => id,
        Err(e) => {
            crate::error!("could not open reply message: {e}");
            return;
        }
    };

    let started = Instant::now();
    let _typing = AbortOnDrop(tokio::spawn(typing_loop(
        cfg.clone(),
        client.clone(),
        chat_id,
    )));
    let (tx, rx) = mpsc::channel::<String>(64);
    let mut editor = tokio::spawn(edit_loop(cfg.clone(), client.clone(), chat_id, msg_id, rx));

    // Two kinds of updates share the placeholder message: the answer as it
    // streams, and a short "⚙ tool …" line while a tool runs.
    let mut snapshot = String::new();
    let tx_text = tx.clone();
    let tx_tool = tx.clone();
    // Tool labels are collected here; a utility model turns them into one
    // human-readable status line every `summary_interval` seconds.
    let use_summary = !cfg.utility_model.is_empty();
    let pending: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let answering = Arc::new(AtomicBool::new(false));
    let _summarizer = AbortOnDrop(tokio::spawn(summary_loop(
        cfg.clone(),
        text.clone(),
        pending.clone(),
        answering.clone(),
        tx.clone(),
        use_summary,
    )));
    drop(tx);
    let mut placeholder_shown = false;
    let answering_cb = answering.clone();
    let pending_cb = pending.clone();

    let mut a = agent.lock().await;
    let outcome = tokio::select! {
        r = a.run_turn_stream(
            &text,
            |delta| {
                snapshot.push_str(delta);
                answering_cb.store(true, Ordering::Relaxed);
                let _ = tx_text.try_send(snapshot.clone());
            },
            |label| {
                if use_summary {
                    if let Ok(mut p) = pending_cb.lock() {
                        p.push(label.to_string());
                        // Placeholder only once per turn; later status lines
                        // are replaced directly by the next summary.
                        if !placeholder_shown {
                            placeholder_shown = true;
                            let _ = tx_tool.try_send("⚙ Arbeite …".to_string());
                        }
                    }
                } else {
                    let _ = tx_tool.try_send(format!("⚙ {label}"));
                }
            },
            &cancel,
        ) => Some(r),
        _ = stop.changed() => None,
    };
    let stats = a.last_stats().cloned();
    drop(a);
    // Close the update channel *before* waiting for the editor: it exits only
    // once every sender is gone. Dropping them at the end of the function (as
    // the borrows would otherwise do) deadlocks here forever.
    drop(tx_text);
    drop(tx_tool);
    drop(_summarizer); // holds a sender; abort before waiting for the editor

    if tokio::time::timeout(Duration::from_secs(10), &mut editor)
        .await
        .is_err()
    {
        crate::error!("reply editor did not stop; aborting it");
        editor.abort();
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
        if let Some(footer) = status_footer(stats, &cfg) {
            reply.push_str("\n\n");
            reply.push_str(&footer);
        }
    }
    if let Err(e) = finalize(&client, &cfg, chat_id, msg_id, &reply).await {
        crate::error!("could not finalize reply: {e}");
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
    drop(a);

    let reply = match outcome {
        None => "⏹ Stopped.".to_string(),
        Some(Ok((before, after))) if after < before => {
            format!("Compacted: {before} → {after} messages.")
        }
        Some(Ok(_)) => "Nothing to compact yet (history is already short).".to_string(),
        Some(Err(e)) => format!("compaction failed: {e}"),
    };
    crate::info!("/compact: {reply}");
    let _ = send_message_id(&client, &cfg, chat_id, &reply).await;
}

/// One-shot reply, used by `--once` jobs. No streaming.
pub async fn send_message(cfg: &Config, text: &str) -> Result<(), String> {
    let chat = cfg
        .allowed_chat
        .ok_or("THEGAN_CHAT is required for --once")?;
    let client = api_client();
    for part in crate::tgmd::chunk_md(text, MD_CHUNK) {
        send_rich(&client, cfg, chat, &part).await?;
    }
    Ok(())
}

/// Publish the slash commands so Telegram renders a menu button.
async fn set_commands(client: &reqwest::Client, cfg: &Config) {
    let url = format!("{}/setMyCommands", base(cfg));
    let _ = client
        .post(&url)
        .json(&json!({
            "commands": [
                { "command": "stop", "description": "Cancel the running turn immediately" },
                { "command": "new", "description": "New session (distills durable facts; add 'forget' to skip)" },
                { "command": "compact", "description": "Compact the conversation history now" },
                { "command": "memory", "description": "Show the curated memory profile" },
                { "command": "remember", "description": "Remember a durable fact" },
                { "command": "forget", "description": "Forget memory entries by id or text" },
                { "command": "promote", "description": "Stage a memory entry for the profile" },
                { "command": "approve", "description": "Apply the curated candidate profile" },
                { "command": "reject", "description": "Discard the curated candidate profile" }
            ]
        }))
        .send()
        .await;
}

/// Everything after the slash command word, trimmed.
fn command_arg(text: &str) -> String {
    text.split_whitespace()
        .skip(1)
        .collect::<Vec<_>>()
        .join(" ")
}

/// True if `text` is the slash command `name` (tolerating a `@bot` suffix).
fn is_command(text: &str, name: &str) -> bool {
    let Some(token) = text.split_whitespace().next() else {
        return false;
    };
    let Some(rest) = token.strip_prefix('/') else {
        return false;
    };
    rest.split('@')
        .next()
        .unwrap_or("")
        .eq_ignore_ascii_case(name)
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

fn write_offset(offset: i64) {
    let path = offset_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, offset.to_string()) {
        crate::error!("could not persist offset: {e}");
    }
}

/// The id of the newest queued update, if any (used to skip a fresh backlog).
async fn last_update_id(client: &reqwest::Client, cfg: &Config) -> Option<i64> {
    let url = format!("{}/getUpdates", base(cfg));
    let resp = client
        .post(&url)
        .json(&json!({ "offset": -1 }))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .ok()?;
    let updates: Updates = resp.json().await.ok()?;
    updates.result.last().map(|u| u.update_id)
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
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Every `summary_interval` seconds, summarise the tool calls collected since
/// the last tick with the utility model and push the result as a status line.
/// Silent while no new calls arrived, and stops once the answer streams.
async fn summary_loop(
    cfg: Config,
    request: String,
    pending: Arc<std::sync::Mutex<Vec<String>>>,
    answering: Arc<AtomicBool>,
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
        let wait = if first { cfg.summary_first } else { cfg.summary_interval };
        first = false;
        tokio::time::sleep(Duration::from_secs(wait)).await;
        if answering.load(Ordering::Relaxed) {
            return;
        }
        let batch: Vec<String> = match pending.lock() {
            Ok(mut p) => std::mem::take(&mut *p),
            Err(_) => return,
        };
        if batch.is_empty() {
            continue;
        }
        let calls = batch
            .iter()
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        let prompt = format!(
            "User request:\n{}\n\nPrevious status: {}\n\nTool calls since then:\n{}",
            crate::log::snippet(&request, 400),
            if previous.is_empty() { "(none)" } else { &previous },
            calls
        );
        let msgs = vec![
            crate::agent::Message::system(
                "Du schreibst eine kurze Statuszeile fuer einen Chat-Nutzer, waehrend ein Agent arbeitet. \
Fasse die Tool-Aufrufe in klarer, menschlicher Sprache zusammen. \
Antworte IMMER auf Deutsch, auch wenn die Tool-Namen oder Befehle englisch sind. \
Hoechstens 120 Zeichen, Gegenwart, keine Befehle, keine Pfade ausser noetig, kein Markdown, keine Anfuehrungszeichen. \
Gib nur die Statuszeile aus. \
Beispiel: 'Ich lese die Konfiguration und starte den Dienst neu.'",
            ),
            crate::agent::Message::user(&prompt),
        ];
        let line = match tokio::time::timeout(Duration::from_secs(20), provider.complete(&msgs, &[])).await {
            Ok(Ok((m, _))) => m.content.unwrap_or_default().trim().replace('\n', " "),
            _ => String::new(),
        };
        if answering.load(Ordering::Relaxed) {
            return;
        }
        let line = if line.is_empty() {
            format!("{} Tool-Aufrufe …", batch.len())
        } else {
            crate::log::snippet(&line, 160)
        };
        previous = line.clone();
        let _ = tx.send(format!("⚙ {line}")).await;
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

/// Replace the streamed placeholder with the final text, spilling any
/// overflow into follow-up messages.
async fn finalize(
    client: &reqwest::Client,
    cfg: &Config,
    chat_id: i64,
    msg_id: i64,
    reply: &str,
) -> Result<(), String> {
    let text = if reply.trim().is_empty() {
        "(no output)".to_string()
    } else {
        reply.to_string()
    };
    let parts = crate::tgmd::chunk_md(&text, MD_CHUNK);
    // Formatted edit; on a parse error fall back to plain text. Other failures
    // (e.g. "message is not modified") are harmless.
    let html = crate::tgmd::to_html(&parts[0]);
    if let Err(e) = edit_html(client, cfg, chat_id, msg_id, &html).await {
        if e.contains("parse entities") || e.contains("too long") {
            let _ = edit_text(client, cfg, chat_id, msg_id, &chunk(&parts[0], MAX_LEN)[0]).await;
        }
    }
    for part in &parts[1..] {
        send_rich(client, cfg, chat_id, part).await?;
    }
    Ok(())
}

async fn send_message_id(
    client: &reqwest::Client,
    cfg: &Config,
    chat_id: i64,
    text: &str,
) -> Result<i64, String> {
    let url = format!("{}/sendMessage", base(cfg));
    let resp = client
        .post(&url)
        .json(&json!({ "chat_id": chat_id, "text": text }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let value: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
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
    let resp = client
        .post(&url)
        .json(
            &json!({ "chat_id": chat_id, "text": crate::tgmd::to_html(md), "parse_mode": "HTML" }),
        )
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let value: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    match value["result"]["message_id"].as_i64() {
        Some(id) => Ok(id),
        None => {
            crate::info!("HTML send rejected, falling back to plain: {value}");
            send_message_id(client, cfg, chat_id, &chunk(md, MAX_LEN)[0]).await
        }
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
    let resp = client
        .post(&url)
        .json(&json!({ "chat_id": chat_id, "message_id": msg_id, "text": html, "parse_mode": "HTML" }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status().is_success() {
        Ok(())
    } else {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        Err(format!("edit {status}: {body}"))
    }
}

async fn edit_text(
    client: &reqwest::Client,
    cfg: &Config,
    chat_id: i64,
    msg_id: i64,
    text: &str,
) -> Result<(), String> {
    let url = format!("{}/editMessageText", base(cfg));
    let resp = client
        .post(&url)
        .json(&json!({ "chat_id": chat_id, "message_id": msg_id, "text": text }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status().is_success() {
        Ok(())
    } else {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        Err(format!("edit {status}: {body}"))
    }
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
