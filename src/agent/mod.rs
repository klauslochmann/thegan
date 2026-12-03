//! The agent turn loop — the heart of thegan.

mod compact;
mod provider;

pub use provider::{Api, Content, Message, Part, Provider, Usage};

use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::config::Config;
use crate::memory::Memory;
use crate::tools::ToolRegistry;

/// Numbers from the last completed turn, for the chat status footer.
#[derive(Debug, Clone, Default)]
pub struct TurnStats {
    pub model: String,
    /// Model calls in this turn (tool round-trips included).
    pub calls: u32,
    /// Tool calls executed in this turn.
    pub tools: u32,
    /// Prompt tokens of the final call — the real context size.
    pub context_tokens: u64,
    /// Sum over all calls in the turn.
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    /// Sum of reported cost for this turn, in USD (0 when nothing reported).
    pub cost: f64,
    /// Set once any call in the turn reported a cost, so the footer can tell a
    /// genuinely free turn from an unpriced one.
    pub cost_known: bool,
    pub elapsed_ms: u64,
}

pub struct Agent {
    cfg: Config,
    provider: Provider,
    tools: ToolRegistry,
    memory: Memory,
    history: Vec<Message>,
    /// Index of the injected `[memory/core]` message in `history`, if present.
    memory_index: Option<usize>,
    /// Stats of the most recent turn, for the status footer.
    last: Option<TurnStats>,
    /// Distillations completed during the current turn, for Telegram notices.
    completed_distillations: Vec<(usize, provider::Usage)>,
    /// Provider the process started with. A `THEGAN_MODELS` entry without a
    /// `provider:` prefix means this one, and a `/model` switch must not
    /// change what the other entries point at.
    base_api: Api,
}

impl Agent {
    pub fn new(cfg: Config, tools: ToolRegistry) -> Self {
        let provider = Provider::new(cfg.api, &cfg.api_key, &cfg.model);
        crate::debug!("provider: {} / {}", provider.label(), cfg.model);
        let memory = Memory::new(cfg.memory.clone());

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

        let mut history = vec![Message::system(&system)];
        let memory_index = match memory.core_message() {
            Some(msg) => {
                history.push(msg);
                Some(1)
            }
            None => None,
        };

        let base_api = cfg.api;
        Self {
            cfg,
            provider,
            tools,
            memory,
            history,
            memory_index,
            last: None,
            completed_distillations: Vec::new(),
            base_api,
        }
    }

    /// Stats of the last completed turn (None before the first one).
    pub fn last_stats(&self) -> Option<&TurnStats> {
        self.last.as_ref()
    }

    /// Distillations completed by automatic compaction during the last turn.
    pub fn take_completed_distillations(&mut self) -> Vec<(usize, provider::Usage)> {
        std::mem::take(&mut self.completed_distillations)
    }

    /// Number of leading messages that are never compacted away (system prompt
    /// plus the injected memory profile).
    fn head_len(&self) -> usize {
        1 + usize::from(self.memory_index.is_some())
    }

    /// Re-read the profile and keep the memory message in sync with disk.
    fn refresh_memory(&mut self) {
        self.memory.refresh();
        match (self.memory_index, self.memory.core_message()) {
            (Some(i), Some(msg)) => self.history[i] = msg,
            (Some(i), None) => {
                self.history.remove(i);
                self.memory_index = None;
            }
            (None, Some(msg)) => {
                self.history.insert(1, msg);
                self.memory_index = Some(1);
            }
            (None, None) => {}
        }
    }

    /// Tool schemas: the built-ins plus `memory` when it is enabled.
    fn specs(&self) -> Vec<Value> {
        let mut specs = self.tools.specs();
        if self.memory.enabled() {
            specs.push(crate::memory::tool_spec());
        }
        specs
    }

    /// Run one tool by name, routing `memory` to the memory layer.
    fn call_tool(&self, name: &str, args: &str, cancel: &AtomicBool) -> String {
        if name == "memory" {
            return self.memory.call(args);
        }
        // Tools block the thread (sync process wait). `block_in_place` hands this
        // worker's queue - including tasks the turn just spawned (typing,
        // status summaries) - to other workers, so they keep running.
        if tokio::runtime::Handle::try_current()
            .map(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
            .unwrap_or(false)
        {
            tokio::task::block_in_place(|| self.tools.call(name, args, cancel))
        } else {
            self.tools.call(name, args, cancel)
        }
    }

    /// Run one user turn to completion: model -> tools -> model -> ... -> text.
    pub async fn run_turn(&mut self, user_input: &str) -> Result<String, String> {
        self.refresh_memory();
        self.last = None;
        self.history.push(Message::user(user_input));
        let specs = self.specs();
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let mut stats = TurnStats {
            model: self.cfg.model.clone(),
            ..Default::default()
        };

        // Hysteresis: one compaction per user turn, a second only if the
        // context grows another half-budget past the threshold. Without this,
        // a kept tail that alone exceeds the budget forces a summary call on
        // every model call (thrashing) until the turn watchdog kills the turn.
        let mut compacted = false;
        for turn in 1..=self.cfg.max_turns {
            let (msg, usage) = self.provider.complete(&self.history, &specs).await?;
            self.log_usage(turn, usage);
            stats.calls += 1;
            stats.context_tokens = usage.prompt_tokens;
            stats.prompt_tokens += usage.prompt_tokens;
            stats.completion_tokens += usage.completion_tokens;
            stats.total_tokens += usage.total_tokens;
            if let Some(cost) = usage.cost {
                stats.cost += cost;
                stats.cost_known = true;
            }

            stats.tools += msg.tool_calls.as_ref().map(|c| c.len() as u32).unwrap_or(0);
            stats.elapsed_ms = started.elapsed().as_millis() as u64;
            self.last = Some(stats.clone());
            let finished = self.absorb(msg, &mut |_| {}, &cancel);
            // Compact *after* the assistant message and its tool results are
            // in the history, so the split never lands inside a tool exchange,
            // and a failed compaction can never discard a received answer.
            // Trigger on prompt tokens (the real context size), not the sum.
            if self.should_compact(usage.prompt_tokens, compacted) {
                compacted = true;
                self.maybe_compact(usage.prompt_tokens, &mut stats).await;
                stats.elapsed_ms = started.elapsed().as_millis() as u64;
                self.last = Some(stats.clone());
            }
            if let Some(result) = finished {
                return Ok(result);
            }
        }

        Err(self.exhausted())
    }

    /// Like [`run_turn`], but forwards text deltas to `on_text` and a short
    /// label for every tool call ("bash …", "read …") to `on_tool`, as they
    /// happen — the Telegram layer uses it to show what is running. `cancel`
    /// lets a `/stop` interrupt the turn at the next await point.
    pub async fn run_turn_stream<F: FnMut(&str) + Send, G: FnMut(&str) + Send>(
        &mut self,
        user_input: &str,
        on_text: F,
        on_tool: G,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        self.run_turn_stream_msg(Message::user(user_input), on_text, on_tool, cancel)
            .await
    }

    /// As [`run_turn_stream`], taking a fully built user [`Message`] so the
    /// Telegram layer can attach inline images and notes about saved files.
    /// If the provider rejects image input (a text-only model), the images are
    /// dropped once and the turn is retried on the text alone.
    pub async fn run_turn_stream_msg<F: FnMut(&str) + Send, G: FnMut(&str) + Send>(
        &mut self,
        user: Message,
        mut on_text: F,
        mut on_tool: G,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        self.refresh_memory();
        self.last = None;
        self.completed_distillations.clear();
        self.history.push(user);
        let specs = self.specs();
        let started = Instant::now();
        let mut stats = TurnStats {
            model: self.cfg.model.clone(),
            ..Default::default()
        };
        // A text-only model rejects inline images; allow a single fallback.
        let mut allow_vision_retry = true;
        // See run_turn: one compaction per user turn, margin for a second.
        let mut compacted = false;

        for turn in 1..=self.cfg.max_turns {
            if cancel.load(Ordering::Relaxed) {
                return Err(crate::telegram::STOPPED.into());
            }
            let (msg, usage) = loop {
                match self
                    .provider
                    .stream_complete(&self.history, &specs, &mut on_text)
                    .await
                {
                    Ok(v) => break v,
                    Err(e) => {
                        if allow_vision_retry
                            && looks_like_vision_error(&e)
                            && last_user_has_images(&self.history)
                        {
                            crate::info!(
                                "model rejected image input ({e}); retrying without images"
                            );
                            strip_user_images(&mut self.history);
                            allow_vision_retry = false;
                            continue;
                        }
                        return Err(e);
                    }
                }
            };
            self.log_usage(turn, usage);
            stats.calls += 1;
            stats.context_tokens = usage.prompt_tokens;
            stats.prompt_tokens += usage.prompt_tokens;
            stats.completion_tokens += usage.completion_tokens;
            stats.total_tokens += usage.total_tokens;
            if let Some(cost) = usage.cost {
                stats.cost += cost;
                stats.cost_known = true;
            }

            stats.tools += msg.tool_calls.as_ref().map(|c| c.len() as u32).unwrap_or(0);
            stats.elapsed_ms = started.elapsed().as_millis() as u64;
            self.last = Some(stats.clone());
            let finished = self.absorb(msg, &mut on_tool, cancel);
            if self.should_compact(usage.prompt_tokens, compacted)
                && !cancel.load(Ordering::Relaxed)
            {
                compacted = true;
                self.maybe_compact(usage.prompt_tokens, &mut stats).await;
                stats.elapsed_ms = started.elapsed().as_millis() as u64;
                self.last = Some(stats.clone());
            }
            if let Some(result) = finished {
                return Ok(result);
            }
        }

        Err(self.exhausted())
    }

    /// Handle one assistant message: either run its tool calls (returning
    /// `None`, so the loop continues) or finish with its text.
    fn absorb(
        &mut self,
        msg: Message,
        on_tool: &mut (dyn FnMut(&str) + Send),
        cancel: &AtomicBool,
    ) -> Option<String> {
        match msg.tool_calls.clone() {
            Some(calls) if !calls.is_empty() => {
                self.history.push(msg);
                for call in &calls {
                    let label = format!(
                        "{} {}",
                        call.function.name,
                        crate::log::snippet(&call.function.arguments, 120)
                    );
                    crate::info!("→ {label}");
                    on_tool(&label);
                    let result =
                        self.call_tool(&call.function.name, &call.function.arguments, cancel);
                    crate::debug!("  ↳ {} bytes returned", result.len());
                    self.history.push(Message::tool(&call.id, &result));
                }
                None
            }
            _ => {
                let text = msg.text_content();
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

    fn add_usage(stats: &mut TurnStats, usage: provider::Usage) {
        stats.prompt_tokens += usage.prompt_tokens;
        stats.completion_tokens += usage.completion_tokens;
        stats.total_tokens += usage.total_tokens;
        if let Some(cost) = usage.cost {
            stats.cost += cost;
            stats.cost_known = true;
        }
    }

    /// Compaction trigger with hysteresis: at the threshold, but after a
    /// compaction already ran this turn only again half a budget later.
    fn should_compact(&self, prompt_tokens: u64, compacted: bool) -> bool {
        let threshold = self.cfg.compact_threshold;
        prompt_tokens >= threshold
            && (!compacted || prompt_tokens >= threshold + threshold / 2)
    }

    /// Best-effort compaction: a failure is logged and the turn goes on.
    async fn maybe_compact(&mut self, tokens: u64, stats: &mut TurnStats) {
        crate::info!(
            "compacting history ({} messages, {tokens} tok)",
            self.history.len()
        );
        let head = self.head_len();
        let (dropped, usage) = match compact::compact(&self.provider, &mut self.history, head).await {
            Ok(result) => result,
            Err(e) => {
                crate::error!("compaction failed (history kept): {e}");
                return;
            }
        };
        self.log_usage(0, usage);
        Self::add_usage(stats, usage);
        crate::info!(
            "compacted to {} messages ({} tok, ${:.6})",
            self.history.len(),
            usage.total_tokens,
            usage.cost.unwrap_or(0.0)
        );
        // The dropped span is the last chance to salvage durable facts.
        if !dropped.is_empty() {
            match self.memory.distill(&self.provider, &dropped).await {
                Ok((facts, usage)) => {
                    self.log_usage(0, usage.clone());
                    // Reported once, in the dedicated "Memory distilling
                    // finished" notice; adding it to the turn stats as well
                    // would show the same dollars twice.
                    self.completed_distillations.push((facts, usage));
                }
                Err(e) => crate::error!("memory distill after compaction failed: {e}"),
            }
        }
        stats.elapsed_ms = stats.elapsed_ms.max(0);
        self.last = Some(stats.clone());
    }

    /// Drop the conversation, keeping the system prompt and the memory profile.
    /// When `distill` is set, the discarded tail is mined for durable facts in
    /// the background — the same primitive compaction uses. Backs `/new`.
    /// Returns the number of messages dropped.
    pub fn reset(
        &mut self,
        distill: bool,
    ) -> (
        usize,
        Option<tokio::sync::oneshot::Receiver<Result<(usize, provider::Usage), String>>>,
    ) {
        let head = self.head_len();
        let dropped: Vec<Message> = self.history.split_off(head);
        let n = dropped.len();
        let completion = if distill {
            self.spawn_distill(dropped)
        } else {
            None
        };
        (n, completion)
    }

    /// Fire-and-forget distillation so `/new` stays instant. The receiver lets
    /// Telegram report the result and provider cost when the background call ends.
    fn spawn_distill(
        &self,
        tail: Vec<Message>,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<(usize, provider::Usage), String>>> {
        if !self.memory.enabled() || !self.cfg.memory.distill_on_new || tail.is_empty() {
            return None;
        }
        let memory = self.memory.clone();
        let provider = self.provider.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let result = memory.distill(&provider, &tail).await;
            if let Err(e) = &result {
                crate::error!("memory distill on /new failed: {e}");
            }
            let _ = tx.send(result);
        });
        Some(rx)
    }

    /// Best-effort distillation before the process exits (SIGTERM/SIGINT).
    pub async fn distill_on_shutdown(
        &mut self,
    ) -> Option<Result<(usize, provider::Usage), String>> {
        if !self.cfg.memory.distill_on_shutdown || !self.memory.enabled() {
            return None;
        }
        let head = self.head_len();
        let tail: Vec<Message> = self.history[head.min(self.history.len())..].to_vec();
        Some(self.memory.distill(&self.provider, &tail).await)
    }

    /// Force a compaction now, outside the token threshold. Backs `/compact`.
    /// Returns `(before, after)` message counts and the usage of the
    /// summarization call, so the Telegram layer can show what it cost.
    pub async fn compact_now(&mut self) -> Result<(usize, usize, provider::Usage), String> {
        let before = self.history.len();
        let head = self.head_len();
        let (_, usage) = compact::compact(&self.provider, &mut self.history, head).await?;
        Ok((before, self.history.len(), usage))
    }

    // --- thin accessors used by the Telegram command surface -------------

    pub fn memory_status(&self) -> String {
        self.memory.status()
    }

    pub fn memory_off(&self) -> bool {
        !self.memory.enabled()
    }

    // --- model switching (`/model`) --------------------------------------

    /// The model this session is currently using (may differ from the
    /// `THEGAN_MODEL` the process started with, after `/model`).
    pub fn active_model(&self) -> String {
        self.cfg.model.clone()
    }

    /// Provider label of the active model.
    pub fn provider_label(&self) -> String {
        self.cfg.api.label().to_string()
    }

    /// Human-readable numbered list of `THEGAN_MODELS`, with the active model
    /// marked and annotated with its provider.
    pub fn model_list(&self) -> String {
        let mut out = String::from("Models (send /model <number> or /model <id>):\n");
        for (i, entry) in self.cfg.models.iter().enumerate() {
            let (name, api) = split_model(entry, self.base_api);
            if name == self.cfg.model {
                out.push_str(&format!(
                    "* {}. {} [{}] (active)\n",
                    i + 1,
                    name,
                    api.label()
                ));
            } else {
                out.push_str(&format!("  {}. {} [{}]\n", i + 1, name, api.label()));
            }
        }
        out.push_str("Switch persists across restarts.");
        out
    }

    /// Switch the model for this session. `arg` is a 1-based number from
    /// [`Agent::model_list`] or an exact model id. The provider may be given as
    /// `provider:model`; a bare entry keeps the provider configured for it in
    /// `THEGAN_MODELS`. Only known entries are accepted.
    pub fn set_model(&mut self, arg: &str) -> Result<String, String> {
        let arg = arg.trim();
        if arg.is_empty() {
            return Err(self.model_list());
        }
        // A number selects by position; anything else must match a listed
        // entry verbatim (with or without its provider prefix).
        let entry = match arg.parse::<usize>() {
            Ok(n) if n >= 1 && n <= self.cfg.models.len() => self.cfg.models[n - 1].clone(),
            Ok(n) => {
                return Err(format!(
                    "no model number {n} — /model lists {} entries",
                    self.cfg.models.len()
                ))
            }
            Err(_) => match self.resolve_model(arg) {
                Some(entry) => entry,
                None => {
                    return Err(format!(
                        "{arg:?} is not one of the configured models.\n{}",
                        self.model_list()
                    ))
                }
            },
        };

        let (model, api) = split_model(&entry, self.base_api);
        // Fail before touching state, so a missing key leaves the agent on the
        // model that actually works.
        let key = api
            .api_key()
            .map_err(|e| format!("cannot switch to {}: {e}", api.label()))?;
        let note = if model == self.cfg.model && api == self.cfg.api {
            "already active".to_string()
        } else {
            format!("switched to {model} [{}]", api.label())
        };
        self.cfg.api = api;
        self.cfg.api_key = key.clone();
        self.cfg.model = model.to_string();
        self.provider = Provider::new(api, &key, model);
        Ok(note)
    }

    /// Match `arg` against the configured entries, either as a full
    /// `provider:model` string or as a bare model id.
    fn resolve_model(&self, arg: &str) -> Option<String> {
        let (want, want_api) = split_model(arg, self.base_api);
        let explicit = arg.contains(':');
        self.cfg.models.iter().find_map(|entry| {
            let (name, api) = split_model(entry, self.base_api);
            let hit = if explicit {
                name == want && api == want_api
            } else {
                name == arg
            };
            hit.then(|| entry.clone())
        })
    }

    pub fn remember(&self, text: &str) -> Result<String, String> {
        let entry = self.memory.add(text, Vec::new(), "user")?;
        Ok(format!("remembered [{}]: {}", entry.id, entry.text))
    }

    pub fn forget(&self, key: &str) -> Result<String, String> {
        let n = self.memory.forget(key)?;
        Ok(format!(
            "removed {n} entr{}",
            if n == 1 { "y" } else { "ies" }
        ))
    }

    pub fn approve(&mut self) -> Result<String, String> {
        let msg = self.memory.approve()?;
        self.refresh_memory();
        Ok(msg)
    }

    pub fn reject(&self) -> Result<String, String> {
        self.memory.reject()
    }

    pub fn promote(&self, id: &str) -> Result<String, String> {
        let text = self.memory.promote(id)?;
        Ok(format!("staged for core review: {text}"))
    }

    fn exhausted(&self) -> String {
        format!(
            "reached max_turns ({}) without a final answer",
            self.cfg.max_turns
        )
    }
}

/// Split a `THEGAN_MODELS` entry into `(model, api)`. A leading recognised
/// provider name (`openrouter:`, `openai:`, `anthropic:`, `google:`) selects
/// the backend; a bare entry — including OpenRouter's `vendor/model` ids —
/// keeps `default`.
pub(crate) fn split_model(entry: &str, default: Api) -> (&str, Api) {
    if let Some((head, rest)) = entry.split_once(':') {
        if let Some(api) = Api::from_name(head) {
            return (rest.trim(), api);
        }
    }
    (entry.trim(), default)
}

/// True when the most recent user message carries inline images.
fn last_user_has_images(history: &[Message]) -> bool {
    history
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .and_then(|m| m.content.as_ref())
        .is_some_and(Content::has_images)
}

/// Drop the image parts from the most recent user message, keeping its text.
fn strip_user_images(history: &mut [Message]) {
    if let Some(m) = history.iter_mut().rev().find(|m| m.role == "user") {
        if let Some(Content::Parts(parts)) = &mut m.content {
            parts.retain(|p| matches!(p, Part::Text(_)));
        }
    }
}

/// Heuristic: does this provider error mean it cannot accept image input?
fn looks_like_vision_error(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("image") || e.contains("vision") || e.contains("modality")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MemoryConfig;
    use crate::tools::ToolRegistry;

    fn cfg(models: &[&str], model: &str) -> Config {
        Config {
            telegram_token: "TEST".into(),
            api: Api::OpenRouter,
            api_key: "k".into(),
            model: model.into(),
            models: models.iter().map(|m| m.to_string()).collect(),
            allowed_chat: None,
            system_prompt: String::new(),
            max_turns: 1,
            compact_threshold: 1000,
            utility_model: String::new(),
            summary_interval: 15,
            summary_first: 10,
            upload_dir: std::env::temp_dir().join("thegan-test-model"),
            vision: true,
            max_upload_bytes: 1024,
            boot_notice: false,
            job_notify: false,
            memory: MemoryConfig {
                enabled: false,
                log_enabled: false,
                dir: std::env::temp_dir().join("thegan-test-model-mem"),
                core_max_bytes: 0,
                inject_bytes: 0,
                log_max_lines: 0,
                distill_on_new: false,
                distill_on_shutdown: false,
                curate_auto: true,
            },
        }
    }

    fn agent(models: &[&str], model: &str) -> Agent {
        Agent::new(cfg(models, model), ToolRegistry::new())
    }

    /// A leading `provider:` prefix picks the backend; a bare model id keeps
    /// the default, however many slashes it has.
    #[test]
    fn split_model_reads_provider_prefix() {
        assert_eq!(
            split_model("openai:gpt-5.2", Api::OpenRouter),
            ("gpt-5.2", Api::OpenAi)
        );
        assert_eq!(
            split_model("gemini:gemini-3-pro", Api::OpenRouter),
            ("gemini-3-pro", Api::Google)
        );
        assert_eq!(
            split_model("deepseek/deepseek-v4.1-flash", Api::Google),
            ("deepseek/deepseek-v4.1-flash", Api::Google)
        );
        // An unknown prefix is part of the model id, not a provider.
        assert_eq!(
            split_model("qwen/qwen3:free", Api::OpenRouter),
            ("qwen/qwen3:free", Api::OpenRouter)
        );
    }

    #[test]
    fn model_list_marks_the_active_entry() {
        let a = agent(&["a/one", "google:b/two"], "b/two");
        let list = a.model_list();
        assert!(list.contains("* 2. b/two [google] (active)"), "{list}");
        assert!(list.contains("  1. a/one [openrouter]"), "{list}");
        assert!(list.contains("Switch persists across restarts."), "{list}");
    }

    #[test]
    fn set_model_accepts_number_and_id() {
        // The switch refuses a provider whose key is missing, so both providers
        // exercised here need a key — a bare `cargo test` shell has neither.
        std::env::set_var("GOOGLE_API_KEY", "test-key");
        std::env::set_var("OPENROUTER_API_KEY", "test-key");
        let mut a = agent(&["a/one", "google:b/two"], "a/one");
        assert_eq!(a.set_model("2").unwrap(), "switched to b/two [google]");
        assert_eq!(a.active_model(), "b/two");
        assert_eq!(a.provider_label(), "google");
        // A bare id resolves too, and the entry keeps its provider.
        assert_eq!(
            a.set_model("a/one").unwrap(),
            "switched to a/one [openrouter]"
        );
        assert_eq!(a.provider_label(), "openrouter");
        // The full prefixed form is accepted as well.
        assert_eq!(
            a.set_model("google:b/two").unwrap(),
            "switched to b/two [google]"
        );
        assert!(a.set_model("2").unwrap().contains("already active"));
    }

    #[test]
    fn set_model_rejects_unknown_and_out_of_range() {
        let mut a = agent(&["a/one"], "a/one");
        let err = a.set_model("9").unwrap_err();
        assert!(err.contains("no model number 9"), "{err}");
        let err = a.set_model("openai:gpt-5.2").unwrap_err();
        assert!(err.contains("not one of the configured models"), "{err}");
        // Unchanged after a rejected switch.
        assert_eq!(a.active_model(), "a/one");
        assert_eq!(a.provider_label(), "openrouter");
        // Empty argument falls back to the list, not an error message.
        assert!(a.set_model("").unwrap_err().contains("1. a/one"));
    }

    /// A provider whose key is missing must fail the switch loudly and leave
    /// the working model in place.
    #[test]
    fn set_model_needs_the_provider_key() {
        std::env::remove_var("OPENAI_API_KEY");
        let mut a = agent(&["a/one", "openai:gpt-5.2"], "a/one");
        let err = a.set_model("2").unwrap_err();
        assert!(err.contains("OPENAI_API_KEY"), "{err}");
        assert_eq!(a.active_model(), "a/one");
        assert_eq!(a.provider_label(), "openrouter");
    }
}
