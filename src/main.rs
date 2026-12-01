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

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        crate::error!("{e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let cfg = Config::from_env()?;

    // Rotate an over-long memory log before doing anything else (cheap, best
    // effort). Also runs on every start of the service.
    if let Err(e) = Memory::new(cfg.memory.clone()).maintain() {
        crate::error!("memory maintain: {e}");
    }

    let mut agent = Agent::new(cfg.clone(), ToolRegistry::new());

    match std::env::args().nth(1).as_deref() {
        Some("--once") => {
            let prompt = std::env::args()
                .nth(2)
                .ok_or("usage: thegan --once \"<prompt>\"")?;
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
        Some("--curate") => {
            let force = std::env::args().any(|a| a == "--force");
            let mem = Memory::new(cfg.memory.clone());
            if !force && !mem.needs_curation() {
                crate::info!("memory: no staged proposals; skipping curation");
                return Ok(());
            }
            let provider = agent::Provider::new(cfg.api, &cfg.api_key, &cfg.model);
            let report = mem.curate(&provider).await?;
            crate::info!("memory: {report}");
        }
        _ => telegram::serve(&cfg, agent).await?,
    }
    Ok(())
}
