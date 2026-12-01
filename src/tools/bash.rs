use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Own process group: on stop/timeout we kill the whole group, so no
        // grandchild can survive and hold our pipes open.
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    let pgid = child.id();

    // Drain both pipes on separate threads so a large output cannot deadlock on
    // a full pipe buffer while we are waiting for the process to exit.
    let mut out = child.stdout.take().expect("stdout piped");
    let mut err = child.stderr.take().expect("stderr piped");
    let out_h = std::thread::spawn(move || drain(&mut out));
    let err_h = std::thread::spawn(move || drain(&mut err));

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut cancelled = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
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
            Err(e) => return Err(e.to_string()),
        }
    }

    let stdout = out_h.join().unwrap_or_default();
    let stderr = err_h.join().unwrap_or_default();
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

/// Kill a whole process group (negative pid) so grandchildren cannot keep the
/// command's pipes open past its end — which would wedge the drain threads and,
/// with them, the entire turn.
fn kill_group(pgid: u32) {
    let _ = Command::new("kill")
        .arg("-KILL")
        .arg(format!("-{pgid}"))
        .status();
}

/// Read to EOF, keeping only the last `MAX_RAW_BYTES` bytes.
fn drain(reader: &mut impl Read) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_RAW_BYTES {
                    let drop = buf.len() - MAX_RAW_BYTES;
                    buf.drain(..drop);
                }
            }
            Err(_) => break,
        }
    }
    buf
}
