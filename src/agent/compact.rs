//! History compaction.
//!
//! When the context grows close to the model's window we replace the middle
//! span with a single model-written checkpoint. The leading messages (system
//! prompt and the injected memory profile) are always preserved, and the span
//! that is dropped is returned so the caller can mine it for durable memory.
//! This is the one place where "minimal" costs an extra completion.
//!
//! Two things keep the checkpoint from becoming a place where evidence turns
//! into assertion. The summary is structured and the update variant preserves
//! what is already there, so a fact that is still true does not quietly fall
//! out. And a **file ledger** — written here, not by the model — rides along:
//! prose loses paths, and a path is exactly what lets the model re-read a file
//! instead of inventing its contents. The ledger accumulates across
//! compactions, so a file touched early is still named many summaries later.
//!
//! The serialization and prompt frame follow Pi's compaction: the span is
//! rendered as a transcript (`[User]`, `[Assistant tool calls]`, `[Tool
//! result]`) with tool results truncated to `TOOL_RESULT_MAX_CHARS`, and the
//! instruction sits after a `<conversation>` block and a `<previous-summary>`
//! one. Without the truncation the summarization request grows to the size of
//! the context it is meant to shrink — which is what happened here before.

use super::provider::{Content, Message, Provider, Usage};

/// First line of the note this module inserts. The next compaction looks for
/// it to tell a checkpoint apart from a conversation turn.
const SUMMARY_MARKER: &str = "[summary of earlier conversation]";

/// First line of the code-written file ledger, on the line after the marker.
const LEDGER_PREFIX: &str = "[files]";

/// Cap per ledger list. A checkpoint is read in full on every model call, so
/// the list is bounded; the oldest entry is dropped first.
const LEDGER_MAX: usize = 40;

/// The summary system prompt, taken from Pi. The summary is a checkpoint, not a
/// turn: the model must not answer the conversation it is reading.
const SUMMARY_SYSTEM_PROMPT: &str = r#"You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.

Do NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary."#;

/// The checkpoint format, taken verbatim from Pi: fixed sections, and an
/// explicit instruction to keep exact paths, names and error messages.
const SUMMARY_PROMPT: &str = r#"The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

/// The update variant, taken from Pi: fold new messages into the previous
/// checkpoint instead of re-deriving it from memory.
const UPDATE_PROMPT: &str = r#"The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use this EXACT format:

## Goal
[Preserve existing goals, add new ones if the task expanded]

## Constraints & Preferences
- [Preserve existing, add new ones discovered]

## Progress
### Done
- [x] [Include previously done items AND newly completed items]

### In Progress
- [ ] [Current work - update based on progress]

### Blocked
- [Current blockers - remove if resolved]

## Key Decisions
- **[Decision]**: [Brief rationale] (preserve all previous, add new)

## Next Steps
1. [Update based on current state]

## Critical Context
- [Preserve important context, add new if needed]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

/// Tool output is truncated to this many characters when the span is serialized
/// for the summary (Pi's `TOOL_RESULT_MAX_CHARS`). Tool results from `read` and
/// `bash` are the largest contributor to context size, and the full text is not
/// needed to write a checkpoint.
const TOOL_RESULT_MAX_CHARS: usize = 2000;

/// Minimum number of most recent messages kept verbatim, so the model still
/// sees the latest exchange.
const KEEP_LAST_MIN: usize = 6;

/// Share of the compaction threshold the kept tail may occupy, in estimated
/// tokens. The summary can only replace everything *before* the tail, so an
/// unbounded tail turns every later model call back over the threshold and
/// compaction becomes a no-op (thrashing) — which is exactly what happens in
/// a long autonomous tool run with no fresh user message.
fn tail_budget(threshold: u64) -> u64 {
    (threshold / 4).max(2_000)
}

/// Cheap token estimate for one message: text bytes over four, tool-call
/// arguments included. Only used to bound the kept tail, so precision is not
/// critical.
fn msg_tokens(m: &Message) -> u64 {
    let mut bytes = m.text_content().len();
    if let Some(calls) = &m.tool_calls {
        for c in calls {
            bytes += c.function.arguments.len();
        }
    }
    (bytes as u64).div_ceil(4)
}

/// Serialize a span the way Pi does before summarizing: `[User]`, `[Assistant]`,
/// `[Assistant tool calls]` and `[Tool result]` lines, tool results truncated.
/// The point is that the model reads a transcript to summarize, not a
/// conversation to answer.
fn serialize(span: &[Message]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for m in span {
        let text = m.text_content();
        match m.role.as_str() {
            "user" if !text.is_empty() => {
                parts.push(format!("[User]: {text}"));
            }
            "assistant" => {
                if !text.is_empty() {
                    parts.push(format!("[Assistant]: {text}"));
                }
                if let Some(calls) = m.tool_calls.as_ref().filter(|c| !c.is_empty()) {
                    let rendered: Vec<String> = calls.iter().map(render_call).collect();
                    parts.push(format!("[Assistant tool calls]: {}", rendered.join("; ")));
                }
            }
            "tool" if !text.is_empty() => {
                parts.push(format!("[Tool result]: {}", truncate_for_summary(&text)));
            }
            _ => {}
        }
    }
    parts.join("\n\n")
}

/// One tool call as `name(k=json(v), k=json(v))`, Pi's rendering.
fn render_call(call: &super::provider::ToolCall) -> String {
    let parsed: serde_json::Value = match serde_json::from_str(&call.function.arguments) {
        Ok(value) => value,
        // Malformed arguments are shown as they came, not as `name()`: the
        // summary must not suggest the call had none.
        Err(_) => {
            let raw: String = call.function.arguments.chars().take(200).collect();
            return format!("{}(unparsed arguments: {raw})", call.function.name);
        }
    };
    let mut pairs: Vec<String> = Vec::new();
    if let serde_json::Value::Object(map) = &parsed {
        for (key, value) in map {
            pairs.push(format!("{key}={value}"));
        }
    }
    format!("{}({})", call.function.name, pairs.join(", "))
}

/// Truncate a tool result for the summary, Pi-style: keep the head and say how
/// much was dropped.
fn truncate_for_summary(text: &str) -> String {
    if text.len() <= TOOL_RESULT_MAX_CHARS {
        return text.to_string();
    }
    let dropped = text.len() - TOOL_RESULT_MAX_CHARS;
    let mut end = TOOL_RESULT_MAX_CHARS;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n\n[... {dropped} more characters truncated]",
        &text[..end]
    )
}

/// Tool outputs in the kept tail are re-capped to this many bytes during
/// compaction. The full output already served its purpose, and a handful of
/// 50 KB results would otherwise exceed the whole compaction budget by
/// themselves — forcing another compaction on every model call (thrashing).
const TAIL_TOOL_CAP: usize = 4 * 1024;

/// Shorten oversized tool outputs in the kept tail, keeping the end (errors
/// and final results sit at the bottom, mirroring the bash output cap).
fn recap_tail(tail: &mut [Message]) {
    for m in tail.iter_mut() {
        if m.role != "tool" {
            continue;
        }
        let Some(Content::Text(t)) = &m.content else {
            continue;
        };
        if t.len() <= TAIL_TOOL_CAP {
            continue;
        }
        let dropped = t.len() - TAIL_TOOL_CAP;
        let mut start = t.len() - TAIL_TOOL_CAP;
        while start < t.len() && !t.is_char_boundary(start) {
            start += 1;
        }
        m.content = Some(Content::Text(format!(
            "[output shortened during compaction; {dropped} bytes dropped]\n…\n{}",
            &t[start..]
        )));
    }
}

/// Estimated tokens of the kept tail.
fn tail_tokens(tail: &[Message]) -> u64 {
    tail.iter().map(msg_tokens).sum()
}

/// Whether the kept tail has to be shortened. True only when it does not fit
/// its own budget — which is the case the recap was written for. Cutting a tool
/// output that fits deletes the evidence for a claim the model just made.
fn tail_needs_recap(tail: &[Message], threshold: u64) -> bool {
    tail_tokens(tail) > tail_budget(threshold)
}

/// Files a span touched, split the way a reader needs them: which files were
/// read (so a claim can be re-checked) and which were changed.
#[derive(Default)]
struct Ledger {
    read: Vec<String>,
    modified: Vec<String>,
}

impl Ledger {
    /// Record one tool call. Only the tools that name a single file can be
    /// tracked: `grep` names a directory and `bash` names nothing, which is a
    /// limitation of the input, not a choice.
    fn record(&mut self, name: &str, args: &str) {
        let Some(path) = tool_path(args) else { return };
        match name {
            "read" => push_capped(&mut self.read, path),
            "write" | "edit" => push_capped(&mut self.modified, path),
            _ => {}
        }
    }

    /// Fold an earlier checkpoint's ledger in, so the list accumulates across
    /// compactions instead of restarting with each one.
    fn absorb(&mut self, other: Ledger) {
        for path in other.read {
            push_capped(&mut self.read, path);
        }
        for path in other.modified {
            push_capped(&mut self.modified, path);
        }
    }
}

/// Keep a bounded, insertion-ordered, duplicate-free list.
fn push_capped(list: &mut Vec<String>, path: String) {
    if list.contains(&path) {
        return;
    }
    if list.len() >= LEDGER_MAX {
        list.remove(0);
    }
    list.push(path);
}

/// The `path` argument of a tool call, if it has one.
fn tool_path(args: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(args).ok()?;
    value.get("path")?.as_str().map(str::to_string)
}

/// The ledger of a span: what its own tool calls touched, plus whatever an
/// earlier checkpoint already carried.
fn ledger_of(span: &[Message]) -> Ledger {
    let mut ledger = Ledger::default();
    for message in span {
        let text = message.text_content();
        if text.starts_with(SUMMARY_MARKER) {
            ledger.absorb(parse_ledger(&text));
        }
        if let Some(calls) = &message.tool_calls {
            for call in calls {
                ledger.record(&call.function.name, &call.function.arguments);
            }
        }
    }
    ledger
}

/// Render the ledger as the one line written under the summary marker.
fn render_ledger(ledger: &Ledger) -> Option<String> {
    let mut parts = Vec::new();
    if !ledger.read.is_empty() {
        parts.push(format!("read: {}", ledger.read.join(", ")));
    }
    if !ledger.modified.is_empty() {
        parts.push(format!("modified: {}", ledger.modified.join(", ")));
    }
    (!parts.is_empty()).then(|| format!("{LEDGER_PREFIX} {}", parts.join(" | ")))
}

/// Read back a ledger line written by [`render_ledger`].
fn parse_ledger(text: &str) -> Ledger {
    let mut ledger = Ledger::default();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix(LEDGER_PREFIX) else {
            continue;
        };
        for part in rest.split('|') {
            let Some((key, paths)) = part.trim().split_once(':') else {
                continue;
            };
            let target = match key.trim() {
                "read" => &mut ledger.read,
                "modified" => &mut ledger.modified,
                _ => continue,
            };
            for path in paths.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                push_capped(target, path.to_string());
            }
        }
        break;
    }
    ledger
}

/// Pick the index where the kept tail starts. The tail holds the most recent
/// messages, capped by `budget` estimated tokens and never starting on a `tool`
/// message (whose `assistant` parent would otherwise sit in the summarized
/// span). Returns `None` when nothing worth compacting remains.
///
/// Bounding the tail by size — not by the last user message — is what stops
/// the thrashing: in a long tool run the most recent user message can be
/// hundreds of messages back, and anchoring on it leaves a tail the summary
/// cannot shrink.
fn split_point(history: &[Message], keep_head: usize, budget: u64) -> Option<usize> {
    if history.len() <= keep_head + KEEP_LAST_MIN {
        return None;
    }
    // Start with the minimum tail, then extend backwards while the budget holds.
    let mut split = history.len() - KEEP_LAST_MIN;
    let mut used: u64 = history[split..].iter().map(msg_tokens).sum();
    while split > keep_head + 1 {
        let t = msg_tokens(&history[split - 1]);
        if used + t > budget {
            break;
        }
        used += t;
        split -= 1;
    }
    // Never start the tail on an orphaned tool result: walk back to the
    // assistant message that owns it, keeping the whole exchange together.
    while split > keep_head + 1 && history[split].role == "tool" {
        split -= 1;
    }
    // At least one message must be replaced by the summary, or the history
    // would not shrink and the next call would compact again.
    (split > keep_head + 1).then_some(split)
}

/// Role of the summary note. A `user` turn when the tail opens on something
/// other than a user message, so the rebuilt history still starts on `user`
/// (Anthropic and Gemini require it; OpenAI tolerates either). A `system` note
/// otherwise — those adapters hoist system messages to the top-level prompt.
fn summary_role(tail: &[Message]) -> &'static str {
    if tail.first().is_some_and(|m| m.role == "user") {
        "system"
    } else {
        "user"
    }
}

/// Summarize `history[keep_head..split]` into one message. The kept tail is
/// bounded by `threshold` (see [`tail_budget`]), so compaction always brings
/// the context back under the limit instead of repeating as a no-op.
///
/// Returns the messages that were replaced by the summary together with the
/// usage of the summarization call. Nothing to compact yields an empty span
/// and zero usage; an unusable (empty) summary leaves the history untouched
/// but still returns the call's usage, because that completion was billed.
pub async fn compact(
    provider: &Provider,
    history: &mut Vec<Message>,
    keep_head: usize,
    threshold: u64,
) -> Result<(Vec<Message>, Usage), String> {
    let Some(split) = split_point(history, keep_head, tail_budget(threshold)) else {
        return Ok((Vec::new(), Usage::default()));
    };

    let span = &history[keep_head..split];
    // Pi keeps the previous checkpoint apart from the messages to summarize and
    // hands it in <previous-summary>; Thegan's earlier checkpoint rides inside
    // the span as a marked message, so pull it out and serialize the rest.
    let previous: Option<String> = span
        .iter()
        .find(|m| m.text_content().starts_with(SUMMARY_MARKER))
        .map(|m| m.text_content());
    let messages: Vec<Message> = span
        .iter()
        .filter(|m| !m.text_content().starts_with(SUMMARY_MARKER))
        .cloned()
        .collect();

    // Pi's prompt frame: the serialized conversation, then the previous summary
    // when there is one, then the instruction.
    let mut prompt = format!(
        "<conversation>\n{}\n</conversation>\n\n",
        serialize(&messages)
    );
    if let Some(prev) = &previous {
        prompt.push_str(&format!(
            "<previous-summary>\n{prev}\n</previous-summary>\n\n"
        ));
    }
    prompt.push_str(if previous.is_some() {
        UPDATE_PROMPT
    } else {
        SUMMARY_PROMPT
    });
    // Tell the summarizer what has already been touched, so it can keep the
    // paths it does not repeat from the span.
    if let Some(line) = render_ledger(&ledger_of(span)) {
        prompt.push_str(&format!("\n\n{line}\n"));
    }

    let request = vec![
        Message::system(SUMMARY_SYSTEM_PROMPT),
        Message::user(&prompt),
    ];
    let (summary, usage) = provider.complete(&request, &[]).await?;
    let text = summary.text_content();
    if text.trim().is_empty() {
        // The completion was billed even though the summary is unusable. Keep
        // the history and hand the usage back so the caller can still account
        // for it, matching the documented contract above.
        crate::debug!("compact: model returned an empty summary; history kept as is");
        return Ok((Vec::new(), usage));
    }

    let head: Vec<Message> = history[..keep_head].to_vec();
    let dropped: Vec<Message> = history[keep_head..split].to_vec();
    let mut tail: Vec<Message> = history[split..].to_vec();
    // The recap exists to stop the thrashing, not to shrink a tail that already
    // fits its budget: cutting the most recent tool output to 4 KB while the
    // context has room deletes the evidence for a claim the model just made.
    if tail_needs_recap(&tail, threshold) {
        recap_tail(&mut tail);
    }

    let ledger = ledger_of(&dropped);
    let note = match render_ledger(&ledger) {
        Some(line) => format!("{SUMMARY_MARKER}\n{line}\n{text}"),
        None => format!("{SUMMARY_MARKER}\n{text}"),
    };
    let summary = match summary_role(&tail) {
        "user" => Message::user(&note),
        _ => Message::system(&note),
    };

    history.clear();
    history.extend(head);
    history.push(summary);
    history.extend(tail);
    Ok((dropped, usage))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(role: &str) -> Message {
        Message {
            role: role.into(),
            content: Some("x".into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    #[test]
    fn split_never_starts_on_a_tool_message() {
        // A user turn with an assistant fan-out of 8 tool results, then more
        // exchanges so there is something to compact.
        let mut h = vec![m("system"), m("user"), m("assistant")];
        for _ in 0..8 {
            h.push(m("tool"));
        }
        h.push(m("assistant"));
        for _ in 0..20 {
            h.push(m("user"));
            h.push(m("assistant"));
            h.push(m("tool"));
            h.push(m("tool"));
        }
        // A tiny budget keeps the minimum tail and forces the boundary walk.
        let s = split_point(&h, 1, 1).unwrap();
        assert_ne!(h[s].role, "tool", "split at {s} = {}", h[s].role);
    }

    #[test]
    fn long_tool_run_bounds_the_tail() {
        // head + a single user turn, then a long assistant/tool run with no
        // fresh user message. Anchoring the tail on the distant user message
        // would keep the whole run; the budget must not.
        let mut h = vec![m("system"), m("user")];
        for _ in 0..400 {
            h.push(m("assistant"));
            h.push(m("tool"));
        }
        let s = split_point(&h, 1, 100).unwrap();
        assert_ne!(h[s].role, "tool");
        let tail: u64 = h[s..].iter().map(msg_tokens).sum();
        assert!(tail <= 100 + 8, "tail {tail} tokens over budget");
        assert!(h.len() - s < 200, "tail of {} messages", h.len() - s);
    }

    #[test]
    fn big_tool_outputs_do_not_inflate_the_tail() {
        // 40 assistant/tool pairs with 4 KB tool results: the budget keeps a
        // handful, not all 80 messages.
        let mut h = vec![m("system"), m("user")];
        for _ in 0..40 {
            h.push(m("assistant"));
            h.push(Message::tool("c", &"x".repeat(4096)));
        }
        let s = split_point(&h, 1, 4_000).unwrap();
        assert_ne!(h[s].role, "tool");
        assert!(h.len() - s < 40, "tail of {} messages", h.len() - s);
    }

    #[test]
    fn summary_role_keeps_history_opening_on_user() {
        // A user tail lets the summary stay a system note (hoisted by the
        // Anthropic/Gemini adapters); anything else makes it a user turn so the
        // rebuilt history still opens on `user`.
        assert_eq!(summary_role(&[m("user")]), "system");
        assert_eq!(summary_role(&[m("assistant")]), "user");
        assert_eq!(summary_role(&[Message::tool("c", "x")]), "user");
        assert_eq!(summary_role(&[]), "user");
    }

    #[test]
    fn short_history_is_left_alone() {
        let h = vec![m("system"), m("user"), m("assistant")];
        assert!(split_point(&h, 1, u64::MAX).is_none());
    }

    #[test]
    fn recap_tail_shortens_only_large_tool_outputs() {
        let big = "x".repeat(50 * 1024);
        let mut tail = vec![
            Message::tool("c1", &big),
            Message::tool("c2", "small result"),
            Message::user("keep me intact"),
        ];
        recap_tail(&mut tail);
        let t0 = tail[0].text_content();
        assert!(t0.len() <= TAIL_TOOL_CAP + 128, "{} bytes", t0.len());
        assert!(t0.contains("shortened during compaction"));
        assert!(t0.ends_with("xxxx"), "keeps the end");
        assert_eq!(tail[1].text_content(), "small result");
        assert_eq!(tail[2].text_content(), "keep me intact");
    }

    /// The ledger is the pointer that survives: a file read early is still
    /// named after several compactions.
    #[test]
    fn ledger_collects_paths_and_carries_them_forward() {
        let earlier = Message::system(&format!(
            "{SUMMARY_MARKER}\n{LEDGER_PREFIX} read: old.rs | modified: touched.rs\n{SUMMARY_MARKER} body"
        ));
        let mut span = vec![earlier, m("user")];
        span.push(Message {
            tool_calls: Some(vec![tool("read", r#"{"path":"a.rs"}"#)]),
            ..m("assistant")
        });
        span.push(Message {
            tool_calls: Some(vec![tool("edit", r#"{"path":"b.rs","old":"x","new":"y"}"#)]),
            ..m("assistant")
        });
        // grep names a directory and bash names nothing; neither is a file.
        span.push(Message {
            tool_calls: Some(vec![tool("grep", r#"{"pattern":"x","path":"src"}"#)]),
            ..m("assistant")
        });
        let ledger = ledger_of(&span);
        assert_eq!(ledger.read, vec!["old.rs", "a.rs"]);
        assert_eq!(ledger.modified, vec!["touched.rs", "b.rs"]);

        // Render, read back: the line is what the next compaction will find.
        let line = render_ledger(&ledger).unwrap();
        let back = parse_ledger(&format!("{SUMMARY_MARKER}\n{line}\nbody"));
        assert_eq!(back.read, ledger.read);
        assert_eq!(back.modified, ledger.modified);
    }

    #[test]
    fn ledger_ignores_duplicates_and_stays_bounded() {
        let mut ledger = Ledger::default();
        for i in 0..(LEDGER_MAX + 10) {
            ledger.record("read", &format!(r#"{{"path":"f{i}.rs"}}"#));
        }
        assert_eq!(ledger.read.len(), LEDGER_MAX);
        assert_eq!(ledger.read[0], "f10.rs", "oldest dropped first");
        ledger.record("read", r#"{"path":"f11.rs"}"#);
        assert_eq!(ledger.read.len(), LEDGER_MAX, "no duplicate");
        // A call without a path argument is ignored, not recorded as "".
        ledger.record("read", r#"{"offset":3}"#);
        assert_eq!(ledger.read.len(), LEDGER_MAX);
    }

    /// The reverse of the bug this replaced: a tool output that fits the kept
    /// tail must survive compaction whole.
    #[test]
    fn a_tail_that_fits_its_budget_is_not_recapped() {
        let tail = vec![Message::tool("c1", &"x".repeat(50 * 1024))];
        // ~12.5k estimated tokens; a 100k threshold leaves 25k of room.
        assert!(!tail_needs_recap(&tail, 100_000));
        assert_eq!(tail_budget(100_000), 25_000);
        // With almost no room the recap still does its job.
        assert!(tail_needs_recap(&tail, 1_000));
    }

    fn tool(name: &str, args: &str) -> super::super::provider::ToolCall {
        super::super::provider::ToolCall {
            id: "c".into(),
            kind: "function".into(),
            function: super::super::provider::FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    #[test]
    fn recap_tail_cuts_on_char_boundary() {
        // Multi-byte chars straddling the cut must not panic.
        let big = "ä".repeat(10 * 1024);
        let mut tail = vec![Message::tool("c1", &big)];
        recap_tail(&mut tail);
        assert!(tail[0].text_content().contains('ä'));
    }

    /// The serialized span is a transcript, not a conversation, and a tool
    /// result past the cap does not survive whole — Pi's shape.
    #[test]
    fn serialize_matches_pi_shape_and_truncates_tool_results() {
        let big = "x".repeat(TOOL_RESULT_MAX_CHARS + 500);
        let span = vec![
            Message {
                role: "user".into(),
                content: Some("hello".into()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
            Message {
                role: "assistant".into(),
                content: Some("checking".into()),
                tool_calls: Some(vec![tool("read", r#"{"path":"a.rs"}"#)]),
                tool_call_id: None,
                reasoning_content: None,
            },
            Message::tool("c", &big),
        ];
        let s = serialize(&span);
        assert!(s.contains("[User]: hello"), "{s}");
        assert!(s.contains("[Assistant]: checking"), "{s}");
        assert!(
            s.contains(r#"[Assistant tool calls]: read(path="a.rs")"#),
            "{s}"
        );
        assert!(s.contains("[Tool result]: "), "{s}");
        assert!(s.contains("more characters truncated]"), "{s}");
        assert!(
            !s.contains(&big),
            "a tool result past the cap must not survive whole"
        );
    }

    #[test]
    fn truncate_for_summary_keeps_the_head_and_counts_the_rest() {
        assert_eq!(truncate_for_summary("short"), "short");
        let long = "a".repeat(TOOL_RESULT_MAX_CHARS + 42);
        let cut = truncate_for_summary(&long);
        assert!(cut.starts_with(&"a".repeat(TOOL_RESULT_MAX_CHARS)));
        assert!(cut.contains("[... 42 more characters truncated]"));
        // A cut that would split a multi-byte char must not panic.
        let multi = "ä".repeat(TOOL_RESULT_MAX_CHARS);
        assert!(truncate_for_summary(&multi).starts_with('ä'));
    }
}

/// Reproduces finding F0 of the errwise review of 2026-12-10
/// (see `thegan-errwise-review/verification.md`). Fails while the defect exists.
#[cfg(test)]
mod errwise_findings {
    use crate::agent::provider::{FunctionCall, ToolCall};

    /// F0: a tool call whose arguments are not valid JSON is rendered as
    /// `name()` in the compaction summary, as if it had no arguments.
    #[test]
    fn errwise_f00_malformed_tool_arguments_are_not_silently_dropped() {
        let call = ToolCall {
            id: "c".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "edit".into(),
                arguments: r#"{"path": "src/main.rs", "old": "x"#.into(),
            },
        };
        let rendered = super::render_call(&call);
        assert_ne!(rendered, "edit()", "arguments silently dropped");
    }
}
