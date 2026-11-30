//! Runtime configuration, read from the environment.

use std::env;

pub const DEFAULT_MODEL: &str = "openai/gpt-4o-mini";
pub const DEFAULT_SYSTEM_PROMPT: &str =
    "You are Thegan, a concise personal assistant. Use the available tools when they help. \
     Answer in the user's language.";

#[derive(Debug, Clone)]
pub struct Config {
    pub telegram_token: String,
    pub openrouter_key: String,
    pub model: String,
    pub allowed_chat: Option<i64>,
    pub system_prompt: String,
    pub max_turns: u32,
    /// Approximate token budget before the history is compacted.
    pub compact_threshold: u64,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let telegram_token =
            env::var("TELEGRAM_TOKEN").map_err(|_| "TELEGRAM_TOKEN is not set".to_string())?;
        let openrouter_key =
            env::var("OPENROUTER_API_KEY").map_err(|_| "OPENROUTER_API_KEY is not set".to_string())?;

        Ok(Self {
            telegram_token,
            openrouter_key,
            model: env::var("THEGAN_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_string()),
            allowed_chat: env::var("THEGAN_CHAT").ok().and_then(|v| v.parse().ok()),
            system_prompt: env::var("THEGAN_PROMPT")
                .unwrap_or_else(|_| DEFAULT_SYSTEM_PROMPT.to_string()),
            max_turns: env::var("THEGAN_MAX_TURNS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(50),
            compact_threshold: env::var("THEGAN_COMPACT_AT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(24_000),
        })
    }
}
