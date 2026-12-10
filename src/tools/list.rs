//! The `list` tool: the entries of one directory, the way `ls` shows them.
//!
//! Read-only like `read` and `grep`, and held to the same root: the `path`
//! argument is resolved and refused if it leaves the root, so a review cannot
//! enumerate a sibling checkout or the user's home. Everything below the root
//! is listed, though — the root's own `.git`, `target/` and other ignored or
//! generated directories included; only a file list (`_files`) narrows that.
//! Entries are sorted, a directory ends with `/`, and the output is capped so
//! a directory with a hundred thousand files cannot flood the context.
//!
//! A strict run sets `_files` — the exact files under review — and the listing
//! is computed from that list instead of read from the directory, so a review
//! that was handed a file list cannot see past it. A directory is shown when it
//! holds a listed file somewhere below it; everything else is invisible.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

use super::arg;

/// Entries returned when the call names no `limit`.
const DEFAULT_LIMIT: usize = 200;
/// Hard cap on entries, whatever `limit` asks for.
const MAX_LIMIT: usize = 1000;

pub fn run(args: &Value) -> String {
    // `confine` has already resolved `path` against the review root; without it
    // the tool lists the process's working directory, which is what a bare `ls`
    // does.
    let path = arg(args, "path").unwrap_or(".");
    let dir = Path::new(path);
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if !meta.is_dir() => return format!("error: {path} is not a directory"),
        Ok(_) => {}
        Err(e) => return format!("error: {e}"),
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_LIMIT as u64)
        .clamp(1, MAX_LIMIT as u64) as usize;

    // A strict run names the exact files to show; the directory is not read, so
    // nothing outside the list can leak.
    if let Some(files) = args.get("_files").and_then(Value::as_array) {
        return render(scoped(dir, files), limit);
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return format!("error: {e}"),
    };
    let mut names: BTreeSet<(String, bool)> = BTreeSet::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return format!("error: {e}"),
        };
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        names.insert((entry.file_name().to_string_lossy().into_owned(), is_dir));
    }
    render(names, limit)
}

/// The entries a strict run may see: for each listed file under `dir`, the first
/// path component below `dir` — a file, or a directory that holds a listed file
/// further down.
fn scoped(dir: &Path, files: &[Value]) -> BTreeSet<(String, bool)> {
    let mut names: BTreeSet<(String, bool)> = BTreeSet::new();
    for file in files.iter().filter_map(Value::as_str) {
        let Ok(rel) = Path::new(file).strip_prefix(dir) else {
            continue;
        };
        let mut parts = rel.components();
        let Some(first) = parts.next() else {
            continue;
        };
        let name = first.as_os_str().to_string_lossy().into_owned();
        let is_dir = parts.next().is_some();
        names.insert((name, is_dir));
    }
    names
}

/// One line per entry, a directory marked with `/`, cut at `limit`.
fn render(names: BTreeSet<(String, bool)>, limit: usize) -> String {
    let total = names.len();
    if total == 0 {
        return "(empty directory)".into();
    }
    let mut out = names
        .iter()
        .take(limit)
        .map(|(name, is_dir)| {
            if *is_dir {
                format!("{name}/")
            } else {
                name.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if total > limit {
        out.push_str(&format!(
            "\n…\n[{total} entries; showing the first {limit}]"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::run;
    use serde_json::json;

    /// A directory with two files and one subdirectory, in an order that is not
    /// the sorted one.
    fn fixture(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("thegan-{prefix}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("b.rs"), "b\n").unwrap();
        std::fs::write(dir.join("a.rs"), "a\n").unwrap();
        dir
    }

    #[test]
    fn lists_sorted_with_directories_marked() {
        let dir = fixture("list");
        let out = run(&json!({ "path": dir.to_str().unwrap() }));
        assert_eq!(out, "a.rs\nb.rs\nsub/");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn caps_the_entries_and_says_so() {
        let dir = fixture("list-cap");
        let out = run(&json!({ "path": dir.to_str().unwrap(), "limit": 1 }));
        assert!(out.starts_with("a.rs\n"), "{out}");
        assert!(out.contains("3 entries; showing the first 1"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_is_not_a_directory() {
        let dir = fixture("list-file");
        let file = dir.join("a.rs");
        let out = run(&json!({ "path": file.to_str().unwrap() }));
        assert!(out.contains("is not a directory"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_directory_says_so() {
        let dir = fixture("list-empty");
        std::fs::remove_file(dir.join("a.rs")).unwrap();
        std::fs::remove_file(dir.join("b.rs")).unwrap();
        std::fs::remove_dir(dir.join("sub")).unwrap();
        assert_eq!(
            run(&json!({ "path": dir.to_str().unwrap() })),
            "(empty directory)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_scoped_list_shows_only_the_listed_files() {
        let dir = fixture("list-scoped");
        // A file that exists but is not under review, and one that is.
        std::fs::write(dir.join("other.rs"), "x\n").unwrap();
        let keep = dir.join("a.rs");
        let nested = dir.join("sub").join("deep.rs");
        std::fs::write(&nested, "x\n").unwrap();
        let out = run(&json!({
            "path": dir.to_str().unwrap(),
            "_files": [keep.to_str().unwrap(), nested.to_str().unwrap()],
        }));
        // Only the listed file and the directory holding a listed file.
        assert_eq!(out, "a.rs\nsub/");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_scoped_list_with_nothing_in_scope_is_empty() {
        let dir = fixture("list-scoped-empty");
        let out = run(&json!({
            "path": dir.to_str().unwrap(),
            "_files": [],
        }));
        assert_eq!(out, "(empty directory)");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
