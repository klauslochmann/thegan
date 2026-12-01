use super::arg;

pub fn run(args: &serde_json::Value) -> String {
    let (Some(path), Some(content)) = (arg(args, "path"), arg(args, "content")) else {
        return "error: 'path' and 'content' are required".into();
    };
    // An existing FIFO/device would block the write forever; only regular
    // files (or a fresh path) are safe targets.
    if let Ok(m) = std::fs::metadata(path) {
        if !m.is_file() {
            return "error: target exists and is not a regular file".into();
        }
    }
    match std::fs::write(path, content) {
        Ok(()) => format!("wrote {} bytes to {path}", content.len()),
        Err(e) => format!("error: {e}"),
    }
}
