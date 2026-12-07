use std::path::Path;

use super::arg;

/// Stop collecting after this many matching lines / this much output.
const MAX_MATCHES: usize = 500;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DEPTH: usize = 32;

pub fn run(args: &serde_json::Value) -> String {
    let Some(pattern) = arg(args, "pattern") else {
        return "error: missing 'pattern'".into();
    };
    if pattern.is_empty() {
        return "error: 'pattern' must not be empty".into();
    }
    let root = arg(args, "path").unwrap_or(".");
    let mut out = String::new();
    let mut matches = 0usize;
    let p = Path::new(root);
    if p.is_file() {
        scan_file(p, pattern, &mut out, &mut matches);
    } else {
        walk(p, pattern, &mut out, &mut matches, 0);
    }
    if out.is_empty() {
        return "(no matches)".into();
    }
    if matches >= MAX_MATCHES {
        out.push_str(&format!(
            "[stopped after {MAX_MATCHES} matches; narrow the pattern or path]\n"
        ));
    }
    out
}

fn scan_file(path: &Path, pattern: &str, out: &mut String, matches: &mut usize) {
    match std::fs::metadata(path) {
        Ok(m) if m.len() <= MAX_FILE_BYTES => {}
        _ => return,
    }
    // Non-UTF-8 (binary) files fail here and are skipped.
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    for (i, line) in text.lines().enumerate() {
        if *matches >= MAX_MATCHES {
            return;
        }
        if line.contains(pattern) {
            *matches += 1;
            out.push_str(&format!(
                "{}:{}: {}\n",
                path.display(),
                i + 1,
                line.trim_end()
            ));
        }
    }
}

fn walk(dir: &Path, pattern: &str, out: &mut String, matches: &mut usize, depth: usize) {
    if depth > MAX_DEPTH || *matches >= MAX_MATCHES {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            // Surface the failure so an incomplete search is distinguishable
            // from a genuine "no matches".
            out.push_str(&format!("[could not read {}: {e}]\n", dir.display()));
            return;
        }
    };
    for entry in entries.flatten() {
        if *matches >= MAX_MATCHES {
            return;
        }
        let name = entry.file_name();
        if name == ".git" || name == "target" {
            continue;
        }
        // `file_type` does not follow symlinks, so link cycles cannot recurse.
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            walk(&path, pattern, out, matches, depth + 1);
        } else if ft.is_file() {
            scan_file(&path, pattern, out, matches);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::run;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn survives_symlink_cycle_and_skips_binary() {
        let d = std::env::temp_dir().join(format!("thegan-grep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::os::unix::fs::symlink(&d, d.join("sub/loop")).unwrap();
        std::fs::write(d.join("a.txt"), "needle here\n").unwrap();
        std::fs::write(
            d.join("b.bin"),
            [0xff, 0xfe, b'n', b'e', b'e', b'd', b'l', b'e'],
        )
        .unwrap();
        let out = run(&json!({"pattern": "needle", "path": d.to_str().unwrap()}));
        assert_eq!(out.lines().count(), 1, "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
