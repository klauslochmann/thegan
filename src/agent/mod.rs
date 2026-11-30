//! The agent turn loop — the heart of thegan.

mod compact;
mod provider;

pub use provider::{Message, Provider};

use crate::config::Config;
use crate::tools::ToolRegistry;

pub struct Agent {
    cfg: Config,
    provider: Provider,
    tools: ToolRegistry,
    history: Vec<Message>,
}

impl Agent {
    pub fn new(cfg: Config, tools: ToolRegistry) -> Self {
        let provider = Provider::new(&cfg.openrouter_key, &cfg.model);
        let history = vec![Message::system(&cfg.system_prompt)];
        Self {
            cfg,
            provider,
            tools,
            history,
        }
    }

    /// Run one user turn to completion: model -> tools -> model -> ... -> text.
    pub async fn run_turn(&mut self, user_input: &str) -> Result<String, String> {
        self.history.push(Message::user(user_input));
        let specs = self.tools.specs();

        for _ in 0..self.cfg.max_turns {
            let (msg, usage) = self.provider.complete(&self.history, &specs).await?;

            // Compaction hook: fold older turns into a summary when the last
            // call reported a context larger than the configured budget.
            if usage.total_tokens >= self.cfg.compact_threshold {
                compact::compact(&self.provider, &mut self.history).await?;
            }

            match msg.tool_calls.clone() {
                Some(calls) if !calls.is_empty() => {
                    self.history.push(msg);
                    for call in &calls {
                        let result =
                            self.tools.call(&call.function.name, &call.function.arguments);
                        self.history.push(Message::tool(&call.id, &result));
                    }
                }
                _ => {
                    let text = msg.content.clone().unwrap_or_default();
                    self.history.push(msg);
                    return Ok(text);
                }
            }
        }

        Err(format!(
            "reached max_turns ({}) without a final answer",
            self.cfg.max_turns
        ))
    }
}
