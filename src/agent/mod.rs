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
        // Pi's prompt carries the working directory; do the same so the model
        // knows where it is on the machine.
        let system = match std::env::current_dir() {
            Ok(dir) => format!(
                "{}\n\nCurrent working directory: {}",
                cfg.system_prompt,
                dir.display()
            ),
            Err(_) => cfg.system_prompt.clone(),
        };
        let history = vec![Message::system(&system)];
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

        for turn in 1..=self.cfg.max_turns {
            let (msg, usage) = self.provider.complete(&self.history, &specs).await?;
            self.log_usage(turn, usage);

            if usage.total_tokens >= self.cfg.compact_threshold {
                self.maybe_compact(usage.total_tokens).await?;
            }

            if let Some(result) = self.absorb(msg) {
                return Ok(result);
            }
        }

        Err(self.exhausted())
    }

    /// Like [`run_turn`], but forwards text deltas to `on_text` as they stream.
    pub async fn run_turn_stream<F: FnMut(&str)>(
        &mut self,
        user_input: &str,
        mut on_text: F,
    ) -> Result<String, String> {
        self.history.push(Message::user(user_input));
        let specs = self.tools.specs();

        for turn in 1..=self.cfg.max_turns {
            let (msg, usage) = self
                .provider
                .stream_complete(&self.history, &specs, &mut on_text)
                .await?;
            self.log_usage(turn, usage);

            if usage.total_tokens >= self.cfg.compact_threshold {
                self.maybe_compact(usage.total_tokens).await?;
            }

            if let Some(result) = self.absorb(msg) {
                return Ok(result);
            }
        }

        Err(self.exhausted())
    }

    /// Handle one assistant message: either run its tool calls (returning
    /// `None`, so the loop continues) or finish with its text.
    fn absorb(&mut self, msg: Message) -> Option<String> {
        match msg.tool_calls.clone() {
            Some(calls) if !calls.is_empty() => {
                self.history.push(msg);
                for call in &calls {
                    crate::info!(
                        "→ {} {}",
                        call.function.name,
                        crate::log::snippet(&call.function.arguments, 200)
                    );
                    let result = self.tools.call(&call.function.name, &call.function.arguments);
                    crate::debug!("  ↳ {} bytes returned", result.len());
                    self.history.push(Message::tool(&call.id, &result));
                }
                None
            }
            _ => {
                let text = msg.content.clone().unwrap_or_default();
                self.history.push(msg);
                Some(text)
            }
        }
    }

    fn log_usage(&self, turn: u32, usage: provider::Usage) {
        crate::debug!(
            "turn {turn}: {} tok (prompt {}, completion {})",
            usage.total_tokens,
            usage.prompt_tokens,
            usage.completion_tokens
        );
    }

    async fn maybe_compact(&mut self, tokens: u64) -> Result<(), String> {
        crate::info!(
            "compacting history ({} messages, {tokens} tok)",
            self.history.len()
        );
        compact::compact(&self.provider, &mut self.history).await
    }

    /// Drop the conversation, keeping only the system prompt. Backs `/new`.
    pub fn reset(&mut self) {
        self.history.truncate(1);
    }

    /// Force a compaction now, outside the token threshold. Backs `/compact`.
    /// Returns `(before, after)` message counts.
    pub async fn compact_now(&mut self) -> Result<(usize, usize), String> {
        let before = self.history.len();
        compact::compact(&self.provider, &mut self.history).await?;
        Ok((before, self.history.len()))
    }

    fn exhausted(&self) -> String {
        format!(
            "reached max_turns ({}) without a final answer",
            self.cfg.max_turns
        )
    }
}
