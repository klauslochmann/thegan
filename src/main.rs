//! thegan — a minimal, Telegram-only agent.

mod agent;
mod config;
mod log;
mod memory;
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
thegan — a minimal, Telegram-only agent

USAGE:
    thegan [--serve]
    thegan --once \"<prompt>\"
    thegan --send \"<message>\"
    thegan --curate [--force]
    thegan --check
    thegan --help | --version

OPTIONS:
    --serve        Run the Telegram long-poll service (default).
    --once <text>  Run one turn with <text> on the command line and exit.
    --send <text>  Send <text> to the running Telegram agent.
    --curate       Fold the memory log into the curated profile (systemd timer).
    --force        With --curate: curate even when nothing is staged.
    --check        Validate the configuration and print a summary; no network.
    -h, --help     Show this help and exit.
    -V, --version  Print the version and exit.

CONFIG:
    Environment variables only. Template: contrib/env.example ->
    ~/.config/thegan/env (chmod 600). Reference:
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
            "--serve" | "--once" | "--send" | "--curate" | "--check" => {
                let m = args[i][2..].to_string();
                if let Some(prev) = &mode {
                    if *prev != m {
                        return Err(format!("conflicting modes --{prev} and --{m}\n\n{USAGE}"));
                    }
                }
                if m == "once" || m == "send" {
                    i += 1;
                    let v = args
                        .get(i)
                        .filter(|v| !v.starts_with('-'))
                        .ok_or_else(|| format!("usage: thegan --{m} \"<text>\""))?;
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
    let mode = mode.unwrap_or_else(|| "serve".to_string());

    let cfg = Config::from_env()?;
    if mode == "check" {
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
        println!("  memory:   {}", cfg.memory.dir.display());
        return Ok(());
    }

    // Rotate an over-long memory log before doing anything else (cheap, best
    // effort). Also runs on every start of the service.
    if let Err(e) = Memory::new(cfg.memory.clone()).maintain() {
        crate::error!("memory maintain: {e}");
    }

    let jobs_root = crate::tools::spawn::jobs_root(&cfg.memory.dir);
    let mut agent = Agent::new(cfg.clone(), ToolRegistry::new(jobs_root));

    match mode.as_str() {
        "send" => {
            let text = text.ok_or("usage: thegan --send \"<message>\"")?;
            telegram::send_to_running(&text).await?;
        }
        "once" => {
            let prompt = text.ok_or("usage: thegan --once \"<prompt>\"")?;
            // THEGAN_STREAM=1 exercises the SSE path used by the live service,
            // for debugging streaming stalls from the command line.
            let mut reply = if std::env::var("THEGAN_STREAM").as_deref() == Ok("1") {
                let cancel = std::sync::atomic::AtomicBool::new(false);
                agent
                    .run_turn_stream(&prompt, |_d| {}, |l| crate::info!("  · {l}"), &cancel)
                    .await?
            } else {
                agent.run_turn(&prompt).await?
            };
            if let Some(stats) = agent.last_stats() {
                if let Some(footer) =
                    telegram::status_footer(stats, agent.provider_label().as_str(), &cfg)
                {
                    reply.push_str("\n\n");
                    reply.push_str(&footer);
                }
            }
            crate::info!("↩ {reply}");
            telegram::send_message(&cfg, &reply).await?;
        }
        // Fold the log + staged proposals into a fresh core profile. Meant to
        // be run from a systemd timer; needs no Telegram connection. Cheap on a
        // tight schedule: unless `--force` is given it exits before any model
        // call when nothing has been staged in `core.proposed.md`.
        "curate" => {
            let mem = Memory::new(cfg.memory.clone());
            if !force && !mem.needs_curation() {
                crate::info!("memory: no staged proposals; skipping curation");
                return Ok(());
            }
            let provider = agent::Provider::new(cfg.api, &cfg.api_key, &cfg.model);
            let (report, usage) = mem.curate(&provider).await?;
            crate::info!("memory: {report}");
            let footer = telegram::memory_footer(provider.label(), &cfg.model, &usage);
            let message = telegram::curate_notice(&report, &footer);
            telegram::send_message(&cfg, &message).await?;
        }
        // The service is the default; `--serve` and a bare invocation run it.
        // Help and unknown arguments were handled above, before any config.
        _ => telegram::serve(&cfg, agent).await?,
    }
    Ok(())
}
