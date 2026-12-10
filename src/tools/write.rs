use super::arg;

pub fn run(args: &serde_json::Value) -> String {
    let (Some(path), Some(content)) = (arg(args, "path"), arg(args, "content")) else {
        return "error: 'path' and 'content' are required".into();
    };
    // An existing FIFO/device would block the write forever; only regular
    // files (or a fresh path) are safe targets.
    // A path that cannot be examined is refused too: the guard must not be
    // skipped exactly where the file type is unknown.
    match std::fs::metadata(path) {
        Ok(m) if !m.is_file() => return "error: target exists and is not a regular file".into(),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return format!("error: {e}"),
    }
    match super::write_file_atomically(path, content) {
        Ok(()) => format!("wrote {} bytes to {path}", content.len()),
        Err(e) => format!("error: {e}"),
    }
}
