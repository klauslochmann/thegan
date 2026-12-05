//! thegan — a local CLI agent with an optional Telegram interface.

mod agent;
mod cli;
mod commands;
mod config;
mod cost;
mod log;
mod memory;
mod status;
mod telegram;
mod tgmd;
mod tools;

use agent::Agent;
use config::Config;
use memory::Memory;
use tools::ToolRegistry;

/// Printed for `--help` and for an unrecognised argument. Unknown flags must
/// never fall through to the service: a stray `thegan --help` used to start a
/// second long-poll instance that fought the running one for updates.
const USAGE: &str = "\
thegan — a local CLI agent with an optional Telegram interface

USAGE:
    thegan                 Start the local CLI (default; Telegram stays off).
    thegan --serve         Run the Telegram long-poll service.
    thegan --send \"<message>\"
    thegan --curate [--force]
    thegan --check
    thegan --help | --version

OPTIONS:
    --serve        Run the Telegram long-poll service (requires Telegram config).
    --send <text>  Send <text> to the running agent (local socket, no config).
    --curate       Fold the memory log into the curated profile (systemd timer).
    --force        With --curate: curate even when nothing is staged.
    --check        Validate the Telegram configuration; no network.
    -h, --help     Show this help and exit.
    -V, --version  Print the version and exit.

CONFIG:
    Environment variables. ~/.config/thegan/env is loaded when present
    (existing environment wins; THEGAN_ENV_FILE overrides the path).
    Template: contrib/env.example. Reference:
    https://thegan.klauslochmann.com/docs.html
";

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        crate::error!("{e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    // Parse the whole command line before touching the environment: `--help`
    // and a typo must never depend on the service's configuration — and, above
    // all, must never silently start a second service instance. Every argument
    // is validated, so a stray flag after the mode cannot be ignored.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut mode: Option<String> = None;
    let mut text: Option<String> = None;
    let mut force = false;
    let mut help = false;
    let mut version = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => help = true,
            "-V" | "--version" => version = true,
            "--force" => force = true,
            "--serve" | "--send" | "--curate" | "--check" => {
                let m = args[i][2..].to_string();
                if let Some(prev) = &mode {
                    if *prev != m {
                        return Err(format!("conflicting modes --{prev} and --{m}\n\n{USAGE}"));
                    }
                }
                if m == "send" {
                    i += 1;
                    let v = args
                        .get(i)
                        .filter(|v| !v.starts_with('-'))
                        .ok_or_else(|| "usage: thegan --send \"<text>\"".to_string())?;
                    text = Some(v.clone());
                }
                mode = Some(m);
            }
            other => {
                return Err(format!("unknown argument '{other}'\n\n{USAGE}"));
            }
        }
        i += 1;
    }
    if help {
        print!("{USAGE}");
        return Ok(());
    }
    if version {
        println!("thegan {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if force && mode.as_deref() != Some("curate") {
        return Err(format!("--force is only valid with --curate\n\n{USAGE}"));
    }
    let mode = mode.unwrap_or_else(|| "cli".to_string());

    // Manual CLI/service invocations share the env file the installer writes
    // for systemd. Existing shell/systemd variables win; --help/--version have
    // already returned above and stay independent of local configuration.
    match config::load_env_file() {
        Ok(Some(path)) => crate::debug!("environment: loaded {}", path.display()),
        Ok(None) => {}
        Err(e) => {
            // A service started by systemd already has its EnvironmentFile
            // values, and --send needs no config at all. Do not let a file
            // syntax our small parser does not know break those paths. An
            // explicitly selected file is always authoritative.
            let explicit = std::env::var_os("THEGAN_ENV_FILE").is_some_and(|v| !v.is_empty());
            let service_has_env = std::env::var_os("TELEGRAM_TOKEN").is_some();
            if explicit || !(mode == "send" || (service_has_env && mode != "cli")) {
                return Err(e);
            }
            crate::error!("env file ignored: {e}");
        }
    }

    match mode.as_str() {
        // The default: a local terminal session. No Telegram token or chat id
        // is read, and no Telegram connection is opened.
        "cli" => {
            let cfg = Config::from_env_cli()?;
            let agent = prepare(&cfg)?;
            cli::run(agent, cfg).await?;
        }
        // The Telegram service is explicit now; a bare invocation never opens
        // a long-poll connection.
        "serve" => {
            let cfg = Config::from_env()?;
            let agent = prepare(&cfg)?;
            telegram::serve(&cfg, agent).await?;
        }
        "send" => {
            let text = text.ok_or("usage: thegan --send \"<message>\"")?;
            telegram::send_to_running(&text).await?;
        }
        // Fold the log + staged proposals into a fresh core profile. Meant to
        // be run from a systemd timer; needs no Telegram connection for the
        // model call, but reports the result into the configured chat.
        "curate" => {
            let cfg = Config::from_env()?;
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
            telegram::send_message(&cfg, &message).await?;
        }
        "check" => {
            let cfg = Config::from_env()?;
            println!("configuration ok");
            println!("  provider: {}", cfg.api.label());
            println!("  model:    {}", cfg.model);
            println!("  models:   {}", cfg.models.join(", "));
            println!(
                "  chat:     {}",
                cfg.allowed_chat
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "any (THEGAN_ALLOW_ANY=1)".to_string())
            );
            println!(
                "  send:     {}",
                cfg.send_chat
                    .map(|c| format!(
                        "chat {c}, up to {} MB per file",
                        cfg.max_send_bytes / 1_048_576
                    ))
                    .unwrap_or_else(|| "off (no chat connected)".to_string())
            );
            println!("  memory:   {}", cfg.memory.dir.display());
        }
        _ => unreachable!("mode validated while parsing"),
    }
    Ok(())
}

/// Rotate the memory log and build the agent. Shared by both interactive
/// channels; nothing here touches Telegram.
fn prepare(cfg: &Config) -> Result<Agent, String> {
    if let Err(e) = Memory::new(cfg.memory.clone()).maintain() {
        crate::error!("memory maintain: {e}");
    }
    let jobs_root = crate::tools::spawn::jobs_root(&cfg.memory.dir);
    // `send_file` only exists where a chat does: the Telegram service installs
    // the uploader, the CLI does not and therefore never advertises the tool.
    let registry = match cfg.send_chat {
        Some(_) => ToolRegistry::new(jobs_root)
            .with_sender(std::sync::Arc::new(telegram::TelegramSender::new(cfg))),
        None => ToolRegistry::new(jobs_root),
    };
    Ok(Agent::new(cfg.clone(), registry))
}
