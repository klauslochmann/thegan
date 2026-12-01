//! Tool registry. Every tool is always enabled — thegan has no permission layer.

mod bash;
mod edit;
mod grep;
mod read;
mod web;
mod write;

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};

/// Model-facing output caps. Without these a single log dump or `tail -c`
/// blows the context window and forces repeated compactions, which lose the
/// very details the answer needs. Mirrors Pi's limits.
const MAX_OUTPUT_LINES: usize = 2000;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;

pub struct ToolRegistry;

impl ToolRegistry {
    pub fn new() -> Self {
        ToolRegistry
    }

    /// JSON schemas advertised to the model.
    pub fn specs(&self) -> Vec<Value> {
        vec![
            json!({
                "type": "function",
                "function": {
                    "name": "bash",
                    "description": "Run a shell command and return combined stdout and stderr.",
                    "parameters": {
                        "type": "object",
                        "properties": { "command": { "type": "string" } },
                        "required": ["command"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "read",
                    "description": "Read a text file. Output is capped (~2000 lines / 50 KB); for longer files page with `offset` (1-based start line) and `limit` (max lines).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "offset": { "type": "integer" },
                            "limit": { "type": "integer" }
                        },
                        "required": ["path"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "write",
                    "description": "Write text to a file, creating or overwriting it.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "content": { "type": "string" }
                        },
                        "required": ["path", "content"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "edit",
                    "description": "Replace the single occurrence of 'old' with 'new' in a file. Fails if 'old' is empty, missing or ambiguous (matches more than once) — include enough context to be unique.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old": { "type": "string" },
                            "new": { "type": "string" }
                        },
                        "required": ["path", "old", "new"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "grep",
                    "description": "Search files under a directory (or a single file) for a substring. Skips binary/huge files and stops after 500 matches.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "pattern": { "type": "string" },
                            "path": { "type": "string" }
                        },
                        "required": ["pattern"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "web_search",
                    "description": "Search the web and return a short list of titles, URLs and snippets. Tries the configured backends in order (THEGAN_SEARCH_BACKENDS: Tavily, SearxNG, DuckDuckGo, Wikipedia) and uses the first that yields results. Follow up with web_fetch to read a promising result.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string" },
                            "count": { "type": "integer", "description": "max results (default 8)" }
                        },
                        "required": ["query"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "web_fetch",
                    "description": "Fetch a URL over http(s) and return its readable text (HTML is stripped of tags and scripts). Use it to read a page found with web_search, documentation, news, or any public URL.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "url": { "type": "string" },
                            "max_chars": { "type": "integer", "description": "cap on returned characters (default 20000)" }
                        },
                        "required": ["url"]
                    }
                }
            }),
        ]
    }

    /// Execute a tool by name with raw JSON arguments; never fails, returns text.
    /// `cancel` lets a running `/stop` interrupt blocking tools (bash kills its
    /// child process; the rest return immediately).
    pub fn call(&self, name: &str, args: &str, cancel: &AtomicBool) -> String {
        if cancel.load(Ordering::Relaxed) {
            return "[cancelled]".into();
        }
        let value: Value = match serde_json::from_str(args) {
            Ok(v) => v,
            Err(e) => return format!("error: invalid JSON arguments: {e}"),
        };
        let raw = match name {
            "bash" => bash::run(&value, cancel),
            "read" => read::run(&value),
            "write" => write::run(&value),
            "edit" => edit::run(&value),
            "grep" => grep::run(&value),
            "web_search" => web::search(&value),
            "web_fetch" => web::fetch(&value),
            other => format!("error: unknown tool '{other}'"),
        };
        // bash keeps the tail (errors live at the bottom); the rest keep the head.
        cap(&raw, name == "bash")
    }
}

/// Trim tool output to the line and byte caps, keeping the chosen end and
/// saying so, so the model knows it is not seeing everything.
fn cap(text: &str, from_end: bool) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let (kept, dropped): (Vec<&str>, usize) = if from_end {
        let start = total.saturating_sub(MAX_OUTPUT_LINES);
        (lines[start..].to_vec(), start)
    } else {
        let end = total.min(MAX_OUTPUT_LINES);
        (lines[..end].to_vec(), total - end)
    };

    let mut truncated = dropped > 0;
    let mut body = kept.join("\n");
    if body.len() > MAX_OUTPUT_BYTES {
        truncated = true;
        body = if from_end {
            let start = floor_boundary(&body, body.len() - MAX_OUTPUT_BYTES);
            body[start..].to_string()
        } else {
            let end = floor_boundary(&body, MAX_OUTPUT_BYTES);
            body[..end].to_string()
        };
    }

    if !truncated {
        return body;
    }
    if from_end {
        format!("[showing the end of the output; {total} lines total]\n…\n{body}")
    } else {
        format!("{body}\n…\n[output truncated; {total} lines total]")
    }
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::{cap, MAX_OUTPUT_BYTES};

    fn big() -> String {
        (1..=5000)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn keeps_tail_with_marker() {
        let out = cap(&big(), true);
        assert!(out.ends_with("5000"));
        assert!(out.contains("lines total"));
        assert!(out.len() <= MAX_OUTPUT_BYTES + 256);
    }

    #[test]
    fn keeps_head_with_marker() {
        let out = cap(&big(), false);
        assert!(out.starts_with("1\n"));
        assert!(out.contains("output truncated"));
    }

    #[test]
    fn passes_small_through() {
        assert_eq!(cap("hello\nworld", true), "hello\nworld");
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Small helper for reading a string argument out of a tool-call object.
pub(crate) fn arg<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}
