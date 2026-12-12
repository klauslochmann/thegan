//! `send_file` — upload a local file or image into the user's Telegram chat.
//!
//! The tool exists to close a gap the chat made obvious: Thegan could *receive*
//! files but never send one, so "send me that log" ended with a path the user
//! could not open from a phone. The upload itself lives in the Telegram
//! channel ([`crate::telegram::send_file`]); here only the argument handling
//! and the two guards that matter for a small host remain.
//!
//! Two deliberate limits, both below what the Bot API allows:
//!
//! * **Size** (`THEGAN_MAX_SEND_MB`, default 20). The file is read into memory
//!   before it is uploaded, and a Raspberry Pi OOM-killing the agent is a
//!   worse answer than "too big". `send_file` is for artifacts, not for
//!   shipping disk images.
//! * **One file per call.** An album would need `sendMediaGroup` and a second
//!   multipart shape; sending the files one by one is the honest, simple
//!   contract and the model can call the tool again.
//!
//! A path that is not a regular file is refused before anything is read: a FIFO
//! or a device would block the blocking-pool thread that does the read, and a
//! directory has no useful upload at all.

use crate::config::{FileKind, Sender};

use super::arg;

/// Tool schema. Lives here so the description sits next to the behaviour it
/// describes — the model's only documentation for this tool.
pub fn spec() -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": "send_file",
            "description": "Send a local file or image to the user's Telegram chat. Use this whenever the user asks for a file, screenshot, chart, log or archive to be delivered — do not just name the path. The upload happens in this turn and the reply states what was sent.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path of the file to send" },
                    "caption": { "type": "string", "description": "Optional text shown with the file (max 1024 chars)" },
                    "kind": { "type": "string", "enum": ["document", "photo"], "description": "document (default) sends any file as-is; photo renders a jpg/png as an inline image" }
                },
                "required": ["path"]
            }
        }
    })
}

/// Execute the tool. `sender` is the channel installed at startup; without one
/// the tool is not advertised, so this is only a safety net.
pub fn run(args: &serde_json::Value, sender: Option<&dyn Sender>) -> String {
    let Some(path) = arg(args, "path") else {
        return "error: 'path' is required".into();
    };
    if path.trim().is_empty() {
        return "error: 'path' is empty".into();
    }
    let kind = match arg(args, "kind") {
        Some(k) => match FileKind::parse(&k.to_ascii_lowercase()) {
            Some(kind) => kind,
            None => return "error: 'kind' must be 'document' or 'photo'".into(),
        },
        None => FileKind::Document,
    };
    let caption = arg(args, "caption").unwrap_or("");
    // Telegram rejects a longer caption outright; trimming here keeps the send
    // from failing over a cosmetic detail.
    let caption: String = caption.chars().take(1024).collect();

    let Some(sender) = sender else {
        return "error: no chat is connected (the local CLI cannot send files)".into();
    };

    // `send_file` only runs on a server (the channel decides that), so the
    // upload — which is blocking IO — is fine here: the caller already
    // arranged for a thread that can block.
    match sender.send_file(path, &caption, kind) {
        Ok((id, name)) => format!(
            "sent {name} to the chat as a {} (message {id})",
            kind.label()
        ),
        Err(e) => format!("error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// Records the calls it receives, so the argument handling can be tested
    /// without a Telegram server in the way.
    struct Recorder {
        calls: Mutex<Vec<(String, String, FileKind)>>,
        error: Option<String>,
    }

    impl Recorder {
        fn new() -> Self {
            Recorder {
                calls: Mutex::new(Vec::new()),
                error: None,
            }
        }

        fn failing(msg: &str) -> Self {
            Recorder {
                calls: Mutex::new(Vec::new()),
                error: Some(msg.to_string()),
            }
        }
    }

    impl Sender for Recorder {
        fn send_file(
            &self,
            path: &str,
            caption: &str,
            kind: FileKind,
        ) -> Result<(i64, String), String> {
            self.calls
                .lock()
                .unwrap()
                .push((path.to_string(), caption.to_string(), kind));
            match &self.error {
                Some(e) => Err(e.clone()),
                None => Ok((42, "file.txt".to_string())),
            }
        }
    }

    #[test]
    fn sends_a_document_by_default() {
        let rec = Recorder::new();
        let out = run(&json!({ "path": "/tmp/x.txt" }), Some(&rec));
        assert!(out.contains("file.txt"), "{out}");
        assert!(out.contains("message 42"), "{out}");
        let calls = rec.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].2, FileKind::Document);
    }

    #[test]
    fn photo_is_a_kind_of_its_own() {
        let rec = Recorder::new();
        run(
            &json!({ "path": "/tmp/x.png", "kind": "photo", "caption": "siehe hier" }),
            Some(&rec),
        );
        let calls = rec.calls.lock().unwrap();
        assert_eq!(calls[0].2, FileKind::Photo);
        assert_eq!(calls[0].1, "siehe hier");
    }

    #[test]
    fn rejects_a_blank_path_and_an_unknown_kind() {
        let rec = Recorder::new();
        assert!(run(&json!({}), Some(&rec)).contains("'path' is required"));
        assert!(run(&json!({ "path": "  " }), Some(&rec)).contains("empty"));
        let out = run(&json!({ "path": "/tmp/x", "kind": "video" }), Some(&rec));
        assert!(out.contains("'document' or 'photo'"), "{out}");
        assert!(rec.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn caption_is_capped_at_telegrams_limit() {
        let rec = Recorder::new();
        let long = "ä".repeat(1500);
        run(
            &json!({ "path": "/tmp/x.txt", "caption": long }),
            Some(&rec),
        );
        let calls = rec.calls.lock().unwrap();
        assert_eq!(calls[0].1.chars().count(), 1024);
    }

    #[test]
    fn without_a_channel_the_tool_says_so() {
        let out = run(&json!({ "path": "/tmp/x.txt" }), None);
        assert!(out.contains("no chat is connected"), "{out}");
    }

    #[test]
    fn an_upload_error_comes_back_as_text_not_a_panic() {
        let rec = Recorder::failing("400: file too big");
        let out = run(&json!({ "path": "/tmp/x.txt" }), Some(&rec));
        assert!(out.starts_with("error: "), "{out}");
        assert!(out.contains("file too big"), "{out}");
    }
}
