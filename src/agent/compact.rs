//! History compaction.
//!
//! When the context grows close to the model's window we replace all but the
//! most recent messages with a single model-written summary. This is the one
//! place where "minimal" costs an extra completion.

use super::provider::{Message, Provider};

/// Number of most recent messages that are never compacted away.
const KEEP_LAST: usize = 6;

pub async fn compact(provider: &Provider, history: &mut Vec<Message>) -> Result<(), String> {
    // Keep the leading system prompt plus the tail; nothing to do otherwise.
    if history.len() <= KEEP_LAST + 1 {
        return Ok(());
    }

    let split = history.len() - KEEP_LAST;
    let mut prompt = String::from(
        "Summarize the conversation so far into dense notes. Keep facts, decisions, \
         file paths and open tasks. Reply with the summary only.\n\n",
    );
    for m in &history[1..split] {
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

    let head = history[0].clone();
    let tail: Vec<Message> = history[split..].to_vec();

    history.clear();
    history.push(head);
    history.push(Message::system(&format!(
        "[summary of earlier conversation]\n{text}"
    )));
    history.extend(tail);
    Ok(())
}
