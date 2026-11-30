//! Tiny leveled logger. Everything goes to stderr, which systemd captures in
//! the journal (`journalctl --user -u thegan`). No dependencies.
//!
//! `THEGAN_LOG` selects the level:
//! - `quiet` (or `off`/`error`) — errors only
//! - `info` (default) — messages in, tool calls, replies, compaction
//! - `debug` — plus per-turn token usage and tool result sizes

use std::sync::OnceLock;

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
        eprintln!("thegan: {args}");
    }
}

pub fn debug(args: std::fmt::Arguments<'_>) {
    if level() >= Level::Debug {
        eprintln!("thegan: · {args}");
    }
}

pub fn error(args: std::fmt::Arguments<'_>) {
    eprintln!("thegan: ! {args}");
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
