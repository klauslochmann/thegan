//! History compaction.
//!
//! When the context grows close to the model's window we replace the middle
//! span with a single model-written summary. The leading messages (system
//! prompt and the injected memory profile) are always preserved, and the span
//! that is dropped is returned so the caller can mine it for durable memory.
//! This is the one place where "minimal" costs an extra completion.

use super::provider::{Content, Message, Provider, Usage};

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

    let mut prompt = String::from(
        "Summarize the conversation so far into dense notes. Keep facts, decisions, \
         file paths and open tasks. Reply with the summary only.\n\n",
    );
    for m in &history[keep_head..split] {
        let content = m.text_content();
        if !content.is_empty() {
            prompt.push_str(&format!("{}: {}\n", m.role, content));
        }
        if let Some(calls) = &m.tool_calls {
            for c in calls {
                prompt.push_str(&format!(
                    "assistant called {} {}\n",
                    c.function.name, c.function.arguments
                ));
            }
        }
    }

    let request = vec![
        Message::system("You compress conversation history."),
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
    recap_tail(&mut tail);

    let note = format!("[summary of earlier conversation]\n{text}");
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

    #[test]
    fn recap_tail_cuts_on_char_boundary() {
        // Multi-byte chars straddling the cut must not panic.
        let big = "ä".repeat(10 * 1024);
        let mut tail = vec![Message::tool("c1", &big)];
        recap_tail(&mut tail);
        assert!(tail[0].text_content().contains('ä'));
    }
}
