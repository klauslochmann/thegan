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

/// One command of the slash-command surface, as parsed by
/// [`crate::commands`]. Both channels share the enum (and the parser); the CLI
/// additionally knows `/exit`, which the Telegram service has no use for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Exit,
    New {
        forget: bool,
    },
    Compact,
    Model(Option<String>),
    Memory,
    Cost(Option<u64>),
    Status,
    Jobs {
        all: bool,
    },
    Mcp,
    Remember(String),
    Forget(String),
    Promote(String),
    Approve,
    Reject,
    Help,
    /// Telegram only: cancel the running turn. The CLI stops a turn with
    /// Ctrl-C, so this never comes out of the CLI parser.
    Stop,
}

/// Parse a slash command for the CLI. `None` means ordinary prompt text.
fn parse_command(line: &str) -> Option<Result<Command, String>> {
    crate::commands::parse(line, crate::commands::Surface::Cli)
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
                Command::Stop => continue,
                Command::Help => print!("{}", crate::commands::help(crate::commands::Surface::Cli)),
                Command::New { forget } => {
                    let (dropped, done) = agent.reset(!forget);
                    // The message says what actually happened: a distillation
                    // only starts when memory is on and there was a history.
                    println!("{dropped} message(s) dropped.");
                    match done {
                        Some(done) => {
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
                        None if forget => {}
                        None => eprintln!("nothing distilled (memory off or history empty)"),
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
                    // The CLI keeps its choice for this session only: the
                    // persisted file belongs to the Telegram service.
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
                Command::Jobs { all } => println!("{}", agent.jobs_report(all).await),
                Command::Mcp => println!("{}", agent.mcp_report()),
                Command::Remember(_) if agent.memory_log_off() => {
                    let msg = "the memory log is disabled (THEGAN_MEMORY=core)";
                    if interactive {
                        eprintln!("{msg}");
                        continue;
                    }
                    return Err(msg.into());
                }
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
                Command::Forget(_) if agent.memory_log_off() => {
                    let msg = "the memory log is disabled (THEGAN_MEMORY=core)";
                    if interactive {
                        eprintln!("{msg}");
                        continue;
                    }
                    return Err(msg.into());
                }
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
                Command::Promote(_) if agent.memory_log_off() => {
                    let msg = "the memory log is disabled (THEGAN_MEMORY=core)";
                    if interactive {
                        eprintln!("{msg}");
                        continue;
                    }
                    return Err(msg.into());
                }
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
                    if let Some(footer) = status::cli_footer(stats, &agent.provider_label(), &cfg) {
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
        assert!(matches!(parse_command("/quit"), Some(Ok(Command::Exit))));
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
        // A command-shaped typo is reported; a path-like slash word stays text.
        assert!(
            matches!(parse_command("/unknown"), Some(Err(ref e)) if e.contains("unknown command"))
        );
        assert!(parse_command("/tmp/notes.txt").is_none());
    }

    #[test]
    fn parses_the_operational_commands() {
        assert!(matches!(
            parse_command("/status"),
            Some(Ok(Command::Status))
        ));
        assert!(matches!(
            parse_command("/jobs"),
            Some(Ok(Command::Jobs { all: false }))
        ));
        // `/jobs all` is the history variant; nonsense is rejected instead of
        // silently falling back to the default.
        assert!(matches!(
            parse_command("/jobs all"),
            Some(Ok(Command::Jobs { all: true }))
        ));
        assert!(matches!(
            parse_command("/jobs yesterday"),
            Some(Err(ref e)) if e.contains("usage: /jobs")
        ));
        assert!(matches!(parse_command("/mcp"), Some(Ok(Command::Mcp))));
        // /cost defaults to 7 days, takes a day count, and rejects nonsense
        // instead of silently reporting the default window.
        assert!(matches!(
            parse_command("/cost"),
            Some(Ok(Command::Cost(None)))
        ));
        assert!(matches!(
            parse_command("/cost 30"),
            Some(Ok(Command::Cost(Some(30))))
        ));
        assert!(matches!(
            parse_command("/cost yesterday"),
            Some(Err(ref e)) if e.contains("usage: /cost")
        ));
        assert!(matches!(
            parse_command("/cost 0"),
            Some(Err(ref e)) if e.contains("usage: /cost")
        ));
        // The CLI has no /stop — that is Telegram's.
        assert!(matches!(
            parse_command("/stop"),
            Some(Err(ref e)) if e.contains("not available here")
        ));
    }

    /// The CLI help and the shared table must not drift: every command the
    /// parser accepts shows up in `/help`.
    #[test]
    fn help_covers_every_command() {
        let help = crate::commands::help(crate::commands::Surface::Cli);
        for name in [
            "/new",
            "/compact",
            "/model",
            "/memory",
            "/cost",
            "/status",
            "/jobs",
            "/mcp",
            "/remember",
            "/forget",
            "/promote",
            "/approve",
            "/reject",
            "/help",
            "/exit",
        ] {
            assert!(help.contains(name), "{name} missing from /help:\n{help}");
        }
    }
}
