//! Cost accounting: one append-only line per billed model call.
//!
//! The status footer already reports the cost of a single turn. This module
//! keeps the history: every turn, `/compact`, memory distillation, curation and
//! status-summary call appends one JSON line to `<memory dir>/cost.jsonl`, so
//! `/cost` can answer "what did this month cost" without a database. The file
//! is written even when `THEGAN_MEMORY=off` — spend accounting is not a memory
//! feature.
//!
//! Like the memory log, the file is a plain text file the owner can read with
//! `cat` or `grep`. It is rotated to `cost.1.jsonl` once it exceeds
//! `THEGAN_COST_MAX` lines, and a reported zero is stored as a zero: the file
//! never guesses a price.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent::Usage;
use crate::config::Config;

/// One billed model call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    /// RFC 3339 UTC, the moment the call was accounted for.
    pub ts: String,
    /// `turn`, `compact`, `distill`, `curate` or `summary`.
    pub source: String,
    pub provider: String,
    pub model: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    /// Charged amount in USD; `None` when the provider did not report one.
    #[serde(default)]
    pub cost: Option<f64>,
    /// False when the price is unknown — the difference between "free" and
    /// "unpriced" survives into the file.
    pub cost_known: bool,
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join("cost.jsonl")
}

fn archive_path(dir: &Path) -> PathBuf {
    dir.join("cost.1.jsonl")
}

impl Record {
    /// Build a record for one call. `cost_known` follows the same rule as the
    /// footer: a reported figure (including a reported zero) is known.
    pub fn new(source: &str, provider: &str, model: &str, usage: &Usage) -> Self {
        Self {
            ts: crate::memory::store::now_ts(),
            source: source.to_string(),
            provider: provider.to_string(),
            model: model.to_string(),
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            cost: usage.cost,
            cost_known: usage.cost.is_some(),
        }
    }

    /// The record's cost as a number, treating an unreported price as zero
    /// *for summation only*. `/cost` always reports how many calls that
    /// affected, so the sum is never mistaken for a complete bill.
    pub fn amount(&self) -> f64 {
        self.cost.unwrap_or(0.0)
    }

    /// `2026-12-04` — the UTC day the record belongs to.
    pub fn day(&self) -> &str {
        self.ts.get(..10).unwrap_or(&self.ts)
    }
}

/// Append one record, rotating the file when it grows past `THEGAN_COST_MAX`.
/// Never fatal: accounting must not break a turn.
pub fn append(cfg: &Config, rec: &Record) {
    if let Err(e) = append_inner(cfg, rec) {
        crate::error!(
            "cost: could not write {}: {e}",
            path(&cfg.memory.dir).display()
        );
    }
}

fn append_inner(cfg: &Config, rec: &Record) -> Result<(), String> {
    let dir = &cfg.memory.dir;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let file = path(dir);
    let line = serde_json::to_string(rec).map_err(|e| e.to_string())?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(|e| e.to_string())?;
    writeln!(f, "{line}").map_err(|e| e.to_string())?;
    drop(f);
    let max = cfg.cost_max_lines;
    if max > 0 && count_lines(&file) > max {
        rotate(dir, max);
    }
    Ok(())
}

fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

/// Keep the newest `THEGAN_COST_MAX` lines, move the rest to `cost.1.jsonl`.
/// A failed rewrite leaves the original file untouched.
fn rotate(dir: &Path, keep: usize) {
    let file = path(dir);
    let Ok(raw) = fs::read_to_string(&file) else {
        return;
    };
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() <= keep {
        return;
    }
    let (old, recent) = lines.split_at(lines.len() - keep);
    let archive = archive_path(dir);
    let mut archived = String::new();
    for line in old {
        archived.push_str(line);
        archived.push('\n');
    }
    // Append first, so a failed main-file rewrite can be rolled back by
    // truncating the archive again — a retry then never duplicates entries.
    // Each rotation over the cap moves a few more lines into the archive, so
    // nothing is lost by rotating twice either.
    let archive_len = fs::metadata(&archive).map(|m| m.len()).unwrap_or(0);
    if let Err(e) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&archive)
        .and_then(|mut f| f.write_all(archived.as_bytes()))
    {
        // A short write may have left part of the block behind; the main file
        // still has all of it, so cut the archive back or the next rotation
        // duplicates those lines.
        let rollback = fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .and_then(|f| f.set_len(archive_len));
        match rollback {
            Ok(()) => crate::error!("cost: could not append to the archive: {e}; rotation skipped"),
            Err(r) => crate::error!(
                "cost: could not append to the archive: {e}; rotation skipped, and the partial append could not be rolled back: {r}"
            ),
        }
        return;
    }
    let mut body = String::new();
    for line in recent {
        body.push_str(line);
        body.push('\n');
    }
    let tmp = file.with_extension("tmp");
    if let Err(e) = fs::write(&tmp, body).and_then(|_| fs::rename(&tmp, &file)) {
        // Roll the archive back to its previous length: the lines are then
        // neither duplicated on the next rotation nor lost from the main file.
        let _ = fs::remove_file(&tmp);
        if let Err(r) = fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .and_then(|f| f.set_len(archive_len))
        {
            crate::error!("cost: rotation failed ({e}); archive rollback also failed: {r}");
        } else {
            crate::error!("cost: rotation failed, archive rolled back: {e}");
        }
    }
}

/// Every record, oldest first. A corrupt line is skipped, not fatal.
pub fn read(dir: &Path) -> Vec<Record> {
    let raw = match fs::read_to_string(path(dir)) {
        Ok(raw) => raw,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                crate::error!("cost: could not read the log: {e}");
            }
            return Vec::new();
        }
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Record>(l).ok())
        .collect()
}

/// The records of the last `days` days (UTC), oldest first. `days` is clamped
/// to at least 1.
pub fn recent(dir: &Path, days: u64) -> Vec<Record> {
    let cutoff = cutoff_day(days.max(1));
    read(dir)
        .into_iter()
        .filter(|r| r.day() >= cutoff.as_str())
        .collect()
}

/// The UTC day `days - 1` days ago, as `YYYY-MM-DD`.
fn cutoff_day(days: u64) -> String {
    let secs = crate::memory::store::now_epoch_secs() - (days as i64 - 1) * 86_400;
    crate::memory::store::ts_for_epoch(secs)
        .get(..10)
        .map(str::to_string)
        .unwrap_or_default()
}

/// Spend of the current UTC day: total and the number of unpriced calls.
pub fn today(dir: &Path) -> (f64, usize) {
    let day = crate::memory::store::now_ts();
    let day = day.get(..10).unwrap_or("").to_string();
    let mut sum = 0.0;
    let mut unknown = 0usize;
    for r in read(dir).iter().filter(|r| r.day() == day) {
        sum += r.amount();
        if !r.cost_known {
            unknown += 1;
        }
    }
    (sum, unknown)
}

/// Chat notice when today's spend has passed `THEGAN_DAILY_BUDGET`. Sent at
/// most once per UTC day and per channel (`scope`), so a busy day does not
/// repeat the same line after every turn. Reporting only: the budget never
/// blocks a turn — a hard stop mid-work would be worse than a visible
/// overshoot, and a missing price would make the limit meaningless.
pub fn budget_notice(cfg: &Config, scope: &str) -> Option<String> {
    let budget = cfg.daily_budget?;
    let (today, unknown) = today(&cfg.memory.dir);
    if today <= budget {
        return None;
    }
    let stamp = crate::memory::store::now_ts();
    let day = stamp.get(..10).unwrap_or("").to_string();
    let marker = cfg.memory.dir.join(format!("budget-warned-{scope}"));
    if fs::read_to_string(&marker).is_ok_and(|s| s.trim() == day) {
        return None;
    }
    // Best effort: if the marker cannot be written the notice is still sent,
    // it may just repeat — better than losing the warning.
    if fs::create_dir_all(&cfg.memory.dir).is_ok() {
        let tmp = marker.with_extension("tmp");
        if fs::write(&tmp, format!("{day}\n"))
            .and_then(|_| fs::rename(&tmp, &marker))
            .is_err()
        {
            let _ = fs::remove_file(&tmp);
        }
    }
    Some(format!(
        "Budget: {} spent today, over the {} daily budget{}.\n/cost shows the breakdown.",
        usd(today),
        usd(budget),
        if unknown > 0 {
            " (calls without a reported price not included)"
        } else {
            ""
        }
    ))
}

/// Human-readable `/cost` report for the last `days` days: one line per day
/// (newest first), then a total. Unpriced calls are named so the sum is never
/// read as a complete bill.
pub fn report(dir: &Path, days: u64) -> String {
    let days = days.max(1);
    let records = recent(dir, days);
    if records.is_empty() {
        return format!(
            "No model calls recorded in the last {days} day(s).\nLog: {}",
            path(dir).display()
        );
    }
    // Day -> (cost, calls, unpriced)
    let mut per_day: Vec<(String, f64, usize, usize)> = Vec::new();
    for r in &records {
        let day = r.day().to_string();
        match per_day.iter_mut().find(|(d, _, _, _)| *d == day) {
            Some((_, cost, calls, unknown)) => {
                *cost += r.amount();
                *calls += 1;
                if !r.cost_known {
                    *unknown += 1;
                }
            }
            None => per_day.push((day, r.amount(), 1, usize::from(!r.cost_known))),
        }
    }
    per_day.sort_by(|a, b| b.0.cmp(&a.0));
    let total: f64 = records.iter().map(Record::amount).sum();
    let calls = records.len();
    let unknown: usize = records.iter().filter(|r| !r.cost_known).count();
    let by_source = source_breakdown(&records);

    let mut out = format!(
        "Cost, last {days} day(s) ({} calls, {}):\n",
        calls,
        usd(total)
    );
    for (day, cost, calls, unknown) in per_day {
        out.push_str(&format!("  {day}: {} ({calls} call(s)", usd(cost)));
        if unknown > 0 {
            out.push_str(&format!(", {unknown} unpriced"));
        }
        out.push_str(")\n");
    }
    out.push_str(&by_source);
    if unknown > 0 {
        out.push_str(&format!(
            "\n{unknown} call(s) had no reported price — the total is a lower bound.\n"
        ));
    }
    out.push_str(&format!("Log: {}", path(dir).display()));
    out
}

/// One line per source, biggest first, so the summary model and background
/// work are visible next to the turns.
fn source_breakdown(records: &[Record]) -> String {
    let mut rows: Vec<(String, f64, usize)> = Vec::new();
    for r in records {
        match rows.iter_mut().find(|(s, _, _)| *s == r.source) {
            Some((_, cost, n)) => {
                *cost += r.amount();
                *n += 1;
            }
            None => rows.push((r.source.clone(), r.amount(), 1)),
        }
    }
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut out = String::from("  by source:");
    for (source, cost, n) in rows {
        out.push_str(&format!(" {source} {} ({n})", usd(cost)));
    }
    out.push('\n');
    out
}

/// `$0.0042` — the same shape the status footer uses.
pub fn usd(v: f64) -> String {
    if v >= 0.01 {
        format!("${v:.4}")
    } else if v > 0.0 {
        format!("${v:.6}")
    } else {
        "$0.0000".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("thegan-cost-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn usage(cost: Option<f64>) -> Usage {
        Usage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            cost,
        }
    }

    fn cfg(dir: &Path) -> Config {
        Config {
            telegram_token: String::new(),
            api: crate::agent::Api::OpenRouter,
            api_key: String::new(),
            model: "m".into(),
            models: vec!["m".into()],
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
            upload_dir: std::env::temp_dir(),
            vision: false,
            max_upload_bytes: 0,
            send_chat: None,
            max_send_bytes: 0,
            boot_notice: false,
            job_notify: false,
            memory: crate::config::MemoryConfig {
                enabled: false,
                log_enabled: false,
                dir: dir.to_path_buf(),
                core_max_bytes: 0,
                inject_bytes: 0,
                log_max_lines: 0,
                distill_on_new: false,
                distill_on_shutdown: false,
                curate_auto: false,
            },
            daily_budget: None,
            cost_max_lines: 1000,
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
        }
    }

    #[test]
    fn append_and_read_roundtrip() {
        let dir = tmpdir("round");
        let c = cfg(&dir);
        append(
            &c,
            &Record::new("turn", "openrouter", "m", &usage(Some(0.0042))),
        );
        append(&c, &Record::new("summary", "openrouter", "m", &usage(None)));
        let all = read(&dir);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].source, "turn");
        assert_eq!(all[0].cost, Some(0.0042));
        assert!(all[0].cost_known);
        // An unreported price stays unreported — never silently a zero.
        assert_eq!(all[1].cost, None);
        assert!(!all[1].cost_known);
        assert_eq!(all[1].amount(), 0.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_counts_unpriced_calls() {
        let dir = tmpdir("report");
        let c = cfg(&dir);
        append(
            &c,
            &Record::new("turn", "openrouter", "m", &usage(Some(0.02))),
        );
        append(&c, &Record::new("turn", "openrouter", "m", &usage(None)));
        let text = report(&dir, 7);
        assert!(text.contains("$0.0200"), "{text}");
        assert!(text.contains("1 unpriced"), "{text}");
        assert!(text.contains("lower bound"), "{text}");
        assert!(text.contains("by source: turn $0.0200 (2)"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_keeps_the_newest_lines() {
        let dir = tmpdir("rotate");
        let mut c = cfg(&dir);
        c.cost_max_lines = 3;
        for i in 0..5 {
            append(
                &c,
                &Record::new("turn", "p", &format!("m{i}"), &usage(Some(0.01))),
            );
        }
        let kept = read(&dir);
        assert_eq!(kept.len(), 3, "kept {kept:?}");
        assert_eq!(kept.last().unwrap().model, "m4");
        let archived = fs::read_to_string(archive_path(&dir)).unwrap();
        assert!(
            archived.contains("m0") && archived.contains("m1"),
            "{archived}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn budget_notice_fires_once_per_day() {
        let dir = tmpdir("budget");
        let mut c = cfg(&dir);
        c.daily_budget = Some(0.01);
        append(&c, &Record::new("turn", "p", "m", &usage(Some(0.05))));
        let first = budget_notice(&c, "chat").expect("over budget");
        assert!(first.contains("$0.0500"), "{first}");
        assert!(first.contains("over the $0.0100"), "{first}");
        // Second call on the same day stays quiet …
        assert!(budget_notice(&c, "chat").is_none());
        // … but each channel keeps its own marker.
        assert!(budget_notice(&c, "cli").is_some());

        // Under budget: nothing at all.
        let quiet = tmpdir("budget-quiet");
        let mut c = cfg(&quiet);
        c.daily_budget = Some(1.0);
        append(&c, &Record::new("turn", "p", "m", &usage(Some(0.05))));
        assert!(budget_notice(&c, "chat").is_none());

        // No budget configured: no notice, whatever the spend.
        let none = tmpdir("budget-none");
        let c = cfg(&none);
        append(&c, &Record::new("turn", "p", "m", &usage(Some(9.0))));
        assert!(budget_notice(&c, "chat").is_none());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&quiet);
        let _ = fs::remove_dir_all(&none);
    }

    #[test]
    fn cutoff_keeps_only_recent_days() {
        let dir = tmpdir("cutoff");
        let c = cfg(&dir);
        let mut old = Record::new("turn", "p", "m", &usage(Some(1.0)));
        old.ts = "2020-01-01T00:00:00Z".into();
        append(&c, &old);
        append(&c, &Record::new("turn", "p", "m", &usage(Some(0.5))));
        assert_eq!(read(&dir).len(), 2);
        assert_eq!(recent(&dir, 7).len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Reproduces finding F22 of the errwise review of 2026-12-10
/// (see `thegan-errwise-review/verification.md`). Fails while the defect exists.
#[cfg(all(test, target_os = "linux"))]
mod errwise_findings {
    const CHILD_ENV: &str = "THEGAN_ERRWISE_F22_CHILD";

    #[repr(C)]
    struct Rlimit {
        cur: u64,
        max: u64,
    }
    extern "C" {
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
        fn signal(sig: i32, handler: usize) -> usize;
    }
    const RLIMIT_FSIZE: i32 = 1;
    const SIGXFSZ: i32 = 25;
    const SIG_IGN: usize = 1;

    /// F22: when the archive append fails part-way (simulated with a file
    /// size limit, standing in for a full disk), the written prefix stays in
    /// `cost.1.jsonl`. The main file still holds the lines, so the next
    /// rotation archives them again: the archive gets a torn, duplicated
    /// prefix.
    #[test]
    fn errwise_f22_failed_archive_append_leaves_no_partial_lines() {
        if let Ok(dir) = std::env::var(CHILD_ENV) {
            unsafe {
                signal(SIGXFSZ, SIG_IGN);
                assert_eq!(setrlimit(RLIMIT_FSIZE, &Rlimit { cur: 300, max: 300 }), 0);
            }
            super::rotate(std::path::Path::new(&dir), 1);
            return;
        }
        let dir = std::env::temp_dir().join(format!("thegan-errwise-f22-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let line = |i: usize| format!("{{\"n\":{i},\"pad\":\"{}\"}}\n", "x".repeat(40));
        // Main log: 4 lines (~200 bytes); rotation keeps 1 and archives 3.
        let main: String = (0..4).map(line).collect();
        std::fs::write(super::path(&dir), &main).unwrap();
        // The archive already holds 4 lines; 3 more cross the 300-byte limit.
        let archive_before: String = (100..104).map(line).collect();
        std::fs::write(super::archive_path(&dir), &archive_before).unwrap();

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cost::errwise_findings::errwise_f22_failed_archive_append_leaves_no_partial_lines", "--nocapture"])
            .env(CHILD_ENV, &dir)
            .status()
            .unwrap();
        assert!(status.success(), "child test process failed");
        let archive_after = std::fs::read_to_string(super::archive_path(&dir)).unwrap();
        let main_after = std::fs::read_to_string(super::path(&dir)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(main_after, main, "precondition: the rotation was skipped");
        assert_eq!(
            archive_after, archive_before,
            "the failed append left a partial block in the archive"
        );
    }
}
