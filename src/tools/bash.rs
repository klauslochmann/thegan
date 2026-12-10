use std::io::Read;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::arg;

/// Hard cap on how much raw output we buffer (we keep the tail). Guards memory
/// against a runaway command; the model-facing cap is applied later in the
/// registry.
const MAX_RAW_BYTES: usize = 8 * 1024 * 1024;
/// Kill a command that runs longer than this so a hung shell cannot wedge the
/// agent. Override with `THEGAN_BASH_TIMEOUT` (seconds).
const DEFAULT_TIMEOUT_SECS: u64 = 60;

pub fn run(args: &serde_json::Value, cancel: &AtomicBool) -> String {
    let Some(command) = arg(args, "command") else {
        return "error: missing 'command'".into();
    };

    let timeout = std::env::var("THEGAN_BASH_TIMEOUT")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_TIMEOUT_SECS));

    match run_with_timeout(command, timeout, cancel) {
        Ok(text) => text,
        Err(e) => format!("error: {e}"),
    }
}

fn run_with_timeout(
    command: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<String, String> {
    // Unix runs the command through `sh -c`, Windows through `cmd /C`. Both
    // give the command its own process group/tree so stop and timeout can kill
    // grandchildren too.
    #[cfg(unix)]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(command);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own process group on Unix: on stop/timeout we kill the whole group, so no
    // grandchild can survive and hold our pipes open.
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let pgid = child.id();

    // Drain both pipes on separate threads so a large output cannot deadlock on
    // a full pipe buffer while we are waiting for the process to exit.
    let mut out = child.stdout.take().expect("stdout piped");
    let mut err = child.stderr.take().expect("stderr piped");
    // The buffers are shared, not returned by the threads: a reader that has
    // to be abandoned (see `join_bounded`) must not take what it already read
    // with it.
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let out_h = {
        let buf = out_buf.clone();
        std::thread::spawn(move || drain(&mut out, &buf))
    };
    let err_h = {
        let buf = err_buf.clone();
        std::thread::spawn(move || drain(&mut err, &buf))
    };

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut cancelled = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                // The shell is gone, but a background child (`cmd &`, `nohup …`)
                // may still hold our pipes open and would block the drain
                // threads forever. Reap the whole group now.
                kill_group(pgid);
                break;
            }
            Ok(None) => {
                // A `/stop` must interrupt even a long-running command.
                if cancel.load(Ordering::Relaxed) {
                    cancelled = true;
                    kill_group(pgid);
                    let _ = child.wait();
                    break;
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_group(pgid);
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => {
                // The wait itself failed: still tear the process group down and
                // reap the child, as every other exit path here does.
                kill_group(pgid);
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    }

    let stdout = join_bounded(out_h, &out_buf);
    let stderr = join_bounded(err_h, &err_buf);
    let mut text = String::from_utf8_lossy(&stdout).into_owned();
    let err = String::from_utf8_lossy(&stderr);
    if !err.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&err);
    }
    if cancelled {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[cancelled]");
    }
    if timed_out {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!(
            "[timed out after {}s and was killed]",
            timeout.as_secs()
        ));
    }
    if text.is_empty() {
        text.push_str("(no output)");
    }
    Ok(text)
}

/// Join a drain thread, but never wait longer than a couple of seconds: if
/// something escaped the group and still holds the pipe we give up on the rest
/// of its output (the thread ends when the pipe finally closes). What was read
/// until then is kept.
fn join_bounded(h: std::thread::JoinHandle<()>, buf: &Mutex<Vec<u8>>) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut abandoned = false;
    while !h.is_finished() {
        if Instant::now() >= deadline {
            abandoned = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !abandoned {
        let _ = h.join();
    }
    let mut out = match buf.lock() {
        Ok(mut b) => std::mem::take(&mut *b),
        Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    };
    if abandoned {
        out.extend_from_slice(
            b"\n[output reader abandoned: a background process kept the pipe open]",
        );
    }
    out
}

/// Kill a whole process group (negative pid) so grandchildren cannot keep the
/// command's pipes open past its end — which would wedge the drain threads and,
/// with them, the entire turn.
///
/// Uses the `kill` syscall directly: spawning the external `kill` binary
/// silently fails in minimal containers where coreutils' `/bin/kill` is not
/// installed (dash's `kill` is a shell builtin only), which previously let
/// timed-out or cancelled commands keep running as orphans.
#[cfg(unix)]
fn kill_group(pgid: u32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    // Negative pid addresses the whole group. i32::MIN cannot be negated, so
    // a pgid that does not fit is rejected rather than wrapped.
    let Ok(pid) = i32::try_from(pgid) else {
        crate::error!("bash: cannot kill process group {pgid}: pid out of range");
        return;
    };
    // SAFETY: plain libc call, no pointers involved.
    let rc = unsafe { kill(-pid, SIGKILL) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        // ESRCH just means the group is already gone — nothing to report.
        if err.raw_os_error() != Some(3) {
            crate::error!("bash: kill(-{pgid}, SIGKILL) failed: {err}");
        }
    }
}

/// Windows equivalent: kill the process tree with `taskkill /T`.
#[cfg(windows)]
fn kill_group(pid: u32) {
    match Command::new("taskkill")
        .args(["/F", "/T", "/PID"])
        .arg(pid.to_string())
        .status()
    {
        Ok(s) if s.success() => {}
        Ok(s) => crate::error!("bash: taskkill {pid} exited with {s}"),
        Err(e) => crate::error!("bash: taskkill {pid} failed: {e}"),
    }
}

/// Read to EOF, keeping only the last `MAX_RAW_BYTES` bytes. Trimming is
/// amortized: only drop once a full extra MB accumulated, so a gushing command
/// does not memmove the whole buffer on every 16 KB chunk.
fn drain(reader: &mut impl Read, shared: &Mutex<Vec<u8>>) {
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let Ok(mut buf) = shared.lock() else { break };
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_RAW_BYTES + 1024 * 1024 {
                    let drop = buf.len() - MAX_RAW_BYTES;
                    buf.drain(..drop);
                }
            }
            Err(e) => {
                crate::error!("bash: could not read the command output: {e}");
                // Say so in the output too: partial output must not pass for
                // the complete one.
                if let Ok(mut buf) = shared.lock() {
                    buf.extend_from_slice(format!("\n[output cut short: {e}]").as_bytes());
                }
                break;
            }
        }
    }
    if let Ok(mut buf) = shared.lock() {
        if buf.len() > MAX_RAW_BYTES {
            let drop = buf.len() - MAX_RAW_BYTES;
            buf.drain(..drop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn background_child_does_not_wedge() {
        let cancel = AtomicBool::new(false);
        let t = Instant::now();
        let out =
            run_with_timeout("echo hi; sleep 30 &", Duration::from_secs(20), &cancel).unwrap();
        assert!(out.contains("hi"), "{out}");
        assert!(
            t.elapsed() < Duration::from_secs(8),
            "took {:?}",
            t.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills() {
        let cancel = AtomicBool::new(false);
        let out = run_with_timeout("sleep 30", Duration::from_secs(1), &cancel).unwrap();
        assert!(out.contains("timed out"), "{out}");
    }

    /// The whole process group must die, not just the shell: a grandchild
    /// (shell loop spawning a long compute job) must not survive the timeout.
    #[cfg(unix)]
    #[test]
    fn timeout_kills_grandchildren() {
        let marker = std::env::temp_dir().join(format!("thegan-kill-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let cancel = AtomicBool::new(false);
        // Shell stays alive waiting; grandchild touches the marker after 3s
        // unless the group kill reaches it.
        let cmd = format!("(sleep 3; touch {}) & wait", marker.display());
        let out = run_with_timeout(&cmd, Duration::from_secs(1), &cancel).unwrap();
        assert!(out.contains("timed out"), "{out}");
        std::thread::sleep(Duration::from_secs(4));
        let survived = marker.exists();
        let _ = std::fs::remove_file(&marker);
        assert!(!survived, "grandchild survived the group kill");
    }
}

/// Reproduces findings of the errwise review of 2026-12-10
/// (see `thegan-errwise-review/verification.md`). Fails while the defect exists.
#[cfg(all(test, unix))]
mod errwise_findings {
    use super::*;

    /// F43: when a process outside the group (here started with `setsid`)
    /// keeps stdout open, `join_bounded` replaces *everything* already read
    /// with the warning, so the command's real output is lost.
    #[test]
    fn errwise_f43_output_read_before_abandoning_the_pipe_is_kept() {
        let cancel = AtomicBool::new(false);
        let out = run_with_timeout(
            "echo important-output; setsid sleep 6 &",
            Duration::from_secs(20),
            &cancel,
        )
        .unwrap();
        assert!(out.contains("abandoned"), "precondition: reader was abandoned: {out}");
        assert!(out.contains("important-output"), "captured output lost: {out}");
    }
}
