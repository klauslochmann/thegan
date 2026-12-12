//! The agent turn loop — the heart of thegan.

mod compact;
mod provider;

pub use provider::{
    Api, Backend, Content, Message, Part, Provider, StreamState, ToolAccum, Transport, TurnFuture,
    Usage, ANTHROPIC_URL_ENV, DEBUG_DIR_ENV, ENDPOINT_ENV, GOOGLE_URL_ENV, HEADERS_ENV,
    INSECURE_TLS_ENV, OPENAI_URL_ENV, OPENROUTER_URL_ENV, REASONING_EFFORT_ENV, REASONING_ENV,
};

use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::config::Config;
use crate::cost::{self, Record};
use crate::memory::Memory;
use crate::tools::ToolRegistry;

/// Background `/new` distillation result: facts stored plus provider usage.
type DistillReceiver = tokio::sync::oneshot::Receiver<Result<(usize, provider::Usage), String>>;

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
    /// Sum of the reasoning tokens the provider reported, a part of
    /// `completion_tokens`.
    pub reasoning_tokens: u64,
    /// Set once any call in the turn reported reasoning tokens, so a model
    /// that does not report them is not shown as one that did not reason.
    pub reasoning_known: bool,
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
        // Pi's prompt carries the working directory; do the same so the model
        // knows where it is on the machine.
        let system = match std::env::current_dir() {
            Ok(dir) => format!(
                "{}\n\nCurrent working directory: {}",
                cfg.system_prompt,
                dir.display()
            ),
            Err(e) => {
                crate::debug!("current_dir failed: {e}");
                cfg.system_prompt.clone()
            }
        };
        Self::with_system_prompt(cfg, tools, system)
    }

    /// Build the agent with the system prompt exactly as given: the working
    /// directory is not appended.
    ///
    /// A host whose prompt is a contract it records and hashes — a review
    /// prompt — needs the first message to be the string it wrote, not that
    /// string plus a line the host did not author.
    pub fn with_system_prompt(cfg: Config, tools: ToolRegistry, system_prompt: String) -> Self {
        let provider = Provider::new(cfg.api, &cfg.api_key, &cfg.model);
        Self::with_provider(cfg, tools, provider, system_prompt)
    }

    /// Build the agent around a caller-supplied [`Provider`] — one built from
    /// a custom [`provider::Backend`], say a test double. The prompt is used
    /// verbatim, as in [`Agent::with_system_prompt`].
    pub fn with_provider(
        cfg: Config,
        tools: ToolRegistry,
        provider: Provider,
        system_prompt: String,
    ) -> Self {
        crate::debug!("provider: {} / {}", provider.label(), cfg.model);
        let memory = Memory::new(cfg.memory.clone());

        let mut history = vec![Message::system(&system_prompt)];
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

    /// Tool schemas: the built-ins plus `memory` when it is enabled — and
    /// offered only if the tool filter did not switch it off.
    fn specs(&self) -> Vec<Value> {
        let mut specs = self.tools.specs();
        if self.memory.enabled() && self.tools.enabled("memory") {
            specs.push(crate::memory::tool_spec());
        }
        specs
    }

    /// Run one user turn, forwarding text deltas to `on_text` and a short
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

    /// Run one turn and return only the answer. The library entry point for a
    /// host that does not want to render text or tool activity as it happens;
    /// the CLI and the Telegram service use [`Agent::run_turn_stream`] for
    /// that. Tool calls still run, and `cancel` still stops the turn at the
    /// next await point.
    pub async fn run_turn(
        &mut self,
        user_input: &str,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        self.run_turn_stream(user_input, |_| {}, |_| {}, cancel)
            .await
    }

    /// As [`run_turn_stream`], taking a fully built user [`Message`] so the
    /// Telegram layer can attach inline images and notes about saved files.
    /// If the provider rejects image input (a text-only model), the images are
    /// dropped once and the turn is retried on the text alone.
    pub async fn run_turn_stream_msg<F: FnMut(&str) + Send, G: FnMut(&str) + Send>(
        &mut self,
        user: Message,
        on_text: F,
        on_tool: G,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        self.run_turn_stream_observed(user, on_text, on_tool, |_| {}, cancel)
            .await
    }

    /// As [`run_turn_stream_msg`], with one more callback: the result of every
    /// tool call, in call order, right after it ran.
    ///
    /// A host that records what the model was *shown* — a review trace, an
    /// audit log — needs the answers, not only the calls.
    pub async fn run_turn_stream_observed<
        F: FnMut(&str) + Send,
        G: FnMut(&str) + Send,
        H: FnMut(&str) + Send,
    >(
        &mut self,
        user: Message,
        mut on_text: F,
        mut on_tool: G,
        mut on_result: H,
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
                return Err(crate::status::STOPPED.into());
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
            Self::add_reasoning(&mut stats, &usage);

            stats.tools += msg.tool_calls.as_ref().map(|c| c.len() as u32).unwrap_or(0);
            stats.elapsed_ms = started.elapsed().as_millis() as u64;
            self.last = Some(stats.clone());
            let finished = self.absorb(msg, &mut on_tool, &mut on_result, cancel);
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
        on_result: &mut (dyn FnMut(&str) + Send),
        cancel: &AtomicBool,
    ) -> Option<String> {
        let calls = match msg.tool_calls.clone() {
            Some(calls) if !calls.is_empty() => calls,
            _ => {
                let text = msg.text_content();
                self.history.push(msg);
                return Some(text);
            }
        };
        self.history.push(msg);

        // Announce every call before running any of them, so a batch reads as
        // "all of these started" instead of "one at a time".
        for call in &calls {
            // Telegram shows the raw label; the log line is a readable
            // summary (tool name plus its most telling argument).
            let label = format!(
                "{} {}",
                call.function.name,
                crate::log::snippet(&call.function.arguments, 120)
            );
            crate::info!(
                "→ {}",
                tool_activity(&call.function.name, &call.function.arguments)
            );
            on_tool(&label);
        }

        let results = run_tool_batch(&self.tools, &self.memory, &calls, cancel);
        for (call, result) in calls.iter().zip(results) {
            crate::debug!("  ↳ {} bytes returned", result.len());
            on_result(&result);
            self.history.push(Message::tool(&call.id, &result));
        }
        None
    }

    fn log_usage(&self, turn: u32, usage: provider::Usage) {
        crate::debug!(
            "turn {turn}: {} tok (prompt {}, completion {})",
            usage.total_tokens,
            usage.prompt_tokens,
            usage.completion_tokens
        );
    }

    /// Account for the cost of every model call a turn made — the turns
    /// themselves plus the status-summary calls the Telegram layer adds to
    /// `stats` before this is called. One line in `cost.jsonl`, so `/cost`
    /// reports spend without re-reading the log.
    pub fn record_turn_cost(&self, stats: &TurnStats) {
        cost::append(
            &self.cfg,
            &Record {
                ts: crate::memory::store::now_ts(),
                source: "turn".to_string(),
                provider: self.cfg.api.label().to_string(),
                model: stats.model.clone(),
                prompt_tokens: stats.prompt_tokens,
                completion_tokens: stats.completion_tokens,
                total_tokens: stats.total_tokens,
                cost: stats.cost_known.then_some(stats.cost),
                cost_known: stats.cost_known,
            },
        );
    }

    /// Account for a single background model call (compaction, distillation,
    /// curation).
    pub fn record_call(&self, source: &str, usage: &provider::Usage) {
        cost::append(
            &self.cfg,
            &Record::new(source, self.cfg.api.label(), &self.cfg.model, usage),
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
        Self::add_reasoning(stats, &usage);
    }

    fn add_reasoning(stats: &mut TurnStats, usage: &provider::Usage) {
        if let Some(reasoning) = usage.reasoning_tokens {
            stats.reasoning_tokens += reasoning;
            stats.reasoning_known = true;
        }
    }

    /// Compaction trigger with hysteresis: at the threshold, but after a
    /// compaction already ran this turn only again half a budget later.
    fn should_compact(&self, prompt_tokens: u64, compacted: bool) -> bool {
        let threshold = self.cfg.compact_threshold;
        prompt_tokens >= threshold && (!compacted || prompt_tokens >= threshold + threshold / 2)
    }

    /// Best-effort compaction: a failure is logged and the turn goes on.
    async fn maybe_compact(&mut self, tokens: u64, stats: &mut TurnStats) {
        let before = self.history.len();
        crate::info!("compacting history ({before} messages, {tokens} tok)");
        let head = self.head_len();
        let (dropped, usage) = match compact::compact(
            &self.provider,
            &mut self.history,
            head,
            self.cfg.compact_threshold,
        )
        .await
        {
            Ok(result) => result,
            Err(e) => {
                crate::error!("compaction failed (history kept): {e}");
                return;
            }
        };
        self.log_usage(0, usage);
        self.record_call("compact", &usage);
        Self::add_usage(stats, usage);
        let after = self.history.len();
        // The token count here is the summarization call's usage, not the size
        // of the rebuilt context — say so, or it reads as "and the history is
        // still that big".
        crate::info!(
            "compacted to {after} messages (summary call {} tok, ${:.6})",
            usage.total_tokens,
            usage.cost.unwrap_or(0.0)
        );
        // A summarization call that kept the whole history cannot bring the
        // context back under the threshold, so the next model call would
        // compact again — the thrashing the tail budget exists to prevent.
        if after >= before && usage.total_tokens > 0 {
            crate::warn!("compaction made no progress ({before} -> {after} messages)");
        }
        // The dropped span is the last chance to salvage durable facts.
        if !dropped.is_empty() {
            match self.memory.distill(&self.provider, &dropped).await {
                Ok((facts, usage)) => {
                    self.log_usage(0, usage);
                    self.record_call("distill", &usage);
                    // Reported once, in the dedicated "Memory distilling
                    // finished" notice; adding it to the turn stats as well
                    // would show the same dollars twice.
                    self.completed_distillations.push((facts, usage));
                }
                Err(e) => crate::error!("memory distill after compaction failed: {e}"),
            }
        }
        self.last = Some(stats.clone());
    }

    /// Drop the conversation, keeping the system prompt and the memory profile.
    /// When `distill` is set, the discarded tail is mined for durable facts in
    /// the background — the same primitive compaction uses. Backs `/new`.
    /// Returns the number of messages dropped.
    pub fn reset(&mut self, distill: bool) -> (usize, Option<DistillReceiver>) {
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
    fn spawn_distill(&self, tail: Vec<Message>) -> Option<DistillReceiver> {
        // The log must be writable: a distillation into a disabled log would be
        // a paid model call that stores nothing.
        if !self.memory.log_enabled() || !self.cfg.memory.distill_on_new || tail.is_empty() {
            return None;
        }
        let memory = self.memory.clone();
        let provider = self.provider.clone();
        let cfg = self.cfg.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let result = memory.distill(&provider, &tail).await;
            if let Ok((_, usage)) = &result {
                cost::append(
                    &cfg,
                    &Record::new("distill", cfg.api.label(), &cfg.model, usage),
                );
            }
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
        let result = self.memory.distill(&self.provider, &tail).await;
        if let Ok((_, usage)) = &result {
            self.record_call("distill", usage);
        }
        Some(result)
    }

    /// Force a compaction now, outside the token threshold. Backs `/compact`.
    /// Returns `(before, after)` message counts and the usage of the
    /// summarization call, so the Telegram layer can show what it cost.
    pub async fn compact_now(&mut self) -> Result<(usize, usize, provider::Usage), String> {
        let before = self.history.len();
        let head = self.head_len();
        let (_, usage) = compact::compact(
            &self.provider,
            &mut self.history,
            head,
            self.cfg.compact_threshold,
        )
        .await?;
        self.record_call("compact", &usage);
        Ok((before, self.history.len(), usage))
    }

    /// Distill durable facts out of the conversation tail without dropping it
    /// — what the idle timer runs after a quiet period. `last_len` is the
    /// history length at the previous idle run: only the messages that
    /// appeared since are mined, so an idle period costs one cheap call for
    /// the new exchange instead of re-reading the whole session. Returns the
    /// new history length next to the result, or `None` when memory is off or
    /// nothing has been added since.
    pub async fn distill_idle(
        &mut self,
        last_len: usize,
    ) -> Option<(usize, Result<(usize, provider::Usage), String>)> {
        if !self.memory.enabled() || !self.cfg.memory.log_enabled {
            return None;
        }
        let len = self.history.len();
        let head = self.head_len();
        let (skip, take) = idle_window(len, head, last_len);
        if take < 2 {
            return None;
        }
        let tail = self.history[head + skip..].to_vec();
        let result = self.memory.distill(&self.provider, &tail).await;
        if let Ok((_, usage)) = &result {
            self.record_call("distill", usage);
        }
        Some((len, result))
    }

    // --- thin accessors used by the Telegram command surface -------------

    pub fn memory_status(&self) -> String {
        self.memory.status()
    }

    pub fn memory_off(&self) -> bool {
        !self.memory.enabled()
    }

    /// True when the memory log is writable. `THEGAN_MEMORY=core` keeps the
    /// curated profile but switches the log off, and the writing commands must
    /// say so instead of appearing to succeed.
    pub fn memory_log_off(&self) -> bool {
        !self.memory.log_enabled()
    }

    /// Why a memory-writing command cannot run, if it cannot. Shared by both
    /// channels so `/remember` reports the same reason in Telegram and the CLI.
    pub fn memory_write_block(&self) -> Option<&'static str> {
        if self.memory_off() {
            Some("Memory is disabled (THEGAN_MEMORY=off).")
        } else if self.memory_log_off() {
            Some(
                "The memory log is disabled (THEGAN_MEMORY=core); \
                 /remember, /forget and /promote need it.",
            )
        } else {
            None
        }
    }

    /// `/cost [days]` — spend history from `cost.jsonl`.
    pub fn cost_report(&self, days: u64) -> String {
        cost_report(&self.cfg, days)
    }

    /// Conversation messages after the system/profile head. `/new` reports the
    /// same quantity, so a fresh or just-cleared session shows 0, not 1.
    fn history_len(&self) -> usize {
        self.history.len().saturating_sub(self.head_len())
    }

    /// Everything `/status` prints, as data. The Telegram poll loop keeps a
    /// copy of this so the report stays available while a turn holds the lock.
    pub fn status_view(&self, started: std::time::Instant) -> StatusView {
        StatusView {
            started: Some(started),
            model: self.cfg.model.clone(),
            provider: self.cfg.api.label().to_string(),
            history: self.history_len(),
            last: self.last.clone(),
        }
    }

    /// Where `spawn` keeps its jobs (for the `/jobs` report).
    pub fn jobs_root(&self) -> std::path::PathBuf {
        self.tools.jobs_root().to_path_buf()
    }

    /// `/status` — process uptime, last turn, active model and today's spend.
    pub fn status_report(&self, started: std::time::Instant) -> String {
        status_report(&self.cfg, &self.status_view(started))
    }

    /// `/jobs [all]` — the `spawn` job list. By default only running jobs are
    /// shown; `all` adds the finished ones (oldest first in both cases). The
    /// utility model turns each raw command into one readable line (cached per
    /// command); without it, or when the call fails, the truncated command is
    /// shown instead. Only the jobs that will be printed are described, so a
    /// default report never pays for history it does not display. The rows are
    /// snapshotted before the await so the report stays consistent, and a
    /// description call that was actually billed is named under the list.
    pub async fn jobs_report(&self, all: bool) -> String {
        crate::tools::spawn::report(&self.cfg, self.tools.jobs_root(), all).await
    }

    /// `/mcp` — per-server transport, tool count and connection state.
    #[cfg(feature = "mcp")]
    pub fn mcp_report(&self) -> String {
        mcp_report(self.tools.mcp_health().as_deref())
    }

    /// A live handle to the MCP pool, so Telegram can answer `/mcp` without
    /// waiting for the agent lock. `None` means no usable pool was configured.
    #[cfg(feature = "mcp")]
    pub(crate) fn mcp_pool(&self) -> Option<std::sync::Arc<crate::tools::mcp::Pool>> {
        self.tools.mcp_pool()
    }

    /// Provider used by the service's own background tasks (idle curation),
    /// built from the live model choice.
    pub fn provider(&self) -> Provider {
        self.provider.clone()
    }

    /// Model a background task should bill against.
    pub fn model(&self) -> &str {
        &self.cfg.model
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
        if self.cfg.persist_model {
            out.push_str("Switch persists across restarts.");
        } else {
            out.push_str("Switch applies to this CLI session only.");
        }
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

/// `/mcp` — the server report, or a line naming the two ways it can be empty.
#[cfg(feature = "mcp")]
pub fn mcp_report(health: Option<&str>) -> String {
    match health {
        Some(text) => text.to_string(),
        // `THEGAN_MCP_SERVERS` is either unset or set but unusable — saying
        // "none configured" for a broken value sent the reader looking in the
        // wrong place, so the environment is checked once more here.
        None if crate::tools::mcp::Pool::configured_from_env() => {
            "MCP servers are configured in THEGAN_MCP_SERVERS, but none could be started \u{2014} \
             check the value and the journal."
                .to_string()
        }
        None => "No MCP servers are configured (THEGAN_MCP_SERVERS).".to_string(),
    }
}

/// What `/status` needs to know. Kept separate from [`Agent`] so the Telegram
/// service can mirror it and answer the read-only commands while a turn holds
/// the agent lock — `/status` changes nothing, so "busy" is the wrong answer.
#[derive(Debug, Clone, Default)]
pub struct StatusView {
    pub started: Option<std::time::Instant>,
    pub model: String,
    pub provider: String,
    pub history: usize,
    pub last: Option<TurnStats>,
}

/// `/status` — uptime, active model, last turn, history size and today's spend.
/// Pure function of the config and the view, so both channels print the same
/// thing (and the Telegram mirror can render it without the agent lock).
pub fn status_report(cfg: &Config, view: &StatusView) -> String {
    let up = view.started.map(|s| s.elapsed().as_secs()).unwrap_or(0);
    let (today, unknown) = crate::cost::today(&cfg.memory.dir);
    let last = match view.last.as_ref() {
        Some(s) => format!(
            "{:.1}s, {} call(s), {} tok",
            s.elapsed_ms as f64 / 1000.0,
            s.calls,
            s.total_tokens
        ),
        None => "no turn yet".to_string(),
    };
    format!(
        "Uptime: {}h{}m | pid {}\nModel: {} [{}]\nLast turn: {}\nHistory: {} message(s)\n{}",
        up / 3600,
        (up % 3600) / 60,
        std::process::id(),
        view.model,
        view.provider,
        last,
        view.history,
        spend_line(cfg, today, unknown)
    )
}

/// `/cost [days]` — spend history from `cost.jsonl`, plus today's spend against
/// the budget when one is configured.
pub fn cost_report(cfg: &Config, days: u64) -> String {
    let mut out = crate::cost::report(&cfg.memory.dir, days);
    let (today, unknown) = crate::cost::today(&cfg.memory.dir);
    out.push('\n');
    out.push_str(&spend_line(cfg, today, unknown));
    out
}

/// The "today" line both `/status` and `/cost` end with. The day boundary is
/// UTC — cost records are stamped in UTC, so a local-day figure would not match
/// the log. Saying so beats a silently surprising number.
fn spend_line(cfg: &Config, today: f64, unknown: usize) -> String {
    let mut line = format!("Today (UTC): {}", crate::cost::usd(today));
    if let Some(budget) = cfg.daily_budget {
        line.push_str(&format!(" of {} budget", crate::cost::usd(budget)));
    }
    if unknown > 0 {
        line.push_str(" (plus unpriced calls)");
    }
    line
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

/// Run the tool calls of one assistant message with the batch's parallelism.
///
/// A model that batches independent work — five reads, three greps, a couple of
/// commands — gets them executed on separate threads, so the batch costs the
/// time of the slowest call instead of the sum. The results still come back in
/// the order the model issued them, so the conversation it sees next is exactly
/// the same as if the calls had run one after another.
///
/// File mutations (`edit`, `write`) are the exception: a read-modify-write must
/// not interleave with another one on the same file, so those run one at a
/// time, in call order. Everything else — including concurrent `bash` — is
/// fully parallel.
fn run_tool_batch(
    tools: &ToolRegistry,
    memory: &Memory,
    calls: &[provider::ToolCall],
    cancel: &AtomicBool,
) -> Vec<String> {
    // The tools block on process waits and file IO, so the worker that runs
    // this must hand its queue to its siblings first, exactly as the
    // sequential path did. Only a multi-thread runtime has that hand-off.
    if tokio::runtime::Handle::try_current()
        .map(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        .unwrap_or(false)
    {
        tokio::task::block_in_place(|| tool_batch(tools, memory, calls, cancel))
    } else {
        tool_batch(tools, memory, calls, cancel)
    }
}

/// Whether a tool writes to the filesystem and must not run concurrently with
/// another write.
fn is_file_mutation(name: &str) -> bool {
    matches!(name, "write" | "edit")
}

/// The actual fan-out. `std::thread::scope` borrows `calls`, the registry and
/// the memory store directly — no `Arc`, no `'static` — and joins every thread
/// before it returns, so a panic in one tool cannot outlive the batch.
fn tool_batch(
    tools: &ToolRegistry,
    memory: &Memory,
    calls: &[provider::ToolCall],
    cancel: &AtomicBool,
) -> Vec<String> {
    let mut results: Vec<Option<String>> = (0..calls.len()).map(|_| None).collect();
    std::thread::scope(|scope| {
        let mut parallel = Vec::with_capacity(calls.len());
        for (index, call) in calls.iter().enumerate() {
            if is_file_mutation(&call.function.name) {
                continue;
            }
            parallel.push((
                index,
                scope.spawn(|| {
                    dispatch_tool(
                        tools,
                        memory,
                        &call.function.name,
                        &call.function.arguments,
                        cancel,
                    )
                }),
            ));
        }
        // Mutations run here, in call order, while the calls above are still in
        // flight. Join both groups; a panicking tool becomes an error result
        // for the model instead of taking the turn down.
        for (index, handle) in parallel {
            results[index] = Some(
                handle
                    .join()
                    .unwrap_or_else(|_| "error: tool panicked".to_string()),
            );
        }
        for (index, call) in calls.iter().enumerate() {
            if is_file_mutation(&call.function.name) {
                results[index] = Some(dispatch_tool(
                    tools,
                    memory,
                    &call.function.name,
                    &call.function.arguments,
                    cancel,
                ));
            }
        }
    });
    results
        .into_iter()
        .map(|result| result.unwrap_or_else(|| "error: tool produced no result".to_string()))
        .collect()
}

/// Run one tool by name, routing `memory` to the memory layer. Called on the
/// thread that runs the tool, so it must not touch the tokio runtime.
fn dispatch_tool(
    tools: &ToolRegistry,
    memory: &Memory,
    name: &str,
    args: &str,
    cancel: &AtomicBool,
) -> String {
    if name == "memory" {
        if !tools.enabled("memory") {
            return "error: tool 'memory' is switched off".to_string();
        }
        return memory.call(args);
    }
    tools.call(name, args, cancel)
}

/// Human-readable one-line tool activity for logs and the CLI: the tool name
/// plus its most telling argument (a shell command, path or query) instead of
/// raw JSON. The Telegram status still uses the compact raw label.
fn tool_activity(name: &str, args_json: &str) -> String {
    let parsed = serde_json::from_str::<Value>(args_json).ok();
    // `read` selects a line window, and a log line that names only the file
    // hides which part of it the model was shown, so print the range.
    if name == "read" {
        if let Some(window) = read_window(parsed.as_ref()) {
            return window;
        }
    }
    // `grep` carries two telling arguments; the generic formatter below can
    // name only one (the path), which drops what was actually searched for.
    if name == "grep" {
        if let Some(line) = grep_activity(parsed.as_ref()) {
            return line;
        }
    }
    let arg = parsed.as_ref().and_then(|v| {
        let obj = v.as_object()?;
        [
            "command", "path", "query", "pattern", "content", "text", "url",
        ]
        .iter()
        .find_map(|k| obj.get(*k).and_then(|x| x.as_str()))
        .map(str::to_string)
    });
    // An MCP tool carries a namespaced name; the log line reads better with
    // `server/tool` than with the raw `mcp__server__tool`.
    #[cfg(feature = "mcp")]
    let name = match crate::tools::mcp::split_exposed(name) {
        Some((server, tool)) => format!("mcp {server}/{tool}"),
        None => name.to_string(),
    };
    #[cfg(not(feature = "mcp"))]
    let name = name.to_string();
    match arg {
        Some(s) if !s.is_empty() => format!("{name}: {}", crate::log::snippet(&s, 100)),
        _ => format!("{name} {}", crate::log::snippet(args_json, 100)),
    }
}

/// The `read` window as a log line: `read: path:120-179` for a bounded page,
/// `read: path:120-` for a page to the end of the file, and `read: path` for
/// the whole file. `None` when there is no usable path, so the generic
/// formatter reports a malformed call instead.
fn read_window(v: Option<&Value>) -> Option<String> {
    let v = v?;
    let path = v
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())?;
    let offset = v.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1);
    let limit = v.get("limit").and_then(Value::as_u64).filter(|l| *l > 0);
    let window = match (offset, limit) {
        (1, None) => path.to_string(),
        (1, Some(l)) => format!("{path}:1-{l}"),
        (o, Some(l)) => format!("{path}:{o}-{}", o.saturating_add(l - 1)),
        (o, None) => format!("{path}:{o}-"),
    };
    Some(format!("read: {window}"))
}

/// The `grep` log line: the pattern, and the scope it was searched in.
/// `grep: pattern in path` when a path is given (`.` is the default scope and
/// is left out), `grep: pattern` otherwise. `None` when there is no pattern,
/// so the generic formatter reports a malformed call instead.
fn grep_activity(v: Option<&Value>) -> Option<String> {
    let v = v?;
    let pattern = v
        .get("pattern")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())?;
    let path = v
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty() && *p != ".");
    let mut line = format!("grep: {}", crate::log::snippet(pattern, 80));
    if let Some(path) = path {
        line.push_str(" in ");
        line.push_str(path);
    }
    Some(line)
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

/// Which messages an idle distillation should read: everything after the mark
/// left by the previous idle run, clamped to the conversation tail. Returns
/// `(skip, count)` inside the tail. A compaction can shrink the history below
/// the mark, which makes it meaningless — then the whole tail is mined again.
fn idle_window(len: usize, head: usize, last_len: usize) -> (usize, usize) {
    let tail_len = len.saturating_sub(head);
    let base = if len < last_len { head } else { last_len };
    let done = base.saturating_sub(head).min(tail_len);
    (done, tail_len - done)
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
            persist_model: true,
            allowed_chat: None,
            system_prompt: String::new(),
            language: "en".into(),
            max_turns: 1,
            context_window: None,
            compact_at_set: false,
            compact_threshold: 1000,
            utility_model: String::new(),
            summary_interval: 15,
            summary_first: 10,
            upload_dir: std::env::temp_dir().join("thegan-test-model"),
            vision: true,
            max_upload_bytes: 1024,
            send_chat: None,
            max_send_bytes: 1024,
            boot_notice: false,
            job_notify: false,
            daily_budget: None,
            cost_max_lines: 1000,
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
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
        let jobs = cfg(models, model).memory.dir.join("jobs");
        Agent::new(cfg(models, model), ToolRegistry::new(jobs))
    }

    /// `/status` is rendered from the mirrored view, so the two callers (the
    /// live agent and the poll loop's copy) must agree — and the day boundary
    /// is labelled, because cost records are stamped in UTC.
    #[test]
    fn status_report_is_rendered_from_the_view() {
        let c = cfg(&["m"], "m");
        let view = StatusView {
            started: None,
            model: "m".into(),
            provider: "openrouter".into(),
            history: 7,
            last: None,
        };
        let text = status_report(&c, &view);
        assert!(text.contains("Model: m [openrouter]"), "{text}");
        assert!(text.contains("History: 7 message(s)"), "{text}");
        assert!(text.contains("Today (UTC):"), "{text}");
        assert!(crate::agent::cost_report(&c, 7).contains("Today (UTC):"));
    }

    /// A finished turn lands in the cost log with its real numbers, and an
    /// unpriced call stays `cost_known: false` instead of a silent zero.
    #[test]
    fn a_turn_is_written_to_the_cost_log() {
        let dir = std::env::temp_dir().join(format!("thegan-cost-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut c = cfg(&["m"], "m");
        c.memory.dir = dir.clone();
        let a = Agent::new(c, ToolRegistry::new(dir.join("jobs")));

        let mut stats = TurnStats {
            model: "m".into(),
            calls: 1,
            tools: 0,
            context_tokens: 10,
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            cost: 0.0042,
            cost_known: true,
            reasoning_tokens: 0,
            reasoning_known: false,
            elapsed_ms: 1000,
        };
        a.record_turn_cost(&stats);
        stats.cost = 0.0;
        stats.cost_known = false;
        a.record_turn_cost(&stats);

        let recs = crate::cost::read(&dir);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].source, "turn");
        assert_eq!(recs[0].model, "m");
        assert_eq!(recs[0].total_tokens, 120);
        assert_eq!(recs[0].cost, Some(0.0042));
        assert!(recs[0].cost_known);
        assert_eq!(recs[1].cost, None);
        assert!(!recs[1].cost_known);

        // The same file backs the "today" figure the footer shows.
        let (today, unknown) = cost::today(&a.cfg.memory.dir);
        assert!((today - 0.0042).abs() < 1e-9, "{today}");
        assert_eq!(unknown, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The idle mark only ever covers messages the last idle run really saw:
    /// new messages are mined, a compaction (which drops history below the
    /// mark) resets it to the whole tail, and a quiet period after an
    /// unchanged tail mines nothing.
    #[test]
    fn idle_window_tracks_the_tail() {
        // head 1 (system + profile), 4 tail messages, nothing mined yet.
        assert_eq!(idle_window(5, 1, 0), (0, 4));
        // Mark at 5: everything up to it is known, 2 new messages follow.
        assert_eq!(idle_window(7, 1, 5), (4, 2));
        // Nothing new since the last run.
        assert_eq!(idle_window(5, 1, 5).1, 0);
        // Compaction shrank the history to head+2: the mark is meaningless,
        // so the whole tail is mined again rather than skipping messages.
        assert_eq!(idle_window(3, 1, 9), (0, 2));
        // Only the head left: nothing to do.
        assert_eq!(idle_window(1, 1, 0).1, 0);
        // A mark below the head cannot produce a negative window.
        assert_eq!(idle_window(4, 2, 1), (0, 2));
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
    fn cli_model_list_is_session_only() {
        let mut c = cfg(&["a/one"], "a/one");
        c.persist_model = false;
        let jobs = c.memory.dir.join("jobs");
        let a = Agent::new(c, ToolRegistry::new(jobs));
        let list = a.model_list();
        assert!(list.contains("CLI session only"), "{list}");
        assert!(!list.contains("persists across restarts"), "{list}");
    }

    #[test]
    fn memory_write_block_names_the_actual_mode() {
        let mut c = cfg(&["m"], "m");
        let jobs = c.memory.dir.join("jobs");
        let a = Agent::new(c.clone(), ToolRegistry::new(jobs.clone()));
        assert!(a.memory_write_block().is_some_and(|m| m.contains("off")));

        c.memory.enabled = true;
        c.memory.log_enabled = false;
        let a = Agent::new(c.clone(), ToolRegistry::new(jobs.clone()));
        assert!(a.memory_write_block().is_some_and(|m| m.contains("core")));

        c.memory.log_enabled = true;
        let a = Agent::new(c, ToolRegistry::new(jobs));
        assert!(a.memory_write_block().is_none());
    }

    #[test]
    fn status_history_excludes_the_system_head() {
        let c = cfg(&["m"], "m");
        let jobs = c.memory.dir.join("jobs");
        let mut a = Agent::new(c, ToolRegistry::new(jobs));
        assert_eq!(a.status_view(std::time::Instant::now()).history, 0);
        a.history.push(Message::user("hello"));
        assert_eq!(a.status_view(std::time::Instant::now()).history, 1);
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

    fn tool_call(name: &str, args: serde_json::Value) -> provider::ToolCall {
        provider::ToolCall {
            id: format!("call_{name}_{}", args),
            kind: "function".into(),
            function: provider::FunctionCall {
                name: name.into(),
                arguments: args.to_string(),
            },
            signature: None,
        }
    }

    /// The `read` log line names the line window, so a trace shows which part
    /// of a file the model was shown, not only the file.
    #[test]
    fn a_read_activity_line_names_the_line_window() {
        use super::tool_activity;
        assert_eq!(
            tool_activity("read", r#"{"path":"src/a.rs","offset":120,"limit":60}"#),
            "read: src/a.rs:120-179"
        );
        assert_eq!(
            tool_activity("read", r#"{"path":"src/a.rs","offset":120}"#),
            "read: src/a.rs:120-"
        );
        assert_eq!(
            tool_activity("read", r#"{"path":"src/a.rs","limit":60}"#),
            "read: src/a.rs:1-60"
        );
        assert_eq!(
            tool_activity("read", r#"{"path":"src/a.rs"}"#),
            "read: src/a.rs"
        );
        // A call without a path falls back to the generic formatter.
        assert!(tool_activity("read", "{}").starts_with("read"));
    }

    /// The `grep` log line names the pattern, not only its scope.
    #[test]
    fn a_grep_activity_line_keeps_the_pattern() {
        use super::tool_activity;
        assert_eq!(
            tool_activity("grep", r#"{"pattern":"check_hop","path":"src"}"#),
            "grep: check_hop in src"
        );
        assert_eq!(
            tool_activity("grep", r#"{"pattern":"check_hop"}"#),
            "grep: check_hop"
        );
        // `.` is the default scope and is left out.
        assert_eq!(
            tool_activity("grep", r#"{"pattern":"fn run","path":"."}"#),
            "grep: fn run"
        );
        // A call without a pattern falls back to the generic formatter.
        assert!(tool_activity("grep", "{}").starts_with("grep"));
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("thegan-batch-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Two independent calls in one message must overlap: each waits for the
    /// other's marker, so a sequential batch would time the first one out.
    #[test]
    fn a_batch_runs_independent_calls_at_the_same_time() {
        let dir = scratch("parallel");
        let marker = |mine: &std::path::Path, theirs: &std::path::Path| {
            format!(
                "touch {mine}; n=0; while [ $n -lt 50 ]; do if [ -e {theirs} ]; then echo ok; exit 0; fi; n=$((n+1)); sleep 0.1; done; echo timed-out; exit 1",
                mine = mine.display(),
                theirs = theirs.display()
            )
        };
        let (a, b) = (dir.join("a"), dir.join("b"));
        let calls = vec![
            tool_call("bash", serde_json::json!({"command": marker(&a, &b)})),
            tool_call("bash", serde_json::json!({"command": marker(&b, &a)})),
        ];
        let registry = ToolRegistry::new(dir.join("jobs"));
        let memory = Memory::new(cfg(&["m"], "m").memory);
        let results = run_tool_batch(&registry, &memory, &calls, &AtomicBool::new(false));
        assert!(results[0].contains("ok"), "{results:?}");
        assert!(results[1].contains("ok"), "{results:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Results come back in the order the model issued the calls, whatever
    /// order the threads happened to finish in.
    #[test]
    fn a_batch_keeps_the_order_the_model_asked_in() {
        let dir = scratch("order");
        let calls = vec![
            tool_call(
                "bash",
                serde_json::json!({"command": "sleep 0.3; echo first"}),
            ),
            tool_call("bash", serde_json::json!({"command": "echo second"})),
            tool_call("bash", serde_json::json!({"command": "echo third"})),
        ];
        let registry = ToolRegistry::new(dir.join("jobs"));
        let memory = Memory::new(cfg(&["m"], "m").memory);
        let results = run_tool_batch(&registry, &memory, &calls, &AtomicBool::new(false));
        assert!(results[0].contains("first"), "{results:?}");
        assert!(results[1].contains("second"), "{results:?}");
        assert!(results[2].contains("third"), "{results:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two edits to one file in one message are a read-modify-write pair: run
    /// out of order, the second would not find its text. The batch keeps the
    /// order, so the file ends where the model intended.
    #[test]
    fn file_mutations_in_one_batch_keep_call_order() {
        let dir = scratch("mutations");
        let path = dir.join("f.txt");
        std::fs::write(&path, "1\n").unwrap();
        let file = path.to_str().unwrap();
        let calls = vec![
            tool_call(
                "edit",
                serde_json::json!({"path": file, "old": "1", "new": "2"}),
            ),
            tool_call(
                "edit",
                serde_json::json!({"path": file, "old": "2", "new": "3"}),
            ),
        ];
        let registry = ToolRegistry::new(dir.join("jobs"));
        let memory = Memory::new(cfg(&["m"], "m").memory);
        let results = run_tool_batch(&registry, &memory, &calls, &AtomicBool::new(false));
        assert!(
            results.iter().all(|r| r.starts_with("edited")),
            "{results:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "3\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tool that panics must not take the turn (or the threads) down with
    /// it; the model gets an error result instead. `memory` routed through a
    /// poisoned path is hard to force, so this uses an unknown tool, which is
    /// the same "error string, no panic" contract.
    #[test]
    fn a_bad_call_in_a_batch_does_not_sink_the_others() {
        let dir = scratch("errors");
        let calls = vec![
            tool_call("nope", serde_json::json!({})),
            tool_call("bash", serde_json::json!({"command": "echo alive"})),
        ];
        let registry = ToolRegistry::new(dir.join("jobs"));
        let memory = Memory::new(cfg(&["m"], "m").memory);
        let results = run_tool_batch(&registry, &memory, &calls, &AtomicBool::new(false));
        assert!(results[0].starts_with("error:"), "{results:?}");
        assert!(results[1].contains("alive"), "{results:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
