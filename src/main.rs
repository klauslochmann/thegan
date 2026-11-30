//! thegan — a minimal, Telegram-only agent.

mod agent;
mod config;
mod log;
mod telegram;
mod tools;

use agent::Agent;
use config::Config;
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
    let mut agent = Agent::new(cfg.clone(), ToolRegistry::new());

    match std::env::args().nth(1).as_deref() {
        Some("--once") => {
            let prompt = std::env::args()
                .nth(2)
                .ok_or("usage: thegan --once \"<prompt>\"")?;
            let reply = agent.run_turn(&prompt).await?;
            crate::info!("↩ {reply}");
            telegram::send_message(&cfg, &reply).await?;
        }
        _ => telegram::serve(&cfg, &mut agent).await?,
    }
    Ok(())
}
