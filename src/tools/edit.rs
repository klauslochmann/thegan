use super::arg;

pub fn run(args: &serde_json::Value) -> String {
    let (Some(path), Some(old), Some(new)) =
        (arg(args, "path"), arg(args, "old"), arg(args, "new"))
    else {
        return "error: 'path', 'old' and 'new' are required".into();
    };
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => return format!("error: {e}"),
    };
    if !content.contains(old) {
        return format!("error: 'old' text not found in {path}");
    }
    let updated = content.replacen(old, new, 1);
    match std::fs::write(path, updated) {
        Ok(()) => format!("edited {path}"),
        Err(e) => format!("error: {e}"),
    }
}
