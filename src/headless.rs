//! Headless mode (`-p`/`--print`): one turn, then exit.
//!
//! Built for scripts and for other programs that want Thegan as a component
//! rather than as a chat. The answer is the only thing on stdout; tool
//! activity and the cost footer stay on stderr, so `thegan -p … > answer.txt`
//! is a clean pipe. With `--json`, stdout carries one JSON object per line
//! instead of prose — `text` deltas, a `tool` line per call, and exactly one
//! `result` or `error` line at the end.
//!
//! Two deliberate differences from the local CLI: there is no slash-command
//! surface, and nothing is written to memory. A scripted run must not be able
//! to change the assistant's curated profile, so `main` leaves the episodic
//! log and both distillation triggers off before the agent is built. The
//! profile is still *read*: a headless run answers with the same context.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::json;

use crate::agent::Agent;
use crate::config::Config;
use crate::status;

/// Run one turn and return. A provider or configuration error exits non-zero
/// after naming it — on stderr in text mode, as a JSON `error` event with
/// `--json`.
pub async fn run(
    mut agent: Agent,
    cfg: Config,
    prompt: String,
    json_output: bool,
) -> Result<(), String> {
    // Ctrl-C stops the turn at the next step, like the REPL: a second one
    // gives up on the process. There is no `/stop` here, so the signal is the
    // only way out of a long tool call.
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            // Counted here, not read from `cancel`: the turn timeout sets that
            // flag too, and must not turn the first Ctrl-C into an exit.
            let mut pressed = false;
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    break;
                }
                if pressed {
                    crate::log::fresh_stderr_line();
                    std::process::exit(130);
                }
                pressed = true;
                cancel.store(true, Ordering::Relaxed);
                eprintln!("\n[stopping after the current step…]");
            }
        });
    }

    // Like the Telegram service: a turn still running after THEGAN_TURN_TIMEOUT
    // is stopped. Without a watcher, an autonomous run that keeps exploring has
    // nothing to end it but the round budget — the endless loop this guards
    // against.
    let timed_out = Arc::new(AtomicBool::new(false));
    {
        let cancel = cancel.clone();
        let timed_out = timed_out.clone();
        let cap = crate::config::turn_timeout();
        tokio::spawn(async move {
            tokio::time::sleep(cap).await;
            timed_out.store(true, Ordering::Relaxed);
            cancel.store(true, Ordering::Relaxed);
            crate::log::fresh_stderr_line();
            eprintln!("[turn exceeded {}s — stopping]", cap.as_secs());
        });
    }

    let streamed = std::sync::Mutex::new(String::new());
    let result = agent
        .run_turn_stream(
            &prompt,
            |delta| {
                let mut s = streamed.lock().unwrap();
                s.push_str(delta);
                if json_output {
                    // One line per delta keeps a consumer simple: read a line,
                    // parse it, no stream reassembly needed.
                    crate::outln!("{}", event("text", json!({ "delta": delta })));
                } else {
                    crate::out!("{delta}");
                    crate::log::stdout_open(!delta.ends_with('\n'));
                }
            },
            |label| {
                if json_output {
                    crate::outln!("{}", event("tool", json!({ "label": label })));
                }
                // Text mode needs nothing here: the agent already logs the
                // readable tool line to stderr.
            },
            &cancel,
        )
        .await;

    let streamed = streamed.into_inner().unwrap_or_else(|e| e.into_inner());
    crate::log::stdout_open(false);

    let reply = match result {
        Ok(reply) => reply,
        Err(e) => {
            // A turn that was stopped or failed still spent money. Record it, and
            // in JSON mode report the counters reached rather than only the error:
            // a scripted caller cannot see the spend any other way.
            let stats = agent.last_stats();
            if let Some(s) = stats {
                agent.record_turn_cost(s);
            }
            // "stopped by user" is what the cancel flag reports; when the clock
            // is what stopped the turn, say so instead.
            let reason = if timed_out.load(Ordering::Relaxed) {
                format!(
                    "turn exceeded {}s and was stopped",
                    crate::config::turn_timeout().as_secs()
                )
            } else {
                e.clone()
            };
            if json_output {
                let fields = match stats {
                    Some(s) => json!({
                        "message": reason,
                        "calls": s.calls,
                        "tools": s.tools,
                        "total_tokens": s.total_tokens,
                        "cost_usd": s.cost_known.then_some(s.cost),
                        "elapsed_ms": s.elapsed_ms,
                    }),
                    None => json!({ "message": reason }),
                };
                crate::outln!("{}", event("error", fields));
            } else {
                crate::log::fresh_stderr_line();
                eprintln!("thegan: {reason}");
            }
            return Err(e);
        }
    };

    if !json_output {
        // Providers normally stream the final text; a backend that only put it
        // in the completed message would otherwise print nothing.
        if !reply.is_empty() && !streamed.trim_end().ends_with(reply.trim_end()) {
            crate::outln!("{reply}");
        } else if !streamed.is_empty() && !streamed.ends_with('\n') {
            crate::outln!();
        }
    }

    if let Some(stats) = agent.last_stats() {
        // Billed calls are recorded even here: spend is not a memory feature.
        agent.record_turn_cost(stats);
        if json_output {
            crate::outln!(
                "{}",
                event(
                    "result",
                    json!({
                        "text": if reply.is_empty() { streamed.clone() } else { reply.clone() },
                        "provider": agent.provider_label(),
                        "model": stats.model,
                        "calls": stats.calls,
                        "tools": stats.tools,
                        "context_tokens": stats.context_tokens,
                        "prompt_tokens": stats.prompt_tokens,
                        "completion_tokens": stats.completion_tokens,
                        "total_tokens": stats.total_tokens,
                        "cost_usd": stats.cost_known.then_some(stats.cost),
                        "reasoning_tokens": stats.reasoning_known.then_some(stats.reasoning_tokens),
                        "elapsed_ms": stats.elapsed_ms,
                    }),
                )
            );
        } else if let Some(footer) = status::cli_footer(stats, &agent.provider_label(), &cfg) {
            crate::log::fresh_stderr_line();
            eprintln!("\n{footer}");
        }
    }

    // Nothing can have been staged (the log is off), but drain the slot so a
    // future change cannot leave a distillation handle dangling.
    let _ = agent.take_completed_distillations();
    Ok(())
}

/// One JSONL event: `{"type": …, …}`. The type always comes first and the
/// remaining fields follow in a stable order, so a consumer can match on the
/// first bytes of the line instead of parsing it first.
fn event(kind: &str, fields: serde_json::Value) -> String {
    let mut line = format!("{{\"type\":{}", serde_json::Value::String(kind.to_string()));
    if let serde_json::Value::Object(map) = fields {
        for (key, value) in map {
            line.push(',');
            line.push_str(&serde_json::Value::String(key).to_string());
            line.push(':');
            line.push_str(&value.to_string());
        }
    }
    line.push('}');
    line
}

#[cfg(test)]
mod tests {
    use super::event;
    use serde_json::json;

    #[test]
    fn event_starts_with_its_type_and_is_one_line() {
        let line = event("result", json!({ "calls": 2, "cost_usd": null }));
        assert!(line.starts_with(r#"{"type":"result","#), "{line}");
        assert!(!line.contains('\n'));
        let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["type"], "result");
        assert_eq!(parsed["calls"], 2);
        assert!(parsed["cost_usd"].is_null());
    }

    #[test]
    fn a_delta_with_newlines_stays_one_line() {
        let line = event("text", json!({ "delta": "a\nb" }));
        assert!(!line.contains('\n'), "{line}");
        let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["delta"], "a\nb");
    }
}
