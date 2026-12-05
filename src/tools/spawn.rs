//! `spawn` — start a detached background job that outlives the turn.
//!
//! The bash tool kills its whole process group on timeout/stop, by design.
//! Long compute jobs (benchmarks, builds, downloads) therefore need a first-
//! class home: spawn runs the command in a new session (setsid), logs to
//! `<memory dir>/jobs/<name>/`, and returns immediately. Later turns poll
//! with `spawn action=list`, read `log` with the read tool, or `stop` the job.
//!
//! Nothing in the job process has to report anything: the running service
//! watches the job directory itself (`prime` once at startup, then `poll`
//! every few seconds). `poll` only reports terminal jobs; the caller confirms
//! delivery with `mark_notified`. A crash between delivery and the marker can
//! therefore repeat a notice, but a finished job is never silently lost.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::arg;

/// Cap on concurrently running jobs, so a confused model cannot fork-bomb
/// the host through the one tool that deliberately escapes the group kill.
const MAX_RUNNING: usize = 8;
/// Bytes of the log tail returned by `spawn action=list`.
const LOG_TAIL: u64 = 2048;
/// Marker written once the running service has delivered a finished job's
/// notice to the chat queue.
const NOTIFIED: &str = "notified";
/// Marker written by `stop`, so a job we killed on purpose is not reported as
/// having finished. A job that merely crashed still is — that is the case the
/// watcher exists for.
const STOPPED: &str = "stopped";

/// `<memory dir>/jobs`, the one place job directories live.
pub(crate) fn jobs_root(memory_dir: &Path) -> PathBuf {
    memory_dir.join("jobs")
}

/// A background job the service should tell the owner about.
#[derive(Debug)]
pub(crate) struct FinishedJob {
    pub name: String,
    /// The exit code when the wrapper recorded one, otherwise why not.
    pub outcome: String,
}

/// Identity of a spawned process, recorded at start and re-checked before a
/// kill. The start time defeats PID reuse; pgid/sid prove the process still
/// belongs to the job's own session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcIdentity {
    pid: u32,
    start: Option<u64>,
    pgid: Option<u32>,
    sid: Option<u32>,
}

/// Terminal-state scan for the service watcher. Reports every job that has
/// reached a terminal state and has no `notified` marker yet. It does not
/// claim the job: the caller must call `mark_notified` after the notice is
/// safely queued, otherwise the job is reported again on the next tick.
pub(crate) fn poll(root: &Path) -> Vec<FinishedJob> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dir in entries.filter_map(|e| e.ok().map(|e| e.path())) {
        if !dir.is_dir() || dir.join(NOTIFIED).exists() {
            continue;
        }
        let Some(outcome) = terminal_state(&dir) else {
            continue;
        };
        let name = dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        out.push(FinishedJob { name, outcome });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Confirm that a finished job's notice was handed to the chat queue. Written
/// after delivery, so a crash in between can duplicate a notice but cannot
/// lose one.
pub(crate) fn mark_notified(root: &Path, name: &str, outcome: &str) {
    let dir = root.join(name);
    if !dir.is_dir() {
        return;
    }
    let _ = fs::write(dir.join(NOTIFIED), format!("{outcome}\n"));
}

/// Mark every already-finished job as reported without a word. Called once at
/// service start, so a restart does not replay the backlog of the whole job
/// directory into the chat.
pub(crate) fn prime(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for dir in entries.filter_map(|e| e.ok().map(|e| e.path())) {
        if !dir.is_dir() || dir.join(NOTIFIED).exists() {
            continue;
        }
        if let Some(outcome) = terminal_state(&dir) {
            let _ = fs::write(dir.join(NOTIFIED), format!("{outcome} (before startup)\n"));
        }
    }
}

/// The job's terminal state, or `None` while it may still be running: the
/// wrapper's exit code, an explicit `stop`, or a pid that is gone without
/// either (killed, OOM or crashed).
fn terminal_state(dir: &Path) -> Option<String> {
    if let Some(code) = read_exit(dir) {
        return Some(format!("exit {code}{}", session_note(dir)));
    }
    if dir.join(STOPPED).exists() {
        return Some("stopped".into());
    }
    match read_identity(dir) {
        Some(id) if process_matches(&id) => None,
        // No pid at all: the job never got going.
        None => Some("no pid recorded (never started?)".into()),
        Some(_) => Some("no exit code — killed or crashed".into()),
    }
}

/// An exit file is only meaningful once complete; the wrapper writes it via
/// rename, so an empty value means a legacy/corrupt file, not a real code.
fn read_exit(dir: &Path) -> Option<String> {
    let code = fs::read_to_string(dir.join("exit")).ok()?;
    let code = code.trim();
    (!code.is_empty()).then(|| code.to_string())
}

/// Suffix for a job whose wrapper exited but whose session still has live
/// members (e.g. `some-daemon &`). Empty when the session is gone or the
/// platform cannot inspect it.
fn session_note(dir: &Path) -> String {
    let Some(id) = read_identity(dir) else {
        return String::new();
    };
    let sid = id.sid.unwrap_or(id.pid);
    match session_members(sid) {
        Some(pids) if !pids.is_empty() => format!(
            " ({} process{} still running in the job session)",
            pids.len(),
            if pids.len() == 1 { "" } else { "es" }
        ),
        _ => String::new(),
    }
}

/// Job names become directory names: keep them boring and traversal-free.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn run(args: &serde_json::Value, root: &Path) -> String {
    #[cfg(not(unix))]
    {
        let _ = (args, root);
        return "error: spawn is only supported on unix".into();
    }
    #[cfg(unix)]
    {
        let action = arg(args, "action").unwrap_or("start");
        match action {
            "start" => start(args, root),
            "list" => list(root),
            "stop" => stop(args, root),
            other => format!("error: unknown action '{other}' (start, list, stop)"),
        }
    }
}

fn start(args: &serde_json::Value, root: &Path) -> String {
    let Some(command) = arg(args, "command") else {
        return "error: missing 'command'".into();
    };
    let Some(name) = arg(args, "name") else {
        return "error: missing 'name' (short id: letters, digits, -, _)".into();
    };
    if !valid_name(name) {
        return "error: invalid name (1-64 chars of letters, digits, '-', '_')".into();
    }
    let dir = root.join(name);
    if dir.exists() {
        return format!(
            "error: job '{name}' already exists ({}); pick a new name or stop/remove the old one",
            dir.display()
        );
    }
    let running = count_running(root);
    if running >= MAX_RUNNING {
        return format!(
            "error: {running} jobs already running (limit {MAX_RUNNING}); stop one first"
        );
    }
    if let Err(e) = fs::create_dir_all(&dir) {
        return format!("error: cannot create {}: {e}", dir.display());
    }
    let log_path = dir.join("log");
    let log = match fs::File::create(&log_path) {
        Ok(f) => f,
        Err(e) => {
            cleanup_failed_start(&dir);
            return format!("error: cannot create log: {e}");
        }
    };
    let log_err = match log.try_clone() {
        Ok(f) => f,
        Err(e) => {
            cleanup_failed_start(&dir);
            return format!("error: cannot clone log handle: {e}");
        }
    };

    // Wrap in a subshell so the exit-code recorder runs even when the command
    // itself calls `exit` (a plain `cmd; echo $?` line would be skipped then).
    // The exit path is passed as a positional parameter, never interpolated
    // into the script, so spaces/quotes in THEGAN_MEMORY_DIR are harmless.
    // The temp file is renamed so a concurrent poll sees a complete code.
    let exit_path = dir.join("exit");
    let wrapped = format!(
        "( {command}\n); code=$?; printf '%s\\n' \"$code\" > \"$1.tmp.$$\" && mv \"$1.tmp.$$\" \"$1\""
    );
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(wrapped)
        .arg("thegan-job")
        .arg(&exit_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .current_dir(&dir);
    // New session: the job escapes the bash-style process-group kill and
    // survives turn timeouts and /stop. Surviving a service restart requires
    // the unit to use KillMode=process (see contrib/thegan.service); setsid
    // alone does not escape systemd's control-group kill.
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
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            cleanup_failed_start(&dir);
            return format!("error: spawn failed: {e}");
        }
    };
    let pid = child.id();
    let identity = current_identity(pid).unwrap_or(ProcIdentity {
        pid,
        start: None,
        pgid: Some(pid),
        sid: Some(pid),
    });
    if let Err(e) = write_identity(&dir, &identity) {
        // Do not leave an untracked running job behind.
        let _ = kill_job(pid, identity.pgid.unwrap_or(pid));
        let _ = child.wait();
        cleanup_failed_start(&dir);
        return format!("error: cannot write pid file: {e}");
    }
    let _ = fs::write(dir.join("command"), format!("{command}\n"));
    // The wrapper is a direct child; reaping it is cheap and keeps `ps` clean
    // for the common short job. Long jobs are reparented to init on exit of
    // this process — fine, status comes from the exit file, not wait().
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    format!(
        "job '{name}' started (pid {pid})\nlog: {}\nexit code will appear in {}/exit when done; poll with spawn action=list",
        log_path.display(),
        dir.display()
    )
}

/// Remove only the files this module creates, then the directory if it is
/// empty. A foreign file (a race, or a user's own artifact) keeps the
/// directory alive instead of being deleted.
fn cleanup_failed_start(dir: &Path) {
    for name in ["log", "pid", "pid.tmp", "command", "exit"] {
        let _ = fs::remove_file(dir.join(name));
    }
    let _ = fs::remove_dir(dir);
}

#[cfg(unix)]
fn libc_setsid() -> i32 {
    extern "C" {
        fn setsid() -> i32;
    }
    // SAFETY: plain libc call, no pointers.
    unsafe { setsid() }
}

fn write_identity(dir: &Path, id: &ProcIdentity) -> std::io::Result<()> {
    let mut text = format!("pid={}\n", id.pid);
    if let Some(start) = id.start {
        text.push_str(&format!("start={start}\n"));
    }
    if let Some(pgid) = id.pgid {
        text.push_str(&format!("pgid={pgid}\n"));
    }
    if let Some(sid) = id.sid {
        text.push_str(&format!("sid={sid}\n"));
    }
    let tmp = dir.join("pid.tmp");
    fs::write(&tmp, text)?;
    fs::rename(tmp, dir.join("pid"))
}

/// Read the identity file. A legacy file containing only the pid still works,
/// but is treated more strictly before a kill (see `process_matches`).
fn read_identity(dir: &Path) -> Option<ProcIdentity> {
    let text = fs::read_to_string(dir.join("pid")).ok()?;
    let mut id = ProcIdentity {
        pid: 0,
        start: None,
        pgid: None,
        sid: None,
    };
    let mut have_pid = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some((key, value)) = line.split_once('=') {
            match key {
                "pid" => {
                    id.pid = value.parse().ok()?;
                    have_pid = true;
                }
                "start" => id.start = value.parse().ok(),
                "pgid" => id.pgid = value.parse().ok(),
                "sid" => id.sid = value.parse().ok(),
                _ => {}
            }
        } else if !have_pid {
            id.pid = line.parse().ok()?;
            have_pid = true;
        }
    }
    have_pid.then_some(id)
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct ProcStat {
    state: char,
    pgid: u32,
    session: u32,
    starttime: u64,
}

/// `/proc/<pid>/stat`, parsed past the `(comm)` field (which may contain
/// spaces and parentheses).
#[cfg(target_os = "linux")]
fn proc_stat(pid: u32) -> Option<ProcStat> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.rsplit_once(") ")?.1;
    let f: Vec<&str> = rest.split_whitespace().collect();
    Some(ProcStat {
        state: f.first()?.chars().next()?,
        pgid: f.get(2)?.parse().ok()?,
        session: f.get(3)?.parse().ok()?,
        starttime: f.get(19)?.parse().ok()?,
    })
}

#[cfg(target_os = "linux")]
fn current_identity(pid: u32) -> Option<ProcIdentity> {
    let stat = proc_stat(pid)?;
    if stat.state == 'Z' {
        return None;
    }
    Some(ProcIdentity {
        pid,
        start: Some(stat.starttime),
        pgid: Some(stat.pgid),
        sid: Some(stat.session),
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn current_identity(pid: u32) -> Option<ProcIdentity> {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let p = i32::try_from(pid).ok()?;
    // SAFETY: signal 0 only checks existence/permission.
    if unsafe { kill(p, 0) } != 0 {
        return None;
    }
    let ps = Command::new("ps")
        .args(["-o", "stat=,pgid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !ps.status.success() {
        return None;
    }
    let line = String::from_utf8(ps.stdout).ok()?;
    let line = line.trim();
    if line.is_empty() || line.starts_with('Z') {
        return None;
    }
    // No /proc: pgid is available from ps, start time is not portable.
    let pgid = line.split_whitespace().nth(1).and_then(|s| s.parse().ok());
    Some(ProcIdentity {
        pid,
        start: None,
        pgid,
        sid: None,
    })
}

#[cfg(not(unix))]
fn current_identity(_pid: u32) -> Option<ProcIdentity> {
    None
}

/// True only if the recorded process is still the same live process. A
/// pid-only legacy record must at least still be a session leader, which is
/// what every spawn job is.
fn process_matches(id: &ProcIdentity) -> bool {
    let Some(current) = current_identity(id.pid) else {
        return false;
    };
    if let (Some(recorded), Some(now)) = (id.start, current.start) {
        if recorded != now {
            return false;
        }
    }
    if let (Some(recorded), Some(now)) = (id.pgid, current.pgid) {
        if recorded != now {
            return false;
        }
    }
    if let (Some(recorded), Some(now)) = (id.sid, current.sid) {
        if recorded != now {
            return false;
        }
    }
    if id.start.is_none() && id.pgid.is_none() && id.sid.is_none() {
        // Legacy record with only a pid: require the process to still lead
        // its own process group where we can inspect it. Session id is not
        // available on macOS, so there the group check is the strict one.
        let leads_group = current.pgid == Some(id.pid);
        let in_own_session = current.sid.is_none_or(|sid| sid == id.pid);
        return leads_group && in_own_session;
    }
    true
}

/// Live members of a job's session, excluding the wrapper itself. `None`
/// means the platform cannot inspect sessions (non-Linux).
#[cfg(target_os = "linux")]
fn session_members(sid: u32) -> Option<Vec<u32>> {
    let mut members = Vec::new();
    for entry in fs::read_dir("/proc").ok()? {
        let name = entry.ok()?.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == sid {
            continue;
        }
        if let Some(stat) = proc_stat(pid) {
            if stat.session == sid && stat.state != 'Z' {
                members.push(pid);
            }
        }
    }
    Some(members)
}

#[cfg(not(target_os = "linux"))]
fn session_members(_sid: u32) -> Option<Vec<u32>> {
    None
}

fn list(root: &Path) -> String {
    let entries = match fs::read_dir(root) {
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

/// Compact job list for the `/jobs` chat command: one line per job, newest
/// first, truncated so a long history cannot produce an oversized message.
pub(crate) fn summary(root: &Path) -> String {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return "No jobs.".into(),
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    if dirs.is_empty() {
        return "No jobs.".into();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut running = 0usize;
    for dir in &dirs {
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        let st = status(dir);
        if st.starts_with("running") {
            running += 1;
        }
        let cmd = fs::read_to_string(dir.join("command"))
            .map(|c| crate::log::snippet(c.trim_end(), 70))
            .unwrap_or_default();
        lines.push(format!("{name}: {st} — {cmd}"));
    }
    let total = lines.len();
    let shown: Vec<String> = lines.into_iter().rev().take(25).collect();
    let mut out = format!("Jobs: {total} ({running} running)\n");
    for line in shown {
        out.push_str(&line);
        out.push('\n');
    }
    if total > 25 {
        out.push_str(&format!("… {} older job(s) not shown\n", total - 25));
    }
    out.push_str(&format!("Dir: {}", root.display()));
    out
}

/// running | exited N | stopped (pid gone, no exit code) | unknown
fn status(dir: &Path) -> String {    if let Some(code) = read_exit(dir) {
        return format!("exited {code}{}", session_note(dir));
    }
    match read_identity(dir) {
        Some(id) if process_matches(&id) => format!("running (pid {})", id.pid),
        Some(_) => "stopped (process gone, no exit code — killed or crashed)".into(),
        None => "unknown (no pid file)".into(),
    }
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
fn kill_job(pid: u32, pgid: u32) -> std::io::Result<()> {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let p = i32::try_from(pid).map_err(|_| std::io::Error::other("pid out of range"))?;
    let g = i32::try_from(pgid).map_err(|_| std::io::Error::other("pgid out of range"))?;
    // SAFETY: plain libc calls.
    if unsafe { kill(-g, 9) } != 0 {
        // The group may not exist (job called setsid again); fall back to pid.
        if unsafe { kill(p, 9) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn kill_job(_pid: u32, _pgid: u32) -> std::io::Result<()> {
    Err(std::io::Error::other("not supported on this platform"))
}

fn stop(args: &serde_json::Value, root: &Path) -> String {
    let Some(name) = arg(args, "name") else {
        return "error: missing 'name'".into();
    };
    if !valid_name(name) {
        return "error: invalid name".into();
    }
    let dir = root.join(name);
    if !dir.is_dir() {
        return format!("error: no job '{name}'");
    }
    let Some(id) = read_identity(&dir) else {
        return format!("error: job '{name}' has no pid file");
    };
    // Never signal a bare pid: it may have been recycled since the job ended.
    if !process_matches(&id) {
        return format!("job '{name}' is not running ({})", status(&dir));
    }
    // Write the marker before signalling: the service watcher must see an
    // intentional stop as its own terminal state, not as a crash.
    let _ = fs::write(dir.join(STOPPED), "stopped by request\n");
    let pgid = id.pgid.unwrap_or(id.pid);
    match kill_job(id.pid, pgid) {
        Ok(()) => format!("job '{name}' (pid {}) killed", id.pid),
        Err(e) => format!("error: kill failed: {e}"),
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

    /// Each test gets its own job root; no process-wide environment variable
    /// is touched, so tests can run in parallel and cannot leak state.
    fn setup(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("thegan-spawn-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wait_for_exit(dir: &Path) {
        for _ in 0..100 {
            if dir.join("exit").exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("job did not write its exit file");
    }

    /// A finished job is reported by poll, claimed with mark_notified, and
    /// `prime` claims the backlog without reporting it.
    #[cfg(unix)]
    #[test]
    fn reports_a_finished_job_once() {
        let root = setup("once");
        let out = run(
            &json!({"action":"start","name":"t-done","command":"exit 0"}),
            &root,
        );
        assert!(out.contains("started"), "{out}");
        let dir = root.join("t-done");
        wait_for_exit(&dir);
        let mut seen = Vec::new();
        for _ in 0..100 {
            seen = poll(&root);
            if !seen.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(seen.len(), 1, "expected exactly one report");
        assert_eq!(seen[0].name, "t-done");
        assert_eq!(seen[0].outcome, "exit 0");
        // Unacknowledged: reported again rather than lost.
        assert_eq!(poll(&root).len(), 1);
        mark_notified(&root, &seen[0].name, &seen[0].outcome);
        assert!(poll(&root).is_empty());
        // Prime marks a fresh terminal job without reporting it.
        fs::remove_file(dir.join(NOTIFIED)).unwrap();
        prime(&root);
        assert!(poll(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    /// A running job is not a finished one, and a job that was stopped on
    /// purpose is reported as stopped, not as a crash.
    #[cfg(unix)]
    #[test]
    fn running_job_is_not_reported_and_stop_is_marked() {
        let root = setup("running");
        let out = run(
            &json!({"action":"start","name":"t-run","command":"sleep 300 & wait"}),
            &root,
        );
        assert!(out.contains("started"), "{out}");
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(poll(&root).is_empty(), "a running job must not be reported");
        let out = run(&json!({"action":"stop","name":"t-run"}), &root);
        assert!(out.contains("killed"), "{out}");
        let reported = poll(&root);
        assert_eq!(reported.len(), 1, "{reported:?}");
        assert_eq!(reported[0].outcome, "stopped");
        let _ = fs::remove_dir_all(&root);
    }

    /// The `stopped` marker makes a stop terminal even when the process is
    /// still winding down.
    #[test]
    fn stopped_marker_is_terminal() {
        let dir = std::env::temp_dir().join(format!("thegan-spawn-term-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("pid"), "1\n").unwrap();
        fs::write(dir.join(STOPPED), "stopped by request\n").unwrap();
        assert_eq!(terminal_state(&dir).as_deref(), Some("stopped"));
        fs::write(dir.join("exit"), "0\n").unwrap();
        assert_eq!(terminal_state(&dir).as_deref(), Some("exit 0"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn start_run_exit_and_survive() {
        let root = setup("survive");
        let out = run(
            &json!({"action":"start","name":"t-ok","command":"echo hello; exit 3"}),
            &root,
        );
        assert!(out.contains("started"), "{out}");
        let dir = root.join("t-ok");
        wait_for_exit(&dir);
        assert_eq!(fs::read_to_string(dir.join("exit")).unwrap().trim(), "3");
        let listed = run(&json!({"action":"list"}), &root);
        assert!(listed.contains("t-ok: exited 3"), "{listed}");
        assert!(listed.contains("hello"), "{listed}");
        // Duplicate name rejected.
        let dup = run(
            &json!({"action":"start","name":"t-ok","command":"true"}),
            &root,
        );
        assert!(dup.contains("already exists"), "{dup}");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn stop_kills_running_job_and_grandchildren() {
        let root = setup("stop");
        let out = run(
            &json!({"action":"start","name":"t-stop","command":"sleep 300 & wait"}),
            &root,
        );
        assert!(out.contains("started"), "{out}");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let listed = run(&json!({"action":"list"}), &root);
        assert!(listed.contains("t-stop: running"), "{listed}");
        let out = run(&json!({"action":"stop","name":"t-stop"}), &root);
        assert!(out.contains("killed"), "{out}");
        std::thread::sleep(std::time::Duration::from_millis(200));
        let dir = root.join("t-stop");
        assert!(!status(&dir).starts_with("running"));
        let _ = fs::remove_dir_all(&root);
    }

    /// The exit path is passed as a positional parameter, so a job directory
    /// with spaces and shell metacharacters still yields a clean exit file.
    #[cfg(unix)]
    #[test]
    fn exit_code_survives_shell_special_job_root() {
        let base = setup("special");
        let root = base.join("dir with spaces and 'quotes' $x");
        fs::create_dir_all(&root).unwrap();
        let out = run(
            &json!({"action":"start","name":"t-special","command":"exit 7"}),
            &root,
        );
        assert!(out.contains("started"), "{out}");
        let dir = root.join("t-special");
        wait_for_exit(&dir);
        assert_eq!(fs::read_to_string(dir.join("exit")).unwrap().trim(), "7");
        assert!(poll(&root).iter().any(|j| j.outcome == "exit 7"));
        let _ = fs::remove_dir_all(&base);
    }

    /// A wrapper that leaves a background child is reported as exited, but
    /// the notice says the session is not fully gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn background_child_is_reported_as_still_running() {
        let root = setup("child");
        let out = run(
            &json!({"action":"start","name":"t-child","command":"sleep 60 & echo $! > child.pid; exit 0"}),
            &root,
        );
        assert!(out.contains("started"), "{out}");
        let dir = root.join("t-child");
        wait_for_exit(&dir);
        let mut seen = Vec::new();
        for _ in 0..100 {
            seen = poll(&root);
            if !seen.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(
            seen[0].outcome.contains("still running in the job session"),
            "{}",
            seen[0].outcome
        );
        // Clean up the deliberately orphaned child.
        if let Ok(pid) = fs::read_to_string(dir.join("child.pid")) {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                unsafe {
                    extern "C" {
                        fn kill(pid: i32, sig: i32) -> i32;
                    }
                    kill(pid, 9);
                }
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A forged pid file must not make stop signal an unrelated process.
    #[cfg(target_os = "linux")]
    #[test]
    fn stop_refuses_a_reused_pid() {
        let root = setup("reuse");
        let dir = root.join("t-reuse");
        fs::create_dir_all(&dir).unwrap();
        // PID 1 exists but its start time cannot match this forged record.
        fs::write(dir.join("pid"), "pid=1\nstart=1\npgid=1\nsid=1\n").unwrap();
        let out = run(&json!({"action":"stop","name":"t-reuse"}), &root);
        assert!(out.contains("not running"), "{out}");
        assert!(
            !dir.join(STOPPED).exists(),
            "must not mark a foreign process"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Cleanup removes only our own artifacts, never a foreign file.
    #[test]
    fn failed_start_cleanup_preserves_foreign_files() {
        let root = setup("cleanup");
        let dir = root.join("t-cleanup");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("log"), "ours").unwrap();
        fs::write(dir.join("keep.me"), "foreign").unwrap();
        cleanup_failed_start(&dir);
        assert!(dir.join("keep.me").exists());
        assert!(!dir.join("log").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_bad_names() {
        let root = setup("names");
        for name in ["", "../evil", "a/b", "with space"] {
            let out = run(
                &json!({"action":"start","name":name,"command":"true"}),
                &root,
            );
            assert!(out.contains("error"), "{name}: {out}");
        }
        let _ = fs::remove_dir_all(&root);
    }
}
