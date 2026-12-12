//! On-disk memory: a curated `core.md` plus an append-only `log.jsonl`.
//!
//! Everything here is plain files and `std::fs` — no database, no
//! dependency. The formats are deliberately human-readable so the agent (or
//! its owner) can inspect and edit them with `cat`, `grep` and `$EDITOR`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One episodic memory entry, stored as a single JSON line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Short stable id, derived from the timestamp + text (FNV-1a).
    pub id: String,
    /// RFC 3339 UTC, e.g. `2026-12-01T03:49:00Z`.
    pub ts: String,
    pub text: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Who wrote it: `user`, `model`, `auto` (distillation) or `compact`.
    #[serde(default)]
    pub src: String,
    /// Never rotated out; a candidate for promotion to the core profile.
    #[serde(default)]
    pub pinned: bool,
}

pub fn core_path(dir: &Path) -> PathBuf {
    dir.join("core.md")
}

pub fn proposed_path(dir: &Path) -> PathBuf {
    dir.join("core.proposed.md")
}

pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("log.jsonl")
}

pub fn archive_path(dir: &Path) -> PathBuf {
    dir.join("log.1.jsonl")
}

/// A curated profile waiting for approval (`/approve`) before it replaces
/// `core.md`.
pub fn candidate_path(dir: &Path) -> PathBuf {
    dir.join("core.candidate.md")
}

/// Proposals taken by a running curation; restored if it fails.
fn taken_path(dir: &Path) -> PathBuf {
    dir.join("core.proposed.taken")
}

/// Run `f` while holding an exclusive advisory lock on the memory directory.
///
/// Every read-modify-write of the memory files goes through this, so the
/// service, a `--curate` job and background distillation cannot lose each
/// other's writes. `flock` locks belong to the open file description, so this
/// also serialises threads of one process. Never nest calls.
pub fn with_lock<T>(dir: &Path, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".lock"))
        .map_err(|e| format!("lock: {e}"))?;
    lock.lock().map_err(|e| format!("lock: {e}"))?;
    let out = f();
    let _ = lock.unlock();
    out
}

/// The profile a new curation should build on: a pending candidate if there
/// is one, otherwise the approved core.
pub fn read_candidate(dir: &Path) -> Option<String> {
    fs::read_to_string(candidate_path(dir))
        .ok()
        .filter(|s| !s.trim().is_empty())
}

pub fn write_candidate(dir: &Path, text: &str) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join("core.candidate.md.tmp");
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, candidate_path(dir)).map_err(|e| e.to_string())
}

/// Promote the pending candidate to the live core. Returns its size.
pub fn approve_candidate(dir: &Path) -> Result<usize, String> {
    with_lock(dir, || {
        let text = read_candidate(dir).ok_or("no candidate profile pending")?;
        write_core(dir, &text)?;
        let _ = fs::remove_file(candidate_path(dir));
        Ok(text.len())
    })
}

/// Drop the pending candidate. Returns whether there was one.
pub fn reject_candidate(dir: &Path) -> Result<bool, String> {
    with_lock(dir, || match fs::remove_file(candidate_path(dir)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.to_string()),
    })
}

/// Atomically take the staged proposals (the file is moved away), so lines
/// appended while a slow curation runs are never lost.
pub fn take_proposed(dir: &Path) -> Result<String, String> {
    with_lock(dir, || {
        let mut text = fs::read_to_string(taken_path(dir)).unwrap_or_default();
        text.push_str(&read_proposed(dir));
        if text.trim().is_empty() {
            return Ok(String::new());
        }
        // Keep a copy under `.taken` until the curation succeeded.
        fs::write(taken_path(dir), &text).map_err(|e| e.to_string())?;
        clear_proposed(dir)?;
        Ok(text)
    })
}

/// A curation finished: the taken proposals are folded in, discard them.
pub fn finish_taken(dir: &Path) -> Result<(), String> {
    match fs::remove_file(taken_path(dir)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// A curation failed: put the taken proposals back for the next run.
pub fn restore_taken(dir: &Path) -> Result<(), String> {
    with_lock(dir, || {
        let taken = fs::read_to_string(taken_path(dir)).unwrap_or_default();
        if taken.trim().is_empty() {
            return Ok(());
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(proposed_path(dir))
            .map_err(|e| e.to_string())?;
        f.write_all(taken.as_bytes()).map_err(|e| e.to_string())?;
        if let Err(e) = fs::remove_file(taken_path(dir)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                crate::error!("memory: could not clear the taken proposals: {e}");
            }
        }
        Ok(())
    })
}

/// Current time as RFC 3339 UTC, computed without any date dependency.
pub fn now_ts() -> String {
    format_ts(now_epoch_secs())
}

/// Seconds since the Unix epoch.
pub fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64
}

/// Format an epoch timestamp as RFC 3339 UTC.
pub fn ts_for_epoch(secs: i64) -> String {
    format_ts(secs)
}

/// The date the curated profile was last written, as `YYYY-MM-DD`, for the
/// `[memory/core] as of …` header. A profile written three weeks ago is a
/// different claim than one written this morning, and the model cannot see the
/// difference on its own. Falls back to today when the file is missing or its
/// time cannot be read.
pub fn core_as_of(dir: &Path) -> String {
    let secs = fs::metadata(core_path(dir))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or_else(now_epoch_secs);
    ts_for_epoch(secs).chars().take(10).collect()
}

/// Format seconds since the Unix epoch as `YYYY-MM-DDThh:mm:ssZ`.
fn format_ts(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A short, stable id from arbitrary text (FNV-1a, folded to 32 bits).
pub fn short_id(seed: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in seed.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:08x}", (h ^ (h >> 32)) as u32)
}

/// Lower-case, whitespace-collapsed form used for duplicate detection.
pub fn normalize(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Read the curated core profile; empty string if it does not exist yet.
pub fn read_core(dir: &Path) -> String {
    load_core(dir).unwrap_or_else(|e| {
        crate::error!("memory: {e}");
        String::new()
    })
}

/// The core profile, or why it could not be read. A missing file is an empty
/// profile; any other failure (permissions, a hand edit that is not UTF-8) is
/// an error, so a caller about to *replace* the profile can refuse instead of
/// building on an empty one.
pub fn load_core(dir: &Path) -> Result<String, String> {
    match fs::read_to_string(core_path(dir)) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("could not read the core profile: {e}")),
    }
}

/// Replace the core profile atomically (write a temp file, then rename).
pub fn write_core(dir: &Path, text: &str) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join("core.md.tmp");
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, core_path(dir)).map_err(|e| e.to_string())
}

/// Read staged core proposals (never applied automatically).
pub fn read_proposed(dir: &Path) -> String {
    fs::read_to_string(proposed_path(dir)).unwrap_or_default()
}

/// Current size of the proposal file, for rolling back an append.
pub fn proposed_len(dir: &Path) -> u64 {
    fs::metadata(proposed_path(dir))
        .map(|m| m.len())
        .unwrap_or(0)
}

/// Cut the proposal file back to `len` bytes (see [`proposed_len`]).
pub fn truncate_proposed(dir: &Path, len: u64) -> Result<(), String> {
    OpenOptions::new()
        .write(true)
        .open(proposed_path(dir))
        .and_then(|f| f.set_len(len))
        .map_err(|e| e.to_string())
}

/// Stage one line as a core proposal for later review/curation.
pub fn append_proposed(dir: &Path, line: &str) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(proposed_path(dir))
        .map_err(|e| e.to_string())?;
    writeln!(f, "{line}").map_err(|e| e.to_string())
}

pub fn clear_proposed(dir: &Path) -> Result<(), String> {
    match fs::remove_file(proposed_path(dir)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Read every entry; malformed lines are skipped rather than fatal.
pub fn read_log(dir: &Path) -> Vec<Entry> {
    // Bytes, not `read_to_string`: one line that is not UTF-8 (a hand edit)
    // must cost that line only, not the whole log.
    let raw = match fs::read(log_path(dir)) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                crate::error!("memory: could not read the log: {e}");
            }
            return Vec::new();
        }
    };
    raw.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.is_empty() {
                None
            } else {
                serde_json::from_str::<Entry>(l).ok()
            }
        })
        .collect()
}

/// Append one entry. `O_APPEND` keeps a single short line atomic, so a
/// concurrent reader never sees a torn record.
pub fn append_log(dir: &Path, entry: &Entry) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let line = serde_json::to_string(entry).map_err(|e| e.to_string())?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(dir))
        .map_err(|e| e.to_string())?;
    writeln!(f, "{line}").map_err(|e| e.to_string())
}

/// Rewrite the whole log (used by pin/forget/rotation), atomically.
pub fn write_log(dir: &Path, entries: &[Entry]) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut out = String::new();
    for e in entries {
        out.push_str(&serde_json::to_string(e).map_err(|e| e.to_string())?);
        out.push('\n');
    }
    let tmp = dir.join("log.jsonl.tmp");
    fs::write(&tmp, out).map_err(|e| e.to_string())?;
    fs::rename(&tmp, log_path(dir)).map_err(|e| e.to_string())
}

/// Append rotated-out entries to the single archive file.
pub fn append_archive(dir: &Path, entries: &[Entry]) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(archive_path(dir))
        .map_err(|e| e.to_string())?;
    for e in entries {
        writeln!(
            f,
            "{}",
            serde_json::to_string(e).map_err(|e| e.to_string())?
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Case-insensitive term search over text and tags. Entries are ranked by how
/// many query terms they contain (most first, newest first among equals), so
/// "klaus preferences" still finds "Klaus prefers terse answers" via `klaus`.
pub fn search(entries: &[Entry], query: &str, limit: usize) -> Vec<Entry> {
    let q = query.trim().to_lowercase();
    let mut terms: Vec<&str> = q
        .split_whitespace()
        .filter(|t| t.chars().count() >= 2)
        .collect();
    if terms.is_empty() && !q.is_empty() {
        terms.push(q.as_str());
    }
    let mut scored: Vec<(usize, usize, &Entry)> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let hay = format!(
                "{} {}",
                e.text.to_lowercase(),
                e.tags.join(" ").to_lowercase()
            );
            let score = terms.iter().filter(|t| hay.contains(**t)).count();
            (score > 0).then_some((score, i, e))
        })
        .collect();
    // Highest score first; later index (newer) first among equals.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, e)| e.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_distinct() {
        assert_eq!(short_id("abc"), short_id("abc"));
        assert_eq!(short_id("abc").len(), 8);
        assert_ne!(short_id("a"), short_id("b"));
    }

    #[test]
    fn ts_has_rfc3339_shape() {
        let t = format_ts(1_700_000_000);
        assert!(t.starts_with("2023-11-14T"), "{t}");
        assert!(t.ends_with('Z'));
    }

    #[test]
    fn search_ranks_by_matching_terms() {
        let mk = |t: &str| Entry {
            id: short_id(t),
            ts: "2026-01-01T00:00:00Z".into(),
            text: t.into(),
            tags: vec![],
            src: String::new(),
            pinned: false,
        };
        let es = vec![
            mk("Klaus prefers terse answers"),
            mk("unrelated"),
            mk("klaus likes tea"),
        ];
        let hits = search(&es, "klaus terse", 10);
        assert_eq!(hits.len(), 2);
        assert!(hits[0].text.contains("terse"), "best match first");
        assert!(search(&es, "zzz", 10).is_empty());
    }

    #[test]
    fn locks_serialise_and_proposals_survive() {
        let dir = std::env::temp_dir().join(format!("thegan-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        append_proposed(&dir, "- a").unwrap();
        let taken = take_proposed(&dir).unwrap();
        assert!(taken.contains("- a"));
        // appended while "curating"
        append_proposed(&dir, "- b").unwrap();
        restore_taken(&dir).unwrap();
        let p = read_proposed(&dir);
        assert!(p.contains("- a") && p.contains("- b"), "{p}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_collapses_case_and_space() {
        assert_eq!(normalize("  A   b\n"), "a b");
    }
}
