//! Telegram channel: long-poll `getUpdates`, reply with `sendMessage`.
//! Hand-rolled against the Bot API — no SDK.

use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use crate::agent::Agent;
use crate::config::Config;

const MAX_LEN: usize = 4000;
const POLL_TIMEOUT: u32 = 30;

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
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
}

fn base(cfg: &Config) -> String {
    format!("https://api.telegram.org/bot{}", cfg.telegram_token)
}

/// Run the long-poll loop forever.
pub async fn serve(cfg: &Config, agent: &mut Agent) -> Result<(), String> {
    let client = reqwest::Client::new();
    let mut offset: i64 = 0;

    loop {
        let url = format!("{}/getUpdates", base(cfg));
        let response = client
            .post(&url)
            .json(&json!({ "timeout": POLL_TIMEOUT, "offset": offset }))
            .timeout(Duration::from_secs(POLL_TIMEOUT as u64 + 20))
            .send()
            .await;

        let updates: Updates = match response {
            Ok(r) => match r.json().await {
                Ok(u) => u,
                Err(e) => {
                    eprintln!("thegan: bad updates payload: {e}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            },
            Err(e) => {
                eprintln!("thegan: poll failed: {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        for update in updates.result {
            offset = update.update_id + 1;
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
            let reply = agent
                .run_turn(&text)
                .await
                .unwrap_or_else(|e| format!("error: {e}"));
            if let Err(e) = send_chat(cfg, &client, message.chat.id, &reply).await {
                eprintln!("thegan: send failed: {e}");
            }
        }
    }
}

/// One-shot reply, used by `--once` jobs.
pub async fn send_message(cfg: &Config, text: &str) -> Result<(), String> {
    let chat = cfg
        .allowed_chat
        .ok_or("THEGAN_CHAT is required for --once")?;
    let client = reqwest::Client::new();
    send_chat(cfg, &client, chat, text).await
}

async fn send_chat(
    cfg: &Config,
    client: &reqwest::Client,
    chat_id: i64,
    text: &str,
) -> Result<(), String> {
    for part in chunk(text, MAX_LEN) {
        let url = format!("{}/sendMessage", base(cfg));
        let resp = client
            .post(&url)
            .json(&json!({ "chat_id": chat_id, "text": part }))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("telegram send failed: {}", resp.status()));
        }
    }
    Ok(())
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
