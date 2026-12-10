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
//!
//! A job directory is published by rename: `start` builds the job in a hidden
//! staging directory (dot-prefixed, so every scan skips it) and renames it into
//! place once the pid file, the command and the start time are written. A
//! watcher tick can therefore never see a half-built job and take it for one
//! that never started.

// The chat surface consumes the job-notification half of this module
// (`prime`, `poll`, `mark_notified`, `FinishedJob`). A library build without
// `chat` still uses `run` and `jobs_root`; the rest is inert rather than
// wrong, so it may be unused there.
#![cfg_attr(not(feature = "chat"), allow(dead_code))]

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
/// When the job was started, in nanoseconds since the epoch. Written once at
/// start; the job directory's own mtime cannot order jobs reliably, because
/// two starts can land in the same filesystem timestamp tick.
const STARTED: &str = "started";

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
        if !dir.is_dir() || is_staging(&dir) || dir.join(NOTIFIED).exists() {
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
        if !dir.is_dir() || is_staging(&dir) || dir.join(NOTIFIED).exists() {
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

/// Where a job is built before it is published. `start` creates the directory
/// under this hidden name, fills it (pid, command, start time) and renames it
/// to the job name, so a watcher tick can never see a job whose pid file is not
/// written yet and report it as "never started". Job names cannot start with a
/// dot (`valid_name`), so the prefix cannot collide with a real job.
fn staging_dir(root: &Path, name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    root.join(format!(".staging-{name}-{}-{nanos}", std::process::id()))
}

/// How long a staging directory stays invisible after its last write. A real
/// start publishes within microseconds, so a staging directory this old means
/// the process died between creating it and publishing it. It is then treated
/// like any other directory: a leftover job gets reported, never hidden.
const STAGING_GRACE: std::time::Duration = std::time::Duration::from_secs(300);

/// True for a staging directory: a job that is still being set up and therefore
/// not a job yet. Every scan of the job root skips these while they are fresh.
fn is_staging(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    if !name.to_string_lossy().starts_with('.') {
        return false;
    }
    // A fresh staging directory is invisible, an old one is a leftover and gets
    // reported. A path that cannot be stat'ed at all counts as staging: that is
    // the directory being renamed into place between the scan and this check,
    // and the alternative would be reporting a job that is not there yet.
    let age = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok());
    age.is_none_or(|age| age < STAGING_GRACE)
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
    // The job is built in a staging directory and published under its name only
    // once it is complete (see the rename below).
    let staging = staging_dir(root, name);
    if let Err(e) = fs::create_dir_all(&staging) {
        return format!("error: cannot create {}: {e}", staging.display());
    }
    let log_path = dir.join("log");
    let log = match fs::File::create(staging.join("log")) {
        Ok(f) => f,
        Err(e) => {
            cleanup_failed_start(&staging);
            return format!("error: cannot create log: {e}");
        }
    };
    let log_err = match log.try_clone() {
        Ok(f) => f,
        Err(e) => {
            cleanup_failed_start(&staging);
            return format!("error: cannot clone log handle: {e}");
        }
    };

    // Wrap in a subshell so the exit-code recorder runs even when the command
    // itself calls `exit` (a plain `cmd; echo $?` line would be skipped then).
    // The exit file is named relative to the job directory, which is the
    // wrapper's cwd: that path stays valid when the directory is renamed into
    // place below, and spaces or quotes in it are harmless.
    // The temp file is renamed so a concurrent poll sees a complete code.
    let wrapped = format!(
        "( {command}\n); code=$?; printf '%s\\n' \"$code\" > \"$1.tmp.$$\" && mv \"$1.tmp.$$\" \"$1\""
    );
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(wrapped)
        .arg("thegan-job")
        .arg("exit")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .current_dir(&staging);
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
            cleanup_failed_start(&staging);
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
    if let Err(e) = write_identity(&staging, &identity) {
        // Do not leave an untracked running job behind.
        let _ = kill_job(pid, identity.pgid.unwrap_or(pid));
        let _ = child.wait();
        cleanup_failed_start(&staging);
        return format!("error: cannot write pid file: {e}");
    }
    let _ = fs::write(staging.join("command"), format!("{command}\n"));
    // Explicit start time: the report is chronologically ordered, and the
    // directory mtime alone cannot separate two jobs started in the same tick.
    if let Ok(ns) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        let _ = fs::write(staging.join(STARTED), format!("{}\n", ns.as_nanos()));
    }
    // Publish: the directory appears under the job name only now, complete with
    // pid, command and start time. Before this rename it is a staging directory
    // that no scan looks at, so a watcher tick cannot catch it half built and
    // report it as "never started" (which would also mark the real ending as
    // already announced).
    if let Err(e) = fs::rename(&staging, &dir) {
        let _ = kill_job(pid, identity.pgid.unwrap_or(pid));
        let _ = child.wait();
        cleanup_failed_start(&staging);
        return format!("error: cannot publish {}: {e}", dir.display());
    }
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
    for name in ["log", "pid", "pid.tmp", "command", "exit", STARTED] {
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
        .filter(|p| p.is_dir() && !is_staging(p))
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

/// One job as the `/jobs` report needs it, before any prose is attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JobRow {
    pub name: String,
    pub status: String,
    /// The recorded command, plain (no snippet) — the fallback label.
    pub command: String,
    /// When the job was started, as far as the directory can tell: its own
    /// mtime, which the start writes and only the exit/notice markers touch
    /// afterwards. `None` when the filesystem has no timestamp for it.
    pub started: Option<std::time::SystemTime>,
}

impl JobRow {
    /// The jobs the report shows by default: the ones still alive.
    pub(crate) fn is_running(&self) -> bool {
        self.status.starts_with("running")
    }
}

/// When the job started: the marker the start wrote, otherwise the directory's
/// own timestamp (jobs from before the marker, or a lost file). `None` only
/// when neither exists — then the row sorts first, by name.
fn started_at(dir: &Path) -> Option<std::time::SystemTime> {
    if let Ok(text) = fs::read_to_string(dir.join(STARTED)) {
        if let Ok(ns) = text.trim().parse::<u64>() {
            if let Some(t) = std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_nanos(ns))
            {
                return Some(t);
            }
        }
    }
    fs::metadata(dir).and_then(|m| m.modified()).ok()
}

/// Oldest first, the order a job list reads in. `Err` carries the message to
/// send as-is ("No jobs.").
pub(crate) fn rows(root: &Path) -> Result<Vec<JobRow>, String> {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return Err("No jobs.".into()),
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir() && !is_staging(p))
        .collect();
    if dirs.is_empty() {
        return Err("No jobs.".into());
    }
    let mut rows: Vec<JobRow> = dirs
        .drain(..)
        .map(|dir| {
            let started = started_at(&dir);
            JobRow {
                name: dir.file_name().unwrap_or_default().to_string_lossy().into(),
                status: status(&dir),
                command: fs::read_to_string(dir.join("command"))
                    .map(|c| c.trim_end().to_string())
                    .unwrap_or_default(),
                started,
            }
        })
        .collect();
    // Chronological, oldest first. Jobs without a timestamp (or with the same
    // one) fall back to the name, so the order stays stable across calls.
    rows.sort_by(|a, b| a.started.cmp(&b.started).then_with(|| a.name.cmp(&b.name)));
    Ok(rows)
}

/// Renders the report. By default only running jobs are listed; `all` adds the
/// finished ones. Newest first, so the jobs a caller cares about — the ones
/// that just started — are never the ones dropped by the line cap.
///
/// `descriptions` maps a job name to the one-line prose the utility model wrote
/// for it; a missing or empty entry falls back to the truncated command, so the
/// report never depends on a model being reachable. `footer` is the accounting
/// line of a description call that was actually billed.
pub(crate) fn render(
    root: &Path,
    rows: &[JobRow],
    all: bool,
    descriptions: &[(String, String)],
    footer: Option<&str>,
) -> String {
    let total = rows.len();
    let running = rows.iter().filter(|r| r.is_running()).count();
    // Newest first: the report reads top-down, and the cap below then drops
    // the oldest entries — the ones a `/jobs` caller least needs.
    let mut selected: Vec<&JobRow> = rows.iter().filter(|r| all || r.is_running()).collect();
    selected.reverse();
    let mut out = if all {
        format!("Jobs: {total} total ({running} running)\n")
    } else if total == 0 {
        "Jobs: 0\n".to_string()
    } else {
        format!("Jobs: {running} running ({total} total)\n")
    };
    if selected.is_empty() {
        if total == 0 {
            out.push_str("No jobs.\n");
        } else {
            out.push_str("No running jobs. Use /jobs all for the full history.\n");
        }
    }
    for row in selected.iter().take(SHOW_MAX) {
        let label = descriptions
            .iter()
            .find(|(name, _)| *name == row.name)
            .map(|(_, text)| text.as_str())
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| crate::log::snippet(&row.command, 70));
        out.push_str(&format!(
            "{}: {} \u{2014} {}\n",
            row.name, row.status, label
        ));
    }
    if selected.len() > SHOW_MAX {
        // The list is newest first, so what is missing is the oldest part.
        out.push_str(&format!(
            "\u{2026} {} older job(s) not shown (newest {SHOW_MAX} listed)\n",
            selected.len() - SHOW_MAX
        ));
    }
    out.push_str(&format!("Dir: {}", root.display()));
    if let Some(footer) = footer {
        out.push('\n');
        out.push_str(footer);
    }
    out
}

/// `/jobs` end to end, without holding anything the caller cannot afford to
/// wait for: the job rows are snapshotted first, then the one description call
/// runs on its own (bounded by `DESCRIBE_TIMEOUT`), then the report renders.
/// Called from the Telegram poll loop, so nothing here touches the agent lock
/// and a slow utility model cannot delay `/stop` or the next update.
pub(crate) async fn report(cfg: &crate::config::Config, root: &Path, all: bool) -> String {
    let rows = match rows(root) {
        Ok(rows) => rows,
        Err(msg) => return msg,
    };
    // Only the jobs the report will print are described: a filtered report
    // never pays for history it does not show. The same cap applies to the
    // description and to the list, so no visible job keeps a raw command while
    // an invisible one got prose.
    let wanted: Vec<String> = rows
        .iter()
        .filter(|r| all || r.is_running())
        .rev()
        .take(SHOW_MAX)
        .map(|r| r.name.clone())
        .collect();
    let described = describe(cfg, root, &wanted).await;
    let footer = footer_for(&described);
    render(root, &rows, all, &described.lines, footer.as_deref())
}

/// Accounting line for a description call that was billed. `None` when no
/// model was asked — a cached, skipped or failed call gets neither an invented
/// figure nor a stray `unknown`.
fn footer_for(described: &Description) -> Option<String> {
    let usage = described.usage.as_ref()?;
    if usage.total_tokens == 0 && usage.cost.is_none() {
        return None;
    }
    Some(crate::status::call_footer(
        &described.provider,
        &described.model,
        usage,
    ))
}

/// Cap on how many jobs one report lists (newest first), and the same cap for
/// the description call: a job that is printed must not keep its raw command
/// because an unprinted one was described instead.
pub(crate) const SHOW_MAX: usize = 25;

/// What one `/jobs` description round cost: the lines themselves plus the
/// usage of the model call, so the caller can print the charge in the chat.
/// Every field stays empty when no model was asked at all (every description
/// already cached, no utility model configured, or a failed call) — the report
/// then carries no accounting line and no invented zero.
pub(crate) struct Description {
    /// Job name -> one-line description, for the jobs the caller shows.
    pub lines: Vec<(String, String)>,
    /// Usage of the description call, when one was billed.
    pub usage: Option<crate::agent::Usage>,
    /// Provider and model of that call, for the accounting line.
    pub provider: String,
    pub model: String,
}

impl Description {
    /// Nothing was asked, nothing was billed.
    fn none() -> Self {
        Self {
            lines: Vec::new(),
            usage: None,
            provider: String::new(),
            model: String::new(),
        }
    }
}

/// How long the utility model may take for the descriptions before the report
/// goes out with raw commands instead.
const DESCRIBE_TIMEOUT: u64 = 20;

/// One-line descriptions for the jobs in `root`, generated with the utility
/// model. Only jobs whose cached entry is missing or whose command changed cost
/// a model call; one call covers all of them. Without a utility model, on any
/// model failure or on timeout, the result is empty and the report falls back
/// to the raw command — `/jobs` must never hang or fail on a side service.
/// A call that did happen is reported back with its usage, so the charge can be
/// named in the chat instead of only in the cost log.
/// One-line descriptions for the jobs the caller is about to show. `wanted`
/// is that list, in report order; naming them explicitly means a filtered
/// report (only running jobs) never pays for jobs it does not print. Only jobs
/// whose cached entry is missing or whose command changed cost a model call;
/// one call covers all of them (at most `SHOW_MAX`). Without a utility
/// model, on any model failure or on timeout, the result is empty and the
/// report falls back to the raw command — `/jobs` must never hang or fail on a
/// side service. A call that did happen is reported back with its usage, so the
/// charge can be named in the chat instead of only in the cost log.
pub(crate) async fn describe(
    cfg: &crate::config::Config,
    root: &Path,
    wanted: &[String],
) -> Description {
    if cfg.utility_model.is_empty() {
        return Description::none();
    }
    let rows = match rows(root) {
        Ok(r) => r,
        Err(_) => return Description::none(),
    };
    // Oldest first, the report order; only the jobs that will be printed.
    let wanted: Vec<JobRow> = rows
        .into_iter()
        .filter(|row| wanted.contains(&row.name))
        .take(SHOW_MAX)
        .collect();
    let mut cache = read_cache(root);
    let mut fresh: Vec<JobRow> = Vec::new();
    for row in &wanted {
        if cache
            .get(&row.name)
            .is_some_and(|(command, text)| *command == row.command && !text.is_empty())
        {
            continue;
        }
        fresh.push(row.clone());
    }
    let mut usage = None;
    let mut billed = (String::new(), String::new());
    if !fresh.is_empty() {
        let pool = crate::agent::Provider::new(cfg.api, &cfg.api_key, &cfg.utility_model);
        if let Some(batch) = describe_batch(cfg, &pool, &fresh).await {
            for (row, text) in fresh.iter().zip(batch.0) {
                if !text.is_empty() {
                    cache.insert(row.name.clone(), (row.command.clone(), text));
                }
            }
            write_cache(root, &cache);
            billed = (pool.label().to_string(), pool.model().to_string());
            usage = Some(batch.1);
        }
    }
    let lines = wanted
        .iter()
        .filter_map(|row| {
            cache
                .get(&row.name)
                .filter(|(command, text)| *command == row.command && !text.is_empty())
                .map(|(_, text)| (row.name.clone(), text.clone()))
        })
        .collect();
    Description {
        lines,
        usage,
        provider: billed.0,
        model: billed.1,
    }
}

/// Ask the utility model for one short German line per job — the lines and the
/// usage of the call. `None` on a failure the caller should not cache (and
/// should not bill either: a failed call returns no usage).
async fn describe_batch(
    cfg: &crate::config::Config,
    pool: &crate::agent::Provider,
    jobs: &[JobRow],
) -> Option<(Vec<String>, crate::agent::Usage)> {
    let list = jobs
        .iter()
        .map(|j| format!("- {}: {}", j.name, crate::log::snippet(&j.command, 160)))
        .collect::<Vec<_>>()
        .join("\n");
    // The description follows `THEGAN_LANGUAGE` (OS locale as fallback, `en`
    // as last resort); the example only appears when it matches, so it never
    // nudges the model into the wrong language.
    let lang = crate::config::language_name(&cfg.language);
    let example = match cfg.language.as_str() {
        "de" => " Beispiel: 'prim2: Primzahlen bis 1e11 mit 8 Threads pruefen'.",
        "en" => " Example: 'prim2: checking primes up to 1e11 with 8 threads'.",
        _ => "",
    };
    let msgs = vec![
        crate::agent::Message::system(&format!(
            "You describe background jobs for a chat user. \
Output EXACTLY ONE line per job, in this form: 'name: short description'. \
The description is present tense, in {lang}, at most 60 characters, no paths, \
no markdown and no quotes; do not repeat the job name.{example} \
One line per job, nothing else."
        )),
        crate::agent::Message::user(&format!("Jobs:\n{list}")),
    ];
    let (message, usage) = tokio::time::timeout(
        std::time::Duration::from_secs(DESCRIBE_TIMEOUT),
        pool.complete(&msgs, &[]),
    )
    .await
    .ok()?
    .ok()?;
    // Billed work gets its own cost record, so `/cost` shows what `/jobs`
    // descriptions actually cost.
    crate::cost::append(
        cfg,
        &crate::cost::Record::new("jobs", pool.label(), pool.model(), &usage),
    );
    // Parse "name: text" lines; anything unparseable simply stays uncached and
    // keeps its raw command.
    let text = message.text_content();
    let mut out = vec![String::new(); jobs.len()];
    for line in text.lines() {
        let Some((name, desc)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().trim_start_matches('-').trim();
        let Some(i) = jobs.iter().position(|j| j.name == name) else {
            continue;
        };
        let desc = desc.trim().trim_matches('"').trim().to_string();
        if !desc.is_empty() && out[i].is_empty() {
            out[i] = crate::log::snippet(&desc, 80);
        }
    }
    Some((out, usage))
}

/// Cache of generated job descriptions, so `/jobs` only pays for what is new.
/// Lives next to the job directories; a corrupt file is simply ignored.
fn cache_path(root: &Path) -> PathBuf {
    root.join("descriptions.json")
}

type Cache = std::collections::HashMap<String, (String, String)>;

fn read_cache(root: &Path) -> Cache {
    let Ok(text) = fs::read_to_string(cache_path(root)) else {
        return Cache::new();
    };
    let Ok(entries) = serde_json::from_str::<std::collections::HashMap<String, Vec<String>>>(&text)
    else {
        return Cache::new();
    };
    entries
        .into_iter()
        .filter_map(|(name, v)| {
            let mut it = v.into_iter();
            let command = it.next()?;
            let text = it.next()?;
            Some((name, (command, text)))
        })
        .collect()
}

fn write_cache(root: &Path, cache: &Cache) {
    let entries: std::collections::HashMap<&str, Vec<&str>> = cache
        .iter()
        .map(|(name, (command, text))| (name.as_str(), vec![command.as_str(), text.as_str()]))
        .collect();
    if let Ok(text) = serde_json::to_string_pretty(&entries) {
        let _ = fs::write(cache_path(root), text + "\n");
    }
}

/// running | exited N | stopped (pid gone, no exit code) | unknown
fn status(dir: &Path) -> String {
    if let Some(code) = read_exit(dir) {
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
                .filter(|p| p.is_dir() && !is_staging(p) && status(p).starts_with("running"))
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
    if let Err(e) = fs::write(dir.join(STOPPED), "stopped by request\n") {
        return format!("error: could not record the stop marker: {e}");
    }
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

    /// A test's private job root, deleted when the test ends — on success and
    /// on unwind. A failing assertion must not leave directories behind in
    /// `/tmp`: these tests are the ones that create job directories, and most
    /// of them panic before a manual cleanup at the end of the function would
    /// run. `Deref` keeps the call sites the way a plain `PathBuf` reads.
    struct TempRoot(PathBuf);

    impl std::ops::Deref for TempRoot {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Each test gets its own job root; no process-wide environment variable
    /// is touched, so tests can run in parallel and cannot leak state. The
    /// directory removes itself when the guard drops.
    fn setup(name: &str) -> TempRoot {
        let dir =
            std::env::temp_dir().join(format!("thegan-spawn-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempRoot(dir)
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
    }

    /// The `stopped` marker makes a stop terminal even when the process is
    /// still winding down.
    #[test]
    fn stopped_marker_is_terminal() {
        let dir = setup("term");
        fs::write(dir.join("pid"), "1\n").unwrap();
        fs::write(dir.join(STOPPED), "stopped by request\n").unwrap();
        assert_eq!(terminal_state(&dir).as_deref(), Some("stopped"));
        fs::write(dir.join("exit"), "0\n").unwrap();
        assert_eq!(terminal_state(&dir).as_deref(), Some("exit 0"));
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
    }

    /// A job directory as the report sees it: a command and a start time.
    /// The marker is written explicitly, so the order never depends on the
    /// filesystem timestamp resolution — two directories created in the same
    /// tick would otherwise fall back to the name and flip the report.
    fn job(root: &Path, name: &str, command: &str, started_ns: u64) {
        fs::create_dir_all(root.join(name)).unwrap();
        fs::write(root.join(name).join("command"), command).unwrap();
        fs::write(root.join(name).join(STARTED), format!("{started_ns}\n")).unwrap();
    }

    /// The recorded marker wins over the directory's own timestamp: a job whose
    /// directory was written last (an exit file, a delivery marker) still sorts
    /// by the time it was started, so the report order does not depend on which
    /// filesystem timestamp tick the two jobs happened to land in.
    #[test]
    fn started_marker_wins_over_the_directory_timestamp() {
        let root = setup("marker");
        job(&root, "aaa", "first", 1_000);
        job(&root, "zzz", "second", 2_000);
        // Bump `aaa`'s directory mtime past `zzz`'s: only the marker can still
        // order them now.
        fs::write(root.join("aaa").join(NOTIFIED), "exit 0\n").unwrap();
        let names: Vec<String> = rows(&root).unwrap().into_iter().map(|r| r.name).collect();
        assert_eq!(names, vec!["aaa", "zzz"]);
    }

    /// The report uses the generated description, falls back to the raw
    /// command when there is none, and lists oldest first.
    #[test]
    fn render_prefers_description_and_falls_back() {
        let root = setup("render");
        // Deliberately created out of order: `new` first, `old` later, so the
        // order can only come from the start times.
        job(&root, "new", "cargo build --release", 2_000);
        job(&root, "old", "make -j4 all", 1_000);
        let rows = rows(&root).unwrap();
        assert_eq!(rows.len(), 2);
        // Neither job has a process, so the default report lists none of them
        // but still counts the whole directory.
        let plain = render(&root, &rows, false, &[], None);
        assert!(plain.contains("Jobs: 0 running (2 total)"), "{plain}");
        assert!(
            plain.contains("No running jobs. Use /jobs all for the full history."),
            "{plain}"
        );
        // `all` shows both, newest first: what just ran is what a caller
        // usually wants, and the line cap below then drops the oldest.
        let history = render(&root, &rows, true, &[], None);
        assert!(history.contains("Jobs: 2 total (0 running)"), "{history}");
        let old_at = history.find("old: ").unwrap_or(usize::MAX);
        let new_at = history.find("new: ").unwrap_or(usize::MAX);
        assert!(new_at < old_at, "{history}");
        assert!(history.contains("make -j4 all"), "{history}");
        let described = render(
            &root,
            &rows,
            true,
            &[("new".to_string(), "Release-Build bauen".to_string())],
            None,
        );
        assert!(
            described.contains("new: ") && described.contains("Release-Build bauen"),
            "{described}"
        );
        // Only the described job is replaced; the other keeps its command.
        assert!(described.contains("make -j4 all"), "{described}");
        // The accounting line for a billed description call is appended, so the
        // chat shows what the report cost — but only when there was a call.
        let billed = render(
            &root,
            &rows,
            true,
            &[("new".to_string(), "Release-Build bauen".to_string())],
            Some("openrouter m t580 | 10 in / 2 out | $0.0001"),
        );
        assert!(billed.ends_with("| $0.0001"), "{billed}");
        assert!(!described.contains("$0.0001"), "{described}");
    }

    /// Jobs are ordered by their start time, not by their names.
    #[test]
    fn rows_are_chronological() {
        let root = setup("chrono");
        job(&root, "zzz", "third", 3_000);
        job(&root, "aaa", "first", 1_000);
        job(&root, "mmm", "second", 2_000);
        let names: Vec<String> = rows(&root).unwrap().into_iter().map(|r| r.name).collect();
        assert_eq!(names, vec!["aaa", "mmm", "zzz"]);
    }

    /// An empty job directory says so once, without advertising the history
    /// variant.
    #[test]
    fn render_reports_an_empty_directory() {
        let root = setup("empty");
        let out = render(&root, &[], false, &[], None);
        assert!(out.contains("Jobs: 0"), "{out}");
        assert!(out.contains("No jobs."), "{out}");
        assert!(!out.contains("/jobs all"), "{out}");
    }

    /// A cached description is reused only while the command is unchanged, and
    /// the cache survives a reload from disk.
    #[test]
    fn description_cache_is_keyed_by_command() {
        let root = setup("cache");
        let mut cache: Cache = Cache::new();
        cache.insert("a".to_string(), ("cmd1".to_string(), "text".to_string()));
        write_cache(&root, &cache);
        let read = read_cache(&root);
        assert_eq!(
            read.get("a"),
            Some(&("cmd1".to_string(), "text".to_string()))
        );
        // Corrupt file: ignored instead of failing the report.
        fs::write(cache_path(&root), "{not json").unwrap();
        assert!(read_cache(&root).is_empty());
    }

    /// A staging directory is a job being set up, not a job: no scan may list
    /// it, count it as running, or take its missing pid file for a job that
    /// never started.
    #[cfg(unix)]
    #[test]
    fn a_staging_directory_is_not_a_job() {
        let root = setup("staging");
        let staging = staging_dir(&root, "t-half");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("log"), "halfway\n").unwrap();

        assert!(is_staging(&staging));
        assert!(poll(&root).is_empty(), "{:?}", poll(&root));
        assert_eq!(list(&root), "no jobs");
        assert!(rows(&root).is_err(), "{:?}", rows(&root));
        assert_eq!(count_running(&root), 0);

        // A staging directory left behind by a crash is not hidden forever:
        // past the grace period it is treated like any other directory and its
        // missing pid file is reported. `touch -t` (POSIX form) ages it.
        let aged = std::process::Command::new("touch")
            .args(["-t", "200001010000"])
            .arg(&staging)
            .status()
            .unwrap();
        assert!(aged.success(), "cannot age {staging:?}");
        assert!(!is_staging(&staging));
        let reported = poll(&root);
        assert_eq!(reported.len(), 1, "{reported:?}");
        assert!(
            reported[0].outcome.contains("never started"),
            "{reported:?}"
        );
    }

    /// The watcher must never see a half-built job. `poll` runs in a tight loop
    /// while jobs are started: before the fix the job directory existed before
    /// its pid file did, so a tick landing in that window reported "no pid
    /// recorded (never started?)" and marked the job as announced — the real
    /// ending then went unannounced.
    #[cfg(unix)]
    #[test]
    fn a_starting_job_is_never_reported_as_never_started() {
        let root = setup("startrace");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = std::thread::spawn({
            let root = root.to_path_buf();
            let stop = std::sync::Arc::clone(&stop);
            move || {
                let mut false_reports = Vec::new();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    for job in poll(&root) {
                        if job.outcome.contains("never started") {
                            false_reports.push(job.name);
                        }
                    }
                }
                false_reports
            }
        });
        for i in 0..12 {
            let name = format!("t-race-{i}");
            let out = run(
                &json!({"action":"start","name":name,"command":"exit 0"}),
                &root,
            );
            assert!(out.contains("started"), "{out}");
            // The exit file has to land in the published directory, not in the
            // staging directory the job was started in.
            wait_for_exit(&root.join(&name));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let false_reports = watcher.join().unwrap();
        assert!(
            false_reports.is_empty(),
            "reported as never started while starting: {false_reports:?}"
        );
        let leftovers: Vec<String> = fs::read_dir(&*root)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| is_staging(p))
            .map(|p| p.display().to_string())
            .collect();
        assert!(leftovers.is_empty(), "staging left behind: {leftovers:?}");
    }
}
