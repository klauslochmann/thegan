//! Two-tier long-term memory.
//!
//! - **core** (`core.md`): a small, curated profile that is injected into the
//!   system prompt every turn — always visible, always cheap.
//! - **log** (`log.jsonl`): an append-only, searchable store of episodic
//!   facts, pulled in only on demand via the `memory` tool.
//!
//! The core is *never* rewritten automatically; distillation and `/new` stage
//! proposals into `core.proposed.md`, which the `--curate` job folds back into
//! the profile. This keeps the always-injected layer from drifting or being
//! poisoned by whatever the model happened to see.
//!
//! No new dependencies: files, `serde_json` and one model call per
//! distillation/curation event.

pub mod store;

use serde::Deserialize;

use crate::agent::{Message, Provider};
use crate::config::MemoryConfig;
use store::Entry;

/// The memory store. Cheap to clone: it is just a path plus the cached core.
#[derive(Clone)]
pub struct Memory {
    cfg: MemoryConfig,
    core: String,
}

impl Memory {
    pub fn new(cfg: MemoryConfig) -> Self {
        let core = if cfg.enabled {
            store::read_core(&cfg.dir)
        } else {
            String::new()
        };
        Self { cfg, core }
    }

    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    /// Re-read the core profile from disk if it changed (call at turn start).
    pub fn refresh(&mut self) {
        if self.cfg.enabled {
            self.core = store::read_core(&self.cfg.dir);
        }
    }

    /// The core profile as a system message, wrapped and capped. `None` when
    /// memory is disabled or the profile is empty.
    pub fn core_message(&self) -> Option<Message> {
        if !self.cfg.enabled || self.core.trim().is_empty() {
            return None;
        }
        let body = cap(&self.core, self.cfg.inject_bytes);
        Some(Message::system(&format!(
            "[memory/core]\n{body}\n[/memory/core]"
        )))
    }

    /// Search the episodic log (newest first).
    pub fn search(&self, query: &str, limit: usize) -> Vec<Entry> {
        let entries = store::read_log(&self.cfg.dir);
        store::search(&entries, query, limit)
    }

    /// Append a durable fact, skipping an exact duplicate seen recently.
    pub fn add(&self, text: &str, tags: Vec<String>, src: &str) -> Result<Entry, String> {
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err("empty memory text".into());
        }
        let norm = store::normalize(&text);
        let recent = store::read_log(&self.cfg.dir);
        if let Some(existing) = recent
            .iter()
            .rev()
            .take(200)
            .find(|e| store::normalize(&e.text) == norm)
        {
            return Ok(existing.clone());
        }
        let entry = Entry {
            id: store::short_id(&format!("{}|{}", store::now_ts(), text)),
            ts: store::now_ts(),
            text,
            tags,
            src: src.to_string(),
            pinned: false,
        };
        store::append_log(&self.cfg.dir, &entry)?;
        Ok(entry)
    }

    /// Remove entries matching an id or a substring. Returns how many went.
    pub fn forget(&self, key: &str) -> Result<usize, String> {
        let entries = store::read_log(&self.cfg.dir);
        let key_l = key.to_lowercase();
        let (keep, drop): (Vec<_>, Vec<_>) = entries
            .into_iter()
            .partition(|e| e.id != key && !e.text.to_lowercase().contains(&key_l));
        let n = drop.len();
        if n > 0 {
            store::write_log(&self.cfg.dir, &keep)?;
        }
        Ok(n)
    }

    /// Set the pinned flag of one entry by id.
    pub fn pin(&self, id: &str, pinned: bool) -> Result<bool, String> {
        let mut entries = store::read_log(&self.cfg.dir);
        let mut found = false;
        for e in &mut entries {
            if e.id == id {
                e.pinned = pinned;
                found = true;
            }
        }
        if found {
            store::write_log(&self.cfg.dir, &entries)?;
        }
        Ok(found)
    }

    /// Move one entry out of the log and into the core proposal file.
    pub fn promote(&self, id: &str) -> Result<String, String> {
        let mut entries = store::read_log(&self.cfg.dir);
        let idx = entries
            .iter()
            .position(|e| e.id == id)
            .ok_or_else(|| format!("no entry with id {id}"))?;
        let entry = entries.remove(idx);
        store::append_proposed(
            &self.cfg.dir,
            &format!("- {} (from log {})", entry.text, entry.ts),
        )?;
        store::write_log(&self.cfg.dir, &entries)?;
        Ok(entry.text)
    }

    /// Human-readable status for `/memory`.
    pub fn status(&self) -> String {
        if !self.cfg.enabled {
            return "Memory is disabled (THEGAN_MEMORY=off).".to_string();
        }
        let entries = store::read_log(&self.cfg.dir);
        let pinned = entries.iter().filter(|e| e.pinned).count();
        let proposals = store::read_proposed(&self.cfg.dir);
        let proposal_lines = proposals.lines().filter(|l| !l.trim().is_empty()).count();
        let core = if self.core.trim().is_empty() {
            "(core profile empty)".to_string()
        } else {
            cap(self.core.trim(), 2500)
        };
        format!(
            "Memory @ {}\n\n--- core profile ({} B) ---\n{}\n\n--- log: {} entries, {} pinned; {} proposal(s) staged ---",
            self.cfg.dir.display(),
            self.core.len(),
            core,
            entries.len(),
            pinned,
            proposal_lines
        )
    }

    /// Extract durable facts from a conversation tail and append them to the
    /// log (core suggestions are staged for review). Backs compaction, `/new`
    /// and shutdown. One model call, cheap: the tail is capped.
    pub async fn distill(&self, provider: &Provider, tail: &[Message]) -> Result<usize, String> {
        if !self.cfg.enabled || !self.cfg.log_enabled {
            return Ok(0);
        }
        let convo = render_convo(tail);
        if convo.trim().len() < 40 {
            return Ok(0);
        }
        let prompt = format!(
            "Read this conversation excerpt and extract DURABLE memory.\n\
             Reply with JSON only — no prose, no code fences:\n\
             {{\"facts\":[{{\"text\":\"...\",\"tags\":[\"...\"]}}],\"core\":[\"...\"]}}\n\
             facts: new, durable, non-obvious items about the user, their machines, projects or preferences.\n\
             core: only very stable, high-value entries that belong in an always-visible profile.\n\
             Write every fact and every core entry in English, regardless of the language\n\
             of the excerpt.\n\
             Use empty arrays when there is nothing. Never repeat anything already in the known profile.\n\n\
             Known profile:\n{}\n\nExcerpt:\n{}",
            self.core.trim(),
            cap(&convo, 8_000)
        );
        let request = vec![
            Message::system("You extract durable memory as strict JSON."),
            Message::user(&prompt),
        ];
        let (msg, _) = provider.complete(&request, &[]).await?;
        let raw = msg.content.unwrap_or_default();
        let cleaned = extract_json(&raw).to_string();
        let parsed: DistillOut =
            serde_json::from_str(&cleaned).map_err(|e| format!("distill parse: {e}"))?;

        let mut added = 0usize;
        for fact in parsed.facts {
            if fact.text.trim().is_empty() {
                continue;
            }
            match self.add(&fact.text, fact.tags, "auto") {
                Ok(_) => added += 1,
                Err(e) => crate::error!("memory add failed: {e}"),
            }
        }
        let core_proposals = parsed.core.len();
        for line in parsed.core {
            let line = line.trim();
            if !line.is_empty() {
                let _ = store::append_proposed(&self.cfg.dir, &format!("- {line}"));
            }
        }
        if added > 0 || core_proposals > 0 {
            crate::info!("memory: distilled {added} fact(s), staged proposals");
        }
        Ok(added)
    }

    /// True when there are staged proposals worth folding into the profile.
    /// Lets the `--curate` job run cheaply on a tight schedule: it exits before
    /// spending a model call when nothing has been staged.
    pub fn needs_curation(&self) -> bool {
        self.cfg.enabled && !store::read_proposed(&self.cfg.dir).trim().is_empty()
    }

    /// Fold the log + staged proposals into a fresh core profile.
    /// Backs `thegan --curate` (a systemd job). One model call.
    pub async fn curate(&self, provider: &Provider) -> Result<String, String> {
        if !self.cfg.enabled {
            return Err("memory is disabled".into());
        }
        let entries = store::read_log(&self.cfg.dir);
        let proposals = store::read_proposed(&self.cfg.dir);
        if entries.is_empty() && proposals.trim().is_empty() {
            return Ok("nothing to curate".into());
        }
        let mut material = String::new();
        if !proposals.trim().is_empty() {
            material.push_str("Staged proposals:\n");
            material.push_str(&proposals);
            material.push('\n');
        }
        material.push_str("Recent log:\n");
        for e in entries.iter().rev().take(200).rev() {
            material.push_str(&format!("- {} ({})\n", e.text, e.ts));
        }
        let budget = self.cfg.core_max_bytes.min(6_000);
        let prompt = format!(
            "Rewrite the curated memory profile. Markdown, `##` sections, `-` bullets.\n\
             Keep it dense and under {budget} bytes. Merge duplicates, drop trivia, keep durable \
             facts about the user, their machines, projects and preferences.\n\
             Output the new profile only — no prose, no code fences.\n\n\
             Current profile:\n{}\n\n{material}",
            self.core.trim()
        );
        let request = vec![
            Message::system("You curate a long-term memory profile."),
            Message::user(&prompt),
        ];
        let (msg, _) = provider.complete(&request, &[]).await?;
        let raw = msg.content.unwrap_or_default();
        let mut new_core = extract_json_profile(&raw);
        if new_core.is_empty() {
            return Err("curation produced an empty profile; keeping the old one".into());
        }
        if new_core.len() > self.cfg.core_max_bytes {
            new_core = cap(&new_core, self.cfg.core_max_bytes);
        }
        store::write_core(&self.cfg.dir, &new_core)?;
        store::clear_proposed(&self.cfg.dir)?;
        Ok(format!(
            "core.md rewritten ({} B) from {} log entries + {} proposals",
            new_core.len(),
            entries.len(),
            proposals.lines().filter(|l| !l.trim().is_empty()).count()
        ))
    }

    /// Rotate the log: keep the newest `log_max_lines` plus everything pinned,
    /// move the overflow to `log.1.jsonl`. Best effort, called at startup and
    /// by `--curate`.
    pub fn maintain(&self) -> Result<(), String> {
        if !self.cfg.enabled || !self.cfg.log_enabled {
            return Ok(());
        }
        let entries = store::read_log(&self.cfg.dir);
        if entries.len() <= self.cfg.log_max_lines {
            return Ok(());
        }
        let (pinned, mut rest): (Vec<_>, Vec<_>) = entries.into_iter().partition(|e| e.pinned);
        let keep = self.cfg.log_max_lines.saturating_sub(pinned.len());
        if rest.len() <= keep {
            return Ok(());
        }
        let split = rest.len() - keep;
        let archived: Vec<Entry> = rest.drain(..split).collect();
        store::append_archive(&self.cfg.dir, &archived)?;
        let mut kept = pinned;
        kept.append(&mut rest);
        kept.sort_by(|a, b| a.ts.cmp(&b.ts));
        store::write_log(&self.cfg.dir, &kept)?;
        crate::info!("memory: rotated {} entries to log.1.jsonl", archived.len());
        Ok(())
    }

    /// Execute the model-facing `memory` tool.
    pub fn call(&self, args: &str) -> String {
        if !self.cfg.enabled {
            return "error: memory is disabled (THEGAN_MEMORY=off)".into();
        }
        let value: serde_json::Value = match serde_json::from_str(args) {
            Ok(v) => v,
            Err(e) => return format!("error: invalid JSON arguments: {e}"),
        };
        let action = value.get("action").and_then(|x| x.as_str()).unwrap_or("");
        let limit = value.get("limit").and_then(|x| x.as_u64()).unwrap_or(10) as usize;
        let arg = |k: &str| value.get(k).and_then(|x| x.as_str()).unwrap_or("");
        match action {
            "search" => {
                let q = arg("query");
                if q.is_empty() {
                    return "error: 'query' is required".into();
                }
                let hits = self.search(q, limit.min(50));
                if hits.is_empty() {
                    return format!("(no memory matching '{q}')");
                }
                hits.iter()
                    .map(|e| format!("[{}] {} {}", e.id, e.ts, e.text))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            "add" => {
                let tags = value
                    .get("tags")
                    .and_then(|x| x.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                match self.add(arg("text"), tags, "model") {
                    Ok(e) => format!("remembered [{}]", e.id),
                    Err(e) => format!("error: {e}"),
                }
            }
            "list" => {
                let entries = store::read_log(&self.cfg.dir);
                let out: Vec<String> = entries
                    .iter()
                    .rev()
                    .take(limit.min(50))
                    .map(|e| {
                        format!(
                            "[{}] {} {}{}",
                            e.id,
                            e.ts,
                            e.text,
                            if e.pinned { " (pinned)" } else { "" }
                        )
                    })
                    .collect();
                if out.is_empty() {
                    "(memory log empty)".into()
                } else {
                    out.join("\n")
                }
            }
            "pin" => match self.pin(arg("id"), true) {
                Ok(true) => format!("pinned [{}]", arg("id")),
                Ok(false) => format!("no entry with id {}", arg("id")),
                Err(e) => format!("error: {e}"),
            },
            "forget" => match self.forget(arg("id")) {
                Ok(n) => format!("forgot {n} entry(ies)"),
                Err(e) => format!("error: {e}"),
            },
            "promote" => match self.promote(arg("id")) {
                Ok(t) => format!("queued for core review: {t}"),
                Err(e) => format!("error: {e}"),
            },
            other => format!("error: unknown action '{other}'"),
        }
    }
}

/// JSON schema advertised to the model (only when memory is enabled).
pub fn tool_spec() -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": "memory",
            "description": "Long-term memory across sessions. The curated profile is already shown to you; use this tool to `search` the episodic log before answering questions about the user, their machines or earlier decisions, or to `add` a durable fact. `list` shows the newest entries; `pin`/`forget` act on an entry id; `promote` stages an entry for the curated profile.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["search", "add", "list", "pin", "forget", "promote"]
                    },
                    "query": { "type": "string" },
                    "text": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "id": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["action"]
            }
        }
    })
}

#[derive(Deserialize)]
struct DistillOut {
    #[serde(default)]
    facts: Vec<Fact>,
    #[serde(default)]
    core: Vec<String>,
}

#[derive(Deserialize)]
struct Fact {
    text: String,
    #[serde(default)]
    tags: Vec<String>,
}

/// Render a conversation tail as plain `role: text` lines, skipping tool
/// output and the system prompt (both are noise or already known).
fn render_convo(msgs: &[Message]) -> String {
    let mut out = String::new();
    for m in msgs {
        if m.role == "system" || m.role == "tool" {
            continue;
        }
        if let Some(c) = &m.content {
            if !c.trim().is_empty() {
                out.push_str(&format!("{}: {}\n", m.role, c));
            }
        }
    }
    out
}

/// Pull a JSON object out of a model reply, tolerating code fences and prose.
fn extract_json(s: &str) -> &str {
    let s = s.trim();
    let s = s
        .strip_prefix("```json")
        .or_else(|| s.strip_prefix("```"))
        .unwrap_or(s);
    let s = s.trim_end_matches("```").trim();
    match (s.find('{'), s.rfind('}')) {
        (Some(a), Some(b)) if b >= a => &s[a..=b],
        _ => s,
    }
}

/// Strip code fences from a Markdown profile reply.
fn extract_json_profile(s: &str) -> String {
    let t = s.trim();
    let t = t
        .strip_prefix("```markdown")
        .or_else(|| t.strip_prefix("```md"))
        .or_else(|| t.strip_prefix("```"))
        .unwrap_or(t);
    t.trim_end_matches("```").trim().to_string()
}

/// Cap text to `max` bytes on a char boundary, with a visible marker.
fn cap(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n…[memory truncated at {max} bytes]", &text[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn cfg(dir: PathBuf) -> MemoryConfig {
        MemoryConfig {
            enabled: true,
            log_enabled: true,
            dir,
            core_max_bytes: 8_192,
            inject_bytes: 6_000,
            log_max_lines: 100,
            distill_on_new: true,
            distill_on_shutdown: true,
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("thegan-mem-{}-{tag}", std::process::id()))
    }

    #[test]
    fn add_search_forget_roundtrip() {
        let dir = tmp("roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        let m = Memory::new(cfg(dir.clone()));

        let e = m
            .add("Klaus prefers terse answers", vec!["pref".into()], "user")
            .unwrap();
        assert_eq!(m.search("terse", 10).len(), 1);
        assert_eq!(m.search("pref", 10).len(), 1);

        // exact duplicate is folded into the existing entry
        let e2 = m
            .add("Klaus prefers terse answers", vec![], "user")
            .unwrap();
        assert_eq!(e.id, e2.id);
        assert_eq!(store::read_log(&dir).len(), 1);

        assert_eq!(m.forget(&e.id).unwrap(), 1);
        assert!(m.search("terse", 10).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn promote_moves_to_proposals_and_drops_from_log() {
        let dir = tmp("promote");
        let _ = std::fs::remove_dir_all(&dir);
        let m = Memory::new(cfg(dir.clone()));
        let e = m.add("t580 runs Debian 13", vec![], "user").unwrap();
        m.promote(&e.id).unwrap();
        assert!(store::read_log(&dir).is_empty());
        assert!(store::read_proposed(&dir).contains("t580 runs Debian 13"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_message_carries_profile() {
        let dir = tmp("core");
        let _ = std::fs::remove_dir_all(&dir);
        store::write_core(&dir, "## Identity\n- name is Klaus").unwrap();
        let m = Memory::new(cfg(dir.clone()));
        let msg = m.core_message().unwrap();
        assert!(msg.content.unwrap().contains("name is Klaus"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn needs_curation_tracks_proposals() {
        let dir = tmp("needs");
        let _ = std::fs::remove_dir_all(&dir);
        let m = Memory::new(cfg(dir.clone()));
        assert!(!m.needs_curation());
        store::append_proposed(&dir, "- candidate fact").unwrap();
        assert!(m.needs_curation());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_json_handles_fences_and_prose() {
        assert_eq!(extract_json("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(extract_json("sure: {\"a\":1} done"), "{\"a\":1}");
    }
}
