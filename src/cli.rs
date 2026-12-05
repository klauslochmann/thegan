//! Local command-line mode: the default when `thegan` starts without
//! arguments. Telegram is not loaded, no bot token or chat id is required, and
//! nothing is sent to a chat. Answers go to stdout; logs, tool activity and
//! the cost footer go to stderr, so a pipe stays clean.

use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::agent::Agent;
use crate::config::Config;
use crate::status;

const HELP: &str = "\
Commands:
  /new [forget]     Start a fresh session; `forget` skips distillation.
  /compact          Compress the conversation history now.
  /model [n|id]     List configured models or switch the active one.
  /memory           Show the curated memory profile and log statistics.
  /cost [days]      Show model spend for the last N days (default 7).
  /status           Uptime, active model, last turn and today's spend.
  /jobs             List background jobs and their state.
  /mcp              Show MCP server health.
  /remember <text>  Append a durable fact to the memory log.
  /forget <id|text> Remove matching memory entries.
  /promote <id>     Stage a memory entry for the curated profile.
  /approve          Apply the candidate profile (THEGAN_CURATE_AUTO=0).
  /reject           Discard the candidate profile.
  /help             Show this help.
  /exit, /quit      Leave the CLI.

Ctrl-C stops a running turn; at the prompt it exits.
";

enum Command {
    Exit,
    New { forget: bool },
    Compact,
    Model(Option<String>),
    Memory,
    Cost(Option<u64>),
    Status,
    Jobs,
    Mcp,
    Remember(String),
    Forget(String),
    Promote(String),
    Approve,
    Reject,
    Help,
}

/// Parse a slash command. `None` means ordinary prompt text.
fn parse_command(line: &str) -> Option<Result<Command, String>> {
    let line = line.trim();
    if !line.starts_with('/') {
        return None;
    }
    let mut parts = line.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("").trim();
    let need = |what: &str| Err(format!("usage: {what}"));
    let cmd = match name {
        "/exit" | "/quit" => Command::Exit,
        "/help" => Command::Help,
        "/new" => match arg {
            "" => Command::New { forget: false },
            "forget" => Command::New { forget: true },
            _ => return Some(need("/new [forget]")),
        },
        "/compact" => Command::Compact,
        "/model" => Command::Model((!arg.is_empty()).then(|| arg.to_string())),
        "/memory" => Command::Memory,
        "/cost" => Command::Cost(match arg {
            "" => None,
            other => match other.parse::<u64>() {
                Ok(n) => Some(n),
                Err(_) => return Some(Err(format!("usage: /cost [days] (got {other:?})"))),
            },
        }),
        "/status" => Command::Status,
        "/jobs" => Command::Jobs,
        "/mcp" => Command::Mcp,
        "/remember" if !arg.is_empty() => Command::Remember(arg.to_string()),
        "/remember" => return Some(need("/remember <text>")),
        "/forget" if !arg.is_empty() => Command::Forget(arg.to_string()),
        "/forget" => return Some(need("/forget <id|text>")),
        "/promote" if !arg.is_empty() => Command::Promote(arg.to_string()),
        "/promote" => return Some(need("/promote <id>")),
        "/approve" => Command::Approve,
        "/reject" => Command::Reject,
        other => return Some(Err(format!("unknown command '{other}' (try /help)"))),
    };
    Some(Ok(cmd))
}

/// Run the local REPL until EOF, `/exit` or Ctrl-C at the prompt.
pub async fn run(mut agent: Agent, cfg: Config) -> Result<(), String> {
    let interactive = io::stdin().is_terminal();
    let started = std::time::Instant::now();
    let busy = Arc::new(AtomicBool::new(false));
    let cancel = Arc::new(AtomicBool::new(false));

    // One signal task for the whole session. At the prompt Ctrl-C exits; during
    // a turn the first Ctrl-C asks the agent loop to stop and a second one
    // forces the process down, matching the escape hatch users expect.
    {
        let busy = busy.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    break;
                }
                if !busy.load(Ordering::Relaxed) {
                    std::process::exit(0);
                }
                if cancel.swap(true, Ordering::Relaxed) {
                    eprintln!();
                    std::process::exit(130);
                }
                eprintln!("\n[stopping after the current step…]");
            }
        });
    }

    if interactive {
        eprintln!(
            "thegan {} — local CLI, Telegram is off. /help for commands, /exit to quit.",
            env!("CARGO_PKG_VERSION")
        );
    }

    let stdin = io::stdin();
    let mut input = String::new();
    loop {
        if interactive {
            print!("you> ");
            let _ = io::stdout().flush();
            // stdout is mid-line until the user presses Enter; keep any stderr
            // line (tool activity) off the prompt line.
            crate::log::stdout_open(true);
        }
        input.clear();
        let read = stdin
            .read_line(&mut input)
            .map_err(|e| format!("stdin: {e}"))?;
        if read == 0 {
            break;
        }
        crate::log::stdout_open(false);
        let line = input.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(parsed) = parse_command(line) {
            let command = match parsed {
                Ok(c) => c,
                Err(e) => {
                    if interactive {
                        eprintln!("{e}");
                        continue;
                    }
                    return Err(e);
                }
            };
            match command {
                Command::Exit => break,
                Command::Help => print!("{HELP}"),
                Command::New { forget } => {
                    let (dropped, done) = agent.reset(!forget);
                    println!("{dropped} message(s) dropped.");
                    if let Some(done) = done {
                        eprint!("distilling memory… ");
                        match done.await {
                            Ok(Ok((facts, usage))) => {
                                let footer = status::memory_footer(
                                    &agent.provider_label(),
                                    &agent.active_model(),
                                    &usage,
                                );
                                eprintln!("{facts} fact(s) added.\n{footer}");
                            }
                            Ok(Err(e)) => eprintln!("failed: {e}"),
                            Err(_) => eprintln!("failed: distillation task ended"),
                        }
                    }
                }
                Command::Compact => match agent.compact_now().await {
                    Ok((before, after, usage)) if after < before => {
                        let footer = status::memory_footer(
                            &agent.provider_label(),
                            &agent.active_model(),
                            &usage,
                        );
                        println!("Compacted: {before} → {after} messages.\n{footer}");
                    }
                    Ok(_) => println!("Nothing to compact yet (history is already short)."),
                    Err(e) => {
                        if interactive {
                            eprintln!("compaction failed: {e}");
                            continue;
                        }
                        return Err(e);
                    }
                },
                Command::Model(None) => println!("{}", agent.model_list()),
                Command::Model(Some(arg)) => match agent.set_model(&arg) {
                    Ok(note) => println!("{note}"),
                    Err(e) => {
                        if interactive {
                            eprintln!("{e}");
                            continue;
                        }
                        return Err(e);
                    }
                },
                Command::Memory => println!("{}", agent.memory_status()),
                Command::Cost(days) => println!("{}", agent.cost_report(days.unwrap_or(7))),
                Command::Status => println!("{}", agent.status_report(started)),
                Command::Jobs => println!("{}", agent.jobs_report()),
                Command::Mcp => println!("{}", agent.mcp_report()),
                Command::Remember(text) => match agent.remember(&text) {
                    Ok(note) => println!("{note}"),
                    Err(e) => {
                        if interactive {
                            eprintln!("{e}");
                            continue;
                        }
                        return Err(e);
                    }
                },
                Command::Forget(key) => match agent.forget(&key) {
                    Ok(note) => println!("{note}"),
                    Err(e) => {
                        if interactive {
                            eprintln!("{e}");
                            continue;
                        }
                        return Err(e);
                    }
                },
                Command::Promote(id) => match agent.promote(&id) {
                    Ok(note) => println!("{note}"),
                    Err(e) => {
                        if interactive {
                            eprintln!("{e}");
                            continue;
                        }
                        return Err(e);
                    }
                },
                Command::Approve => match agent.approve() {
                    Ok(note) => println!("{note}"),
                    Err(e) => {
                        if interactive {
                            eprintln!("{e}");
                            continue;
                        }
                        return Err(e);
                    }
                },
                Command::Reject => match agent.reject() {
                    Ok(note) => println!("{note}"),
                    Err(e) => {
                        if interactive {
                            eprintln!("{e}");
                            continue;
                        }
                        return Err(e);
                    }
                },
            }
            continue;
        }

        // Ordinary prompt. stdout carries the answer; stderr carries the
        // footer, so `thegan < prompt > answer` stays usable.
        busy.store(true, Ordering::Relaxed);
        cancel.store(false, Ordering::Relaxed);
        let streamed = std::sync::Mutex::new(String::new());
        let result = agent
            .run_turn_stream(
                line,
                |delta| {
                    let mut s = streamed.lock().unwrap();
                    s.push_str(delta);
                    print!("{delta}");
                    let _ = io::stdout().flush();
                    crate::log::stdout_open(!delta.ends_with('\n'));
                },
                |_| {},
                &cancel,
            )
            .await;
        busy.store(false, Ordering::Relaxed);
        let streamed = streamed.into_inner().unwrap_or_default();
        if !streamed.is_empty() && !streamed.ends_with('\n') {
            println!();
        }
        crate::log::stdout_open(false);

        match result {
            Ok(reply) => {
                // Providers normally stream the final text. If a backend only
                // returned it in the completed message, print it now. Check the
                // suffix, not a substring: an earlier tool-call preamble may
                // legitimately contain the same words.
                if !reply.is_empty() && !streamed.trim_end().ends_with(reply.trim_end()) {
                    println!("{reply}");
                }
                if let Some(stats) = agent.last_stats() {
                    agent.record_turn_cost(stats);
                    if let Some(notice) = crate::cost::budget_notice(&cfg, "cli") {
                        crate::log::fresh_stderr_line();
                        eprintln!("{notice}");
                    }
                    if let Some(footer) =
                        status::cli_footer(stats, &agent.provider_label(), &cfg)
                    {
                        eprintln!("\n{footer}");
                    }
                }
                for (facts, usage) in agent.take_completed_distillations() {
                    let footer = status::memory_footer(
                        &agent.provider_label(),
                        &agent.active_model(),
                        &usage,
                    );
                    eprintln!("{}", status::distill_notice(facts, &footer));
                }
            }
            Err(e) if e == status::STOPPED => {
                if interactive {
                    eprintln!("[stopped]");
                    continue;
                }
                return Err(e);
            }
            Err(e) => {
                if interactive {
                    eprintln!("error: {e}");
                    continue;
                }
                return Err(e);
            }
        }
    }

    // EOF and /exit are the CLI's graceful shutdown. Match the service: mine
    // the remaining conversation for durable memory, but never send anything
    // anywhere — the notice stays on stderr.
    if let Some(result) = agent.distill_on_shutdown().await {
        match result {
            Ok((facts, usage)) => {
                let footer =
                    status::memory_footer(&agent.provider_label(), &agent.active_model(), &usage);
                eprintln!("{}", status::distill_notice(facts, &footer));
            }
            Err(e) => eprintln!("memory distill on shutdown failed: {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_not_a_command() {
        assert!(parse_command("hello").is_none());
        assert!(parse_command("  hello /world").is_none());
    }

    #[test]
    fn parses_commands_and_arguments() {
        assert!(matches!(parse_command("/exit"), Some(Ok(Command::Exit))));
        assert!(matches!(
            parse_command("/new forget"),
            Some(Ok(Command::New { forget: true }))
        ));
        assert!(matches!(
            parse_command("/model 2"),
            Some(Ok(Command::Model(Some(ref m)))) if m == "2"
        ));
        assert!(matches!(
            parse_command("/remember a durable fact"),
            Some(Ok(Command::Remember(ref t))) if t == "a durable fact"
        ));
        assert!(parse_command("/remember").is_some());
        assert!(matches!(
            parse_command("/unknown"),
            Some(Err(ref e)) if e.contains("unknown command")
        ));
    }

    #[test]
    fn parses_the_operational_commands() {
        assert!(matches!(parse_command("/status"), Some(Ok(Command::Status))));
        assert!(matches!(parse_command("/jobs"), Some(Ok(Command::Jobs))));
        assert!(matches!(parse_command("/mcp"), Some(Ok(Command::Mcp))));
        // /cost defaults to 7 days, takes a day count, and rejects nonsense
        // instead of silently reporting the default window.
        assert!(matches!(parse_command("/cost"), Some(Ok(Command::Cost(None)))));
        assert!(matches!(parse_command("/cost 30"), Some(Ok(Command::Cost(Some(30))))));
        assert!(matches!(
            parse_command("/cost yesterday"),
            Some(Err(ref e)) if e.contains("usage: /cost")
        ));
    }
}
