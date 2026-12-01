//! History compaction.
//!
//! When the context grows close to the model's window we replace the middle
//! span with a single model-written summary. The leading messages (system
//! prompt and the injected memory profile) are always preserved, and the span
//! that is dropped is returned so the caller can mine it for durable memory.
//! This is the one place where "minimal" costs an extra completion.

use super::provider::{Content, Message, Provider, Usage};

/// Number of most recent messages that are never compacted away.
const KEEP_LAST: usize = 6;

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

/// Pick the index where the kept tail starts: at most `KEEP_LAST` messages
/// from the end, moved *earlier* until it begins on a user message. That way
/// an assistant `tool_calls` message is never separated from its `tool`
/// results (the API rejects orphaned tool messages), and the tail never starts
/// mid-exchange. Returns `None` when nothing worth compacting remains.
fn split_point(history: &[Message], keep_head: usize) -> Option<usize> {
    if history.len() <= keep_head + KEEP_LAST {
        return None;
    }
    let mut split = history.len() - KEEP_LAST;
    while split > keep_head && history[split].role != "user" {
        split -= 1;
    }
    // Nothing between head and the tail start → nothing to summarize.
    (split > keep_head).then_some(split)
}

/// Summarize `history[keep_head..split]` into one message.
///
/// Returns the messages that were replaced by the summary together with the
/// usage of the summarization call (empty span and zero usage when there was
/// nothing to compact, or when the model returned no usable summary — in that
/// case the history is left untouched and no cost is charged to the caller).
pub async fn compact(
    provider: &Provider,
    history: &mut Vec<Message>,
    keep_head: usize,
) -> Result<(Vec<Message>, Usage), String> {
    let Some(split) = split_point(history, keep_head) else {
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
        return Err("model returned an empty summary; history kept as is".into());
    }

    let head: Vec<Message> = history[..keep_head].to_vec();
    let dropped: Vec<Message> = history[keep_head..split].to_vec();
    let mut tail: Vec<Message> = history[split..].to_vec();
    recap_tail(&mut tail);

    history.clear();
    history.extend(head);
    history.push(Message::system(&format!(
        "[summary of earlier conversation]\n{text}"
    )));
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
        // system, then a user turn with an assistant fan-out of 8 tool results
        let mut h = vec![m("system"), m("user"), m("assistant")];
        for _ in 0..8 {
            h.push(m("tool"));
        }
        h.push(m("assistant"));
        h.push(m("user"));
        h.push(m("assistant"));
        let s = split_point(&h, 1).unwrap_or(0);
        assert!(
            s == 0 || h[s].role == "user",
            "split at {s} = {}",
            h[s].role
        );
    }

    #[test]
    fn split_moves_back_to_user_boundary() {
        let h = vec![
            m("system"),
            m("user"),
            m("assistant"),
            m("user"),
            m("assistant"),
            m("tool"),
            m("tool"),
            m("assistant"),
            m("user"),
            m("assistant"),
            m("tool"),
            m("assistant"),
        ];
        let s = split_point(&h, 1).unwrap();
        assert_eq!(h[s].role, "user");
        assert!(s >= 2);
    }

    #[test]
    fn short_history_is_left_alone() {
        let h = vec![m("system"), m("user"), m("assistant")];
        assert!(split_point(&h, 1).is_none());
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
