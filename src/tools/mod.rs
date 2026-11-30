//! Tool registry. Every tool is always enabled — thegan has no permission layer.

mod bash;
mod edit;
mod grep;
mod read;
mod write;

use serde_json::{json, Value};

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
                    "description": "Read a UTF-8 text file and return its contents.",
                    "parameters": {
                        "type": "object",
                        "properties": { "path": { "type": "string" } },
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
                    "description": "Replace the first occurrence of 'old' with 'new' in a file.",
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
                    "description": "Search files under a directory for a substring.",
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
        ]
    }

    /// Execute a tool by name with raw JSON arguments; never fails, returns text.
    pub fn call(&self, name: &str, args: &str) -> String {
        let value: Value = match serde_json::from_str(args) {
            Ok(v) => v,
            Err(e) => return format!("error: invalid JSON arguments: {e}"),
        };
        match name {
            "bash" => bash::run(&value),
            "read" => read::run(&value),
            "write" => write::run(&value),
            "edit" => edit::run(&value),
            "grep" => grep::run(&value),
            other => format!("error: unknown tool '{other}'"),
        }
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
