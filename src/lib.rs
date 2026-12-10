//! Thegan as a library.
//!
//! The binary in `main.rs` is a thin front end over this crate. The agent turn
//! loop, the providers, the tool registry and the memory layer all live here,
//! so another program can drive the same agent in-process instead of shelling
//! out to `thegan -p` and parsing its stdout. The headless mode
//! ([`headless`]) is the reference consumer: it is what `thegan -p` runs.
//!
//! A host builds the three pieces and runs a turn:
//!
//! ```no_run
//! # async fn example() -> Result<(), String> {
//! use thegan::agent::Agent;
//! use thegan::config::Config;
//! use thegan::tools::ToolRegistry;
//! # let cfg: Config = todo!();
//! # let registry: ToolRegistry = todo!();
//! let mut agent = Agent::new(cfg, registry);
//! let cancel = std::sync::atomic::AtomicBool::new(false);
//! let reply = agent.run_turn("what changed?", &cancel).await?;
//! # Ok(())
//! # }
//! ```
//!
//! Nothing here opens a connection or reads the environment at import time:
//! the configuration is loaded explicitly by the front end, so a library user
//! keeps control of where the API key, the memory directory and the tool set
//! come from.

pub mod agent;
#[cfg(feature = "chat")]
pub mod cli;
#[cfg(feature = "chat")]
pub mod commands;
pub mod config;
pub mod cost;
pub mod headless;
pub mod log;
pub mod memory;
pub mod status;
#[cfg(feature = "chat")]
pub mod telegram;
#[cfg(feature = "chat")]
pub mod tgmd;
pub mod tools;

#[cfg(test)]
mod test_support;

#[cfg(feature = "chat")]
use std::sync::Arc;

use agent::Agent;
use config::Config;
use memory::Memory;
use tools::ToolRegistry;

/// Fold the memory log and the staged proposals into a fresh core profile, and
/// report the result into the configured chat. Meant to run from a systemd
/// timer; needs no Telegram connection for the model call itself. Needs the
/// `chat` feature: the report is delivered to a chat.
#[cfg(feature = "chat")]
pub async fn curate_memory(cfg: &Config, force: bool) -> Result<(), String> {
    let mem = Memory::new(cfg.memory.clone());
    if !force && !mem.needs_curation() {
        crate::info!("memory: no staged proposals; skipping curation");
        return Ok(());
    }
    let provider = agent::Provider::new(cfg.api, &cfg.api_key, &cfg.model);
    let (report, usage) = mem.curate(&provider).await?;
    crate::info!("memory: {report}");
    let footer = status::memory_footer(provider.label(), &cfg.model, &usage);
    let message = telegram::curate_notice(&report, &footer);
    telegram::send_message(cfg, &message).await?;
    Ok(())
}

/// Rotate the memory log and build the agent for a channel. Shared by the
/// local CLI, the headless mode and the Telegram service; nothing here touches
/// Telegram unless a chat is configured.
///
/// `send_file` only exists where a chat does: the Telegram service installs the
/// uploader, a plain run does not and therefore never advertises the tool.
pub fn build_agent(cfg: &Config) -> Result<Agent, String> {
    if let Err(e) = Memory::new(cfg.memory.clone()).maintain() {
        crate::error!("memory maintain: {e}");
    }
    let jobs_root = crate::tools::spawn::jobs_root(&cfg.memory.dir);
    // `send_file` only exists where a chat does: the Telegram service installs
    // the uploader, a plain run does not and therefore never advertises the
    // tool. Without the `chat` feature there is no chat at all.
    #[cfg(feature = "chat")]
    let registry = match cfg.send_chat {
        Some(_) => {
            ToolRegistry::new(jobs_root).with_sender(Arc::new(telegram::TelegramSender::new(cfg)))
        }
        None => ToolRegistry::new(jobs_root),
    };
    #[cfg(not(feature = "chat"))]
    let registry = ToolRegistry::new(jobs_root);
    let registry = registry.with_filter(cfg.tools_allow.clone(), cfg.tools_deny.clone());
    // Refuse a filter that leaves nothing to call, before the run starts. A
    // wildcard that matches no tool (say `mcp__*` without MCP servers) would
    // otherwise look exactly like a model that refuses to work.
    if let Some(problem) = registry.filter_problem(cfg.memory.enabled.then_some("memory")) {
        return Err(problem);
    }
    Ok(Agent::new(cfg.clone(), registry))
}
