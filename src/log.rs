//! Tiny leveled logger. Everything goes to stderr, which systemd captures in
//! the journal (`journalctl --user -u thegan`). No dependencies.
//!
//! `THEGAN_LOG` selects the level:
//! - `quiet` (or `off`/`error`) — errors only
//! - `info` (default) — messages in, tool calls, replies, compaction
//! - `debug` — plus per-turn token usage and tool result sizes

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// True while stdout is mid-line — a streamed CLI answer without a trailing
/// newline. The next stderr line then starts on a fresh line instead of
/// gluing onto the answer (`...answer?thegan: ...`). The Telegram service never
/// writes stdout, so this stays `false` there.
static STDOUT_OPEN: AtomicBool = AtomicBool::new(false);

/// Record whether stdout is currently mid-line. Call with `true` after writing
/// a chunk that did not end in a newline, `false` once a line is complete.
pub fn stdout_open(open: bool) {
    STDOUT_OPEN.store(open, Ordering::Relaxed);
}

/// Start a stderr line cleanly: if stdout is mid-line, terminate it first.
pub fn fresh_stderr_line() {
    if STDOUT_OPEN.swap(false, Ordering::Relaxed) {
        eprintln!();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Quiet = 0,
    Info = 1,
    Debug = 2,
}

fn level() -> Level {
    static LEVEL: OnceLock<Level> = OnceLock::new();
    *LEVEL.get_or_init(|| match std::env::var("THEGAN_LOG").as_deref() {
        Ok("quiet") | Ok("off") | Ok("error") => Level::Quiet,
        Ok("debug") | Ok("trace") => Level::Debug,
        _ => Level::Info,
    })
}

pub fn info(args: std::fmt::Arguments<'_>) {
    if level() >= Level::Info {
        fresh_stderr_line();
        eprintln!("thegan: {args}");
    }
}

pub fn debug(args: std::fmt::Arguments<'_>) {
    if level() >= Level::Debug {
        fresh_stderr_line();
        eprintln!("thegan: · {args}");
    }
}

pub fn warn(args: std::fmt::Arguments<'_>) {
    if level() >= Level::Info {
        fresh_stderr_line();
        eprintln!("thegan: ~ {args}");
    }
}

pub fn error(args: std::fmt::Arguments<'_>) {
    fresh_stderr_line();
    eprintln!("thegan: ! {args}");
}

/// Write to stdout and flush, for the REPL and headless mode.
///
/// A reader that went away (`thegan -p … | head`) ends the process quietly
/// with 141, the status a shell reports for SIGPIPE, which is what `cat` and
/// friends do. `print!` would panic instead (Rust ignores SIGPIPE), and the
/// release build aborts on a panic. Any other write error is logged once and
/// the output is dropped.
pub fn stdout_write(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    static FAILED: AtomicBool = AtomicBool::new(false);
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_fmt(args).and_then(|()| out.flush()) {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(141);
        }
        if !FAILED.swap(true, Ordering::Relaxed) {
            error(format_args!("could not write to stdout: {e}"));
        }
    }
}

/// `print!` that survives a closed stdout: see [`stdout_write`].
#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => { $crate::log::stdout_write(format_args!($($arg)*)) };
}

/// `println!` that survives a closed stdout: see [`stdout_write`].
#[macro_export]
macro_rules! outln {
    () => { $crate::log::stdout_write(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::log::stdout_write(format_args!("{}\n", format_args!($($arg)*))) };
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::log::info(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => { $crate::log::debug(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => { $crate::log::error(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => { $crate::log::warn(format_args!($($arg)*)) };
}

/// Collapse whitespace and cut to `max` bytes, for one-line log messages.
pub fn snippet(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.len() <= max {
        flat
    } else {
        let mut cut = max;
        while !flat.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}…", &flat[..cut])
    }
}
