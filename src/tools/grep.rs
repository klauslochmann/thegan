use std::path::Path;

use super::arg;

pub fn run(args: &serde_json::Value) -> String {
    let Some(pattern) = arg(args, "pattern") else {
        return "error: missing 'pattern'".into();
    };
    let root = arg(args, "path").unwrap_or(".");
    let mut out = String::new();
    walk(Path::new(root), pattern, &mut out);
    if out.is_empty() {
        "(no matches)".into()
    } else {
        out
    }
}

fn walk(dir: &Path, pattern: &str, out: &mut String) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name == ".git" || name == "target" {
            continue;
        }
        if path.is_dir() {
            walk(&path, pattern, out);
        } else if let Ok(text) = std::fs::read_to_string(&path) {
            for (i, line) in text.lines().enumerate() {
                if line.contains(pattern) {
                    out.push_str(&format!(
                        "{}:{}: {}\n",
                        path.display(),
                        i + 1,
                        line.trim_end()
                    ));
                }
            }
        }
    }
}
