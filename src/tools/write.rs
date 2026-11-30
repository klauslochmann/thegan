use super::arg;

pub fn run(args: &serde_json::Value) -> String {
    let (Some(path), Some(content)) = (arg(args, "path"), arg(args, "content")) else {
        return "error: 'path' and 'content' are required".into();
    };
    match std::fs::write(path, content) {
        Ok(()) => format!("wrote {} bytes to {path}", content.len()),
        Err(e) => format!("error: {e}"),
    }
}
