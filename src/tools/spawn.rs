//! `spawn` — start a detached background job that outlives the turn.
//!
//! The bash tool kills its whole process group on timeout/stop, by design.
//! Long compute jobs (benchmarks, builds, downloads) therefore need a first-
//! class home: spawn runs the command in a new session (setsid), logs to
//! `<memory dir>/jobs/<name>/`, and returns immediately. Later turns poll
//! with `jobs`, read `log` with the read tool, or `stop` the job.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::arg;

/// Cap on concurrently running jobs, so a confused model cannot fork-bomb
/// the host through the one tool that deliberately escapes the group kill.
const MAX_RUNNING: usize = 8;
/// Bytes of the log tail returned by `jobs`.
const LOG_TAIL: u64 = 2048;

fn jobs_root() -> PathBuf {
    let dir = std::env::var("THEGAN_MEMORY_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::config::data_dir().join("thegan"));
    dir.join("jobs")
}

/// Job names become directory names: keep them boring and traversal-free.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn run(args: &serde_json::Value) -> String {
    #[cfg(not(unix))]
    {
        let _ = args;
        return "error: spawn is only supported on unix".into();
    }
    #[cfg(unix)]
    {
        let action = arg(args, "action").unwrap_or("start");
        match action {
            "start" => start(args),
            "list" => list(),
            "stop" => stop(args),
            other => format!("error: unknown action '{other}' (start, list, stop)"),
        }
    }
}

fn start(args: &serde_json::Value) -> String {
    let Some(command) = arg(args, "command") else {
        return "error: missing 'command'".into();
    };
    let Some(name) = arg(args, "name") else {
        return "error: missing 'name' (short id: letters, digits, -, _)".into();
    };
    if !valid_name(name) {
        return "error: invalid name (1-64 chars of letters, digits, '-', '_')".into();
    }
    let root = jobs_root();
    let dir = root.join(name);
    if dir.exists() {
        return format!(
            "error: job '{name}' already exists ({}); pick a new name or stop/remove the old one",
            dir.display()
        );
    }
    let running = count_running(&root);
    if running >= MAX_RUNNING {
        return format!("error: {running} jobs already running (limit {MAX_RUNNING}); stop one first");
    }
    if let Err(e) = fs::create_dir_all(&dir) {
        return format!("error: cannot create {}: {e}", dir.display());
    }
    let log_path = dir.join("log");
    let log = match fs::File::create(&log_path) {
        Ok(f) => f,
        Err(e) => return format!("error: cannot create log: {e}"),
    };
    let log_err = match log.try_clone() {
        Ok(f) => f,
        Err(e) => return format!("error: cannot clone log handle: {e}"),
    };

    // Wrap in a subshell so the exit-code recorder runs even when the command
    // itself calls `exit` (a plain `cmd; echo $?` line would be skipped then).
    let wrapped = format!(
        "( {command}\n); printf '%s\\n' $? > '{}'",
        dir.join("exit").display()
    );
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&wrapped)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .current_dir(&dir);
    // New session: the job escapes the bash-style process-group kill and
    // survives turn timeouts, /stop and even a thegan restart.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc_setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return format!("error: spawn failed: {e}"),
    };
    let pid = child.id();
    // The wrapper is a direct child; reaping it is cheap and keeps `ps` clean
    // for the common short job. Long jobs are reparented to init on exit of
    // this process — fine, status comes from the exit file, not wait().
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });
    if let Err(e) = fs::write(dir.join("pid"), format!("{pid}\n")) {
        return format!("error: cannot write pid file: {e}");
    }
    let _ = fs::write(dir.join("command"), format!("{command}\n"));
    format!(
        "job '{name}' started (pid {pid})\nlog: {}\nexit code will appear in {}/exit when done; poll with jobs action=list",
        log_path.display(),
        dir.display()
    )
}

#[cfg(unix)]
fn libc_setsid() -> i32 {
    extern "C" {
        fn setsid() -> i32;
    }
    // SAFETY: plain libc call, no pointers.
    unsafe { setsid() }
}

fn list() -> String {
    let root = jobs_root();
    let entries = match fs::read_dir(&root) {
        Ok(e) => e,
        Err(_) => return "no jobs".into(),
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    if dirs.is_empty() {
        return "no jobs".into();
    }
    let mut out = String::new();
    for dir in dirs {
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        out.push_str(&format!("== {name}: {}\n", status(&dir)));
        if let Ok(cmd) = fs::read_to_string(dir.join("command")) {
            out.push_str(&format!("command: {}\n", cmd.trim_end()));
        }
        out.push_str(&format!("log: {}\n", dir.join("log").display()));
        if let Some(tail) = log_tail(&dir.join("log")) {
            if !tail.trim().is_empty() {
                out.push_str("--- log tail ---\n");
                out.push_str(&tail);
                if !tail.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
    }
    out
}

/// running | exited N | stopped (pid gone, no exit code) | unknown
fn status(dir: &Path) -> String {
    if let Ok(code) = fs::read_to_string(dir.join("exit")) {
        return format!("exited {}", code.trim());
    }
    match read_pid(dir) {
        Some(pid) if pid_alive(pid) => format!("running (pid {pid})"),
        Some(_) => "stopped (process gone, no exit code — killed or crashed)".into(),
        None => "unknown (no pid file)".into(),
    }
}

fn read_pid(dir: &Path) -> Option<u32> {
    fs::read_to_string(dir.join("pid")).ok()?.trim().parse().ok()
}

fn count_running(root: &Path) -> usize {
    fs::read_dir(root)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir() && status(p).starts_with("running"))
                .count()
        })
        .unwrap_or(0)
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // /proc check, no signal sent: exists and not a zombie.
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // State follows the (comm) field, which may itself contain spaces.
    match stat.rsplit_once(") ") {
        Some((_, rest)) => !rest.starts_with('Z'),
        None => false,
    }
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    false
}

fn stop(args: &serde_json::Value) -> String {
    let Some(name) = arg(args, "name") else {
        return "error: missing 'name'".into();
    };
    if !valid_name(name) {
        return "error: invalid name".into();
    }
    let dir = jobs_root().join(name);
    if !dir.is_dir() {
        return format!("error: no job '{name}'");
    }
    let Some(pid) = read_pid(&dir) else {
        return format!("error: job '{name}' has no pid file");
    };
    if !pid_alive(pid) {
        return format!("job '{name}' is not running ({})", status(&dir));
    }
    #[cfg(unix)]
    {
        // The job owns a session, so its pid is also its pgid: kill the group
        // to take grandchildren down with it.
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let Ok(p) = i32::try_from(pid) else {
            return "error: pid out of range".into();
        };
        // SAFETY: plain libc call.
        let rc = unsafe { kill(-p, 9) };
        if rc != 0 {
            // Group may not exist (job called setsid again); fall back to pid.
            let rc = unsafe { kill(p, 9) };
            if rc != 0 {
                return format!(
                    "error: kill failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        format!("job '{name}' (pid {pid}) killed")
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        "error: stop is only supported on unix".into()
    }
}

/// Last LOG_TAIL bytes of the log, from a line boundary.
fn log_tail(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let skip = len.saturating_sub(LOG_TAIL);
    f.seek(SeekFrom::Start(skip)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let mut s = String::from_utf8_lossy(&buf).into_owned();
    if skip > 0 {
        if let Some(pos) = s.find('\n') {
            s = s[pos + 1..].to_string();
        }
        s = format!("…\n{s}");
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// Tests share THEGAN_MEMORY_DIR (process-wide env), so serialize them.
    static LOCK: Mutex<()> = Mutex::new(());

    fn setup() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("thegan-spawn-test-{}", std::process::id()));
        std::env::set_var("THEGAN_MEMORY_DIR", &dir);
        dir
    }

    #[cfg(unix)]
    #[test]
    fn start_run_exit_and_survive() {
        let _g = LOCK.lock().unwrap();
        setup();
        let out = run(&json!({"action":"start","name":"t-ok","command":"echo hello; exit 3"}));
        assert!(out.contains("started"), "{out}");
        // Wait for the exit file.
        let dir = jobs_root().join("t-ok");
        for _ in 0..100 {
            if dir.join("exit").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(fs::read_to_string(dir.join("exit")).unwrap().trim(), "3");
        let listed = run(&json!({"action":"list"}));
        assert!(listed.contains("t-ok: exited 3"), "{listed}");
        assert!(listed.contains("hello"), "{listed}");
        // Duplicate name rejected.
        let dup = run(&json!({"action":"start","name":"t-ok","command":"true"}));
        assert!(dup.contains("already exists"), "{dup}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stop_kills_running_job_and_grandchildren() {
        let _g = LOCK.lock().unwrap();
        setup();
        let out = run(&json!({"action":"start","name":"t-stop","command":"sleep 300 & wait"}));
        assert!(out.contains("started"), "{out}");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let listed = run(&json!({"action":"list"}));
        assert!(listed.contains("t-stop: running"), "{listed}");
        let out = run(&json!({"action":"stop","name":"t-stop"}));
        assert!(out.contains("killed"), "{out}");
        std::thread::sleep(std::time::Duration::from_millis(200));
        let dir = jobs_root().join("t-stop");
        assert!(!status(&dir).starts_with("running"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_bad_names() {
        let _g = LOCK.lock().unwrap();
        setup();
        for name in ["", "../evil", "a/b", "with space"] {
            let out = run(&json!({"action":"start","name":name,"command":"true"}));
            assert!(out.contains("error"), "{name}: {out}");
        }
    }
}