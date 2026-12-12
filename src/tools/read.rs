use super::arg;

/// Read a text file. Optional `offset` (1-based start line) and `limit`
/// (max lines) let the model page through files larger than the output cap.
pub fn run(args: &serde_json::Value) -> String {
    let Some(path) = arg(args, "path") else {
        return "error: missing 'path'".into();
    };
    if let Err(e) = super::check_regular_file(path) {
        return format!("error: {e}");
    }
    let content = match std::fs::read(path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => return format!("error: {e}"),
    };
    if content.is_empty() {
        return "(empty file)".into();
    }
    let offset = args
        .get("offset")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1) as usize;
    let limit = args.get("limit").and_then(|v| v.as_u64());
    if limit == Some(0) {
        // Zero lines is not a page: it would return an empty slice and a
        // footer pointing back at the offset just read, so a model following
        // the hint would ask for the same thing forever.
        return "error: limit must be at least 1 (got 0)".into();
    }
    if offset == 1 && limit.is_none() {
        return content;
    }
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    if offset > total {
        return format!("error: offset {offset} is past the end ({total} lines)");
    }
    let end = limit.map_or(total, |l| {
        (offset - 1).saturating_add(l as usize).min(total)
    });
    let mut out = lines[offset - 1..end].join("\n");
    if end < total {
        out.push_str(&format!(
            "\n…\n[lines {offset}-{end} of {total}; continue with offset={}]",
            end + 1
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::run;
    use serde_json::json;

    /// A model that follows the "continue with offset=…" hint has to make
    /// progress: `limit: 0` used to return an empty slice plus a footer that
    /// pointed back at the offset just read, so the hint never came true.
    #[test]
    fn a_page_always_advances() {
        let p = std::env::temp_dir().join(format!("thegan-read-{}", std::process::id()));
        std::fs::write(&p, "one\ntwo\nthree\nfour\n").unwrap();
        let path = p.to_str().unwrap();

        let zero = run(&json!({"path": path, "offset": 1, "limit": 0}));
        assert!(zero.starts_with("error:"), "{zero}");
        assert!(zero.contains("limit"), "{zero}");
        assert!(!zero.contains("continue with offset"), "{zero}");

        // Paging with a real limit walks the file once and stops at the end.
        let mut offset = 1u64;
        let mut pages = 0;
        loop {
            let out = run(&json!({"path": path, "offset": offset, "limit": 1}));
            pages += 1;
            match out.rsplit_once("continue with offset=") {
                None => break,
                Some((_, rest)) => {
                    let next: u64 = rest.trim_end_matches(']').parse().unwrap();
                    assert!(next > offset, "page {offset} repeats itself: {out}");
                    offset = next;
                }
            }
        }
        assert_eq!(pages, 4, "one page per line");
        let _ = std::fs::remove_file(&p);
    }
}
