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

/// Current time as RFC 3339 UTC, computed without any date dependency.
pub fn now_ts() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    format_ts(secs)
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
    fs::read_to_string(core_path(dir)).unwrap_or_default()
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
    let Ok(raw) = fs::read_to_string(log_path(dir)) else {
        return Vec::new();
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

/// Case-insensitive substring search over text and tags, newest first.
pub fn search(entries: &[Entry], query: &str, limit: usize) -> Vec<Entry> {
    let q = query.to_lowercase();
    entries
        .iter()
        .rev()
        .filter(|e| {
            e.text.to_lowercase().contains(&q)
                || e.tags.iter().any(|t| t.to_lowercase().contains(&q))
        })
        .take(limit)
        .cloned()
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
    fn normalize_collapses_case_and_space() {
        assert_eq!(normalize("  A   b\n"), "a b");
    }
}
