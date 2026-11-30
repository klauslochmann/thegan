use super::arg;

pub fn run(args: &serde_json::Value) -> String {
    let Some(path) = arg(args, "path") else {
        return "error: missing 'path'".into();
    };
    match std::fs::read_to_string(path) {
        Ok(content) if content.is_empty() => "(empty file)".into(),
        Ok(content) => content,
        Err(e) => format!("error: {e}"),
    }
}
