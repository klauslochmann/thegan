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
    if offset == 1 && limit.is_none() {
        return content;
    }
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    if offset > total {
        return format!("error: offset {offset} is past the end ({total} lines)");
    }
    let end = limit.map_or(total, |l| (offset - 1).saturating_add(l as usize).min(total));
    let mut out = lines[offset - 1..end].join("\n");
    if end < total {
        out.push_str(&format!(
            "\n…\n[lines {offset}-{end} of {total}; continue with offset={}]",
            end + 1
        ));
    }
    out
}
