//! The `list` tool: the entries of one directory, the way `ls` shows them.
//!
//! Read-only like `read` and `grep`, and held to the same root: the `path`
//! argument is resolved and refused if it leaves the root, so a review cannot
//! enumerate `.git`, a sibling checkout or the user's home. Entries are sorted,
//! a directory ends with `/`, and the output is capped so a directory with a
//! hundred thousand files cannot flood the context.

use std::path::Path;

use serde_json::Value;

use super::arg;

/// Entries returned when the call names no `limit`.
const DEFAULT_LIMIT: usize = 200;
/// Hard cap on entries, whatever `limit` asks for.
const MAX_LIMIT: usize = 1000;

pub fn run(args: &Value) -> String {
    // `rooted` has already resolved `path` against the review root; without it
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

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return format!("error: {e}"),
    };
    let mut names: Vec<(String, bool)> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return format!("error: {e}"),
        };
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        names.push((entry.file_name().to_string_lossy().into_owned(), is_dir));
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));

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
}
