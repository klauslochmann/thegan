//! History compaction.
//!
//! When the context grows close to the model's window we replace the middle
//! span with a single model-written summary. The leading messages (system
//! prompt and the injected memory profile) are always preserved, and the span
//! that is dropped is returned so the caller can mine it for durable memory.
//! This is the one place where "minimal" costs an extra completion.

use super::provider::{Message, Provider};

/// Number of most recent messages that are never compacted away.
const KEEP_LAST: usize = 6;

/// Summarize `history[keep_head..len-KEEP_LAST]` into one message.
///
/// Returns the messages that were replaced by the summary (empty when there
/// was nothing to compact).
pub async fn compact(
    provider: &Provider,
    history: &mut Vec<Message>,
    keep_head: usize,
) -> Result<Vec<Message>, String> {
    // Keep the leading messages plus the tail; nothing to do otherwise.
    if history.len() <= keep_head + KEEP_LAST {
        return Ok(Vec::new());
    }

    let split = history.len() - KEEP_LAST;
    let mut prompt = String::from(
        "Summarize the conversation so far into dense notes. Keep facts, decisions, \
         file paths and open tasks. Reply with the summary only.\n\n",
    );
    for m in &history[keep_head..split] {
        if let Some(content) = &m.content {
            prompt.push_str(&format!("{}: {}\n", m.role, content));
        }
    }

    let request = vec![
        Message::system("You compress conversation history."),
        Message::user(&prompt),
    ];
    let (summary, _) = provider.complete(&request, &[]).await?;
    let text = summary.content.unwrap_or_default();

    let head: Vec<Message> = history[..keep_head].to_vec();
    let dropped: Vec<Message> = history[keep_head..split].to_vec();
    let tail: Vec<Message> = history[split..].to_vec();

    history.clear();
    history.extend(head);
    history.push(Message::system(&format!(
        "[summary of earlier conversation]\n{text}"
    )));
    history.extend(tail);
    Ok(dropped)
}
