use super::arg;

pub fn run(args: &serde_json::Value) -> String {
    let (Some(path), Some(old), Some(new)) =
        (arg(args, "path"), arg(args, "old"), arg(args, "new"))
    else {
        return "error: 'path', 'old' and 'new' are required".into();
    };
    if old.is_empty() {
        return "error: 'old' must not be empty".into();
    }
    if let Err(e) = super::check_regular_file(path) {
        return format!("error: {e}");
    }
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => return format!("error: {e}"),
    };
    let n = content.matches(old).count();
    if n == 0 {
        return format!("error: 'old' text not found in {path}");
    }
    if n > 1 {
        return format!(
            "error: 'old' matches {n} places in {path}; add surrounding context so it is unique"
        );
    }
    let updated = content.replacen(old, new, 1);
    match std::fs::write(path, updated) {
        Ok(()) => format!("edited {path}"),
        Err(e) => format!("error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::run;
    use serde_json::json;

    #[test]
    fn rejects_ambiguous_and_empty() {
        let p = std::env::temp_dir().join(format!("thegan-edit-{}", std::process::id()));
        std::fs::write(&p, "a b a").unwrap();
        let path = p.to_str().unwrap();
        assert!(run(&json!({"path": path, "old": "a", "new": "x"})).contains("2 places"));
        assert!(run(&json!({"path": path, "old": "", "new": "x"})).contains("empty"));
        assert!(run(&json!({"path": path, "old": "b", "new": "x"})).starts_with("edited"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "a x a");
        let _ = std::fs::remove_file(&p);
    }
}
