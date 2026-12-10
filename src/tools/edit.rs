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
    match super::write_file_atomically(path, &updated) {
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

/// Reproduces finding F45 of the errwise review of 2026-12-10
/// (see `thegan-errwise-review/verification.md`). Fails while the defect exists.
#[cfg(all(test, target_os = "linux"))]
mod errwise_findings {
    use serde_json::json;

    const CHILD_ENV: &str = "THEGAN_ERRWISE_F45_CHILD";

    #[repr(C)]
    struct Rlimit {
        cur: u64,
        max: u64,
    }
    extern "C" {
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
        fn signal(sig: i32, handler: usize) -> usize;
    }
    const RLIMIT_FSIZE: i32 = 1;
    const SIGXFSZ: i32 = 25;
    const SIG_IGN: usize = 1;

    /// F45: `edit` rewrites the file in place with `fs::write`, which
    /// truncates first. A write that then fails (simulated with a 16-byte
    /// file size limit, standing in for a full disk) leaves the file neither
    /// old nor new: the original content is destroyed.
    #[test]
    fn errwise_f45_failed_edit_keeps_the_original_file() {
        if let Ok(path) = std::env::var(CHILD_ENV) {
            // Child process: limit file size, then run the edit.
            unsafe {
                signal(SIGXFSZ, SIG_IGN);
                assert_eq!(setrlimit(RLIMIT_FSIZE, &Rlimit { cur: 16, max: 16 }), 0);
            }
            let new = "x".repeat(200);
            let out = super::run(&json!({"path": path, "old": "TARGET", "new": new}));
            println!("edit result: {out}");
            return;
        }
        let path = std::env::temp_dir().join(format!("thegan-errwise-f45-{}", std::process::id()));
        let original = "keep me: TARGET";
        std::fs::write(&path, original).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tools::edit::errwise_findings::errwise_f45_failed_edit_keeps_the_original_file", "--nocapture"])
            .env(CHILD_ENV, &path)
            .status()
            .unwrap();
        assert!(status.success(), "child test process failed");
        let after = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(
            after == original || after.len() == original.len() + 200 - "TARGET".len(),
            "file left corrupted after a failed edit: {after:?}"
        );
    }
}
