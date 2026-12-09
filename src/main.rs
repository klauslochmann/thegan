//! thegan — a local CLI agent with an optional Telegram interface.

mod agent;
mod cli;
mod commands;
mod config;
mod cost;
mod headless;
mod log;
mod memory;
mod status;
mod telegram;
mod tgmd;
mod tools;

use agent::Agent;
use config::Config;
use memory::Memory;
use tools::ToolRegistry;

/// Printed for `--help` and for an unrecognised argument. Unknown flags must
/// never fall through to the service: a stray `thegan --help` used to start a
/// second long-poll instance that fought the running one for updates.
const USAGE: &str = "\
thegan — a local CLI agent with an optional Telegram interface

USAGE:
    thegan                 Start the local CLI (default; Telegram stays off).
    thegan -p \"<prompt>\"    Run one turn headless, print the answer, exit.
    thegan --serve         Run the Telegram long-poll service.
    thegan --send \"<message>\"
    thegan --curate [--force]
    thegan --check
    thegan --help | --version

OPTIONS:
    -p, --print [text]     Headless: one turn, answer on stdout, then exit.
                           Without a text (or with '-') the prompt is read from
                           stdin, so `echo … | thegan -p` works. Nothing is
                           written to memory.
        --json             With --print: one JSON object per line on stdout
                           (`text` deltas, a `tool` line per call, then one
                           `result` or `error`) instead of the answer as prose.
        --tools <list>     Comma-separated tool names to offer; everything else
                           is left out and refused. A trailing '*' matches a
                           family (`mcp__*`). Overrides THEGAN_TOOLS.
        --no-tools <list>  Comma-separated tool names to leave out. Wins over
                           --tools. Overrides THEGAN_NO_TOOLS.
    --serve        Run the Telegram long-poll service (requires Telegram config).
    --send <text>  Send <text> to the running agent (local socket, no config).
    --curate       Fold the memory log into the curated profile (systemd timer).
    --force        With --curate: curate even when nothing is staged.
    --check        Validate the Telegram configuration; no network.
    -h, --help     Show this help and exit.
    -V, --version  Print the version and exit.

CONFIG:
    Environment variables. ~/.config/thegan/env is loaded when present
    (existing environment wins; THEGAN_ENV_FILE overrides the path).
    Template: contrib/env.example. Reference:
    https://thegan.klauslochmann.com/docs.html
";

/// The command line, parsed and validated in one place so `--help` and a typo
/// never depend on the loaded configuration.
#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    /// `None` means the local CLI, the default mode.
    mode: Option<String>,
    /// The `--send` text, or the `--print` prompt.
    text: Option<String>,
    force: bool,
    help: bool,
    version: bool,
    json: bool,
    tools_allow: Vec<String>,
    tools_deny: Vec<String>,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut out = Args::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => out.help = true,
            "-V" | "--version" => out.version = true,
            "--force" => out.force = true,
            "--json" => out.json = true,
            "-p" | "--print" => {
                set_mode(&mut out, "print")?;
                // The prompt is optional: without one it comes from stdin, and
                // `-` asks for stdin explicitly.
                if let Some(v) = args
                    .get(i + 1)
                    .filter(|v| !v.starts_with('-') || v.as_str() == "-")
                {
                    out.text = Some(v.clone());
                    i += 1;
                }
            }
            "--serve" | "--send" | "--curate" | "--check" => {
                let m = args[i].trim_start_matches('-').to_string();
                set_mode(&mut out, &m)?;
                if m == "send" {
                    i += 1;
                    let v = args
                        .get(i)
                        .filter(|v| !v.starts_with('-'))
                        .ok_or_else(|| "usage: thegan --send \"<text>\"".to_string())?;
                    out.text = Some(v.clone());
                }
            }
            "--tools" => {
                i += 1;
                out.tools_allow = list_arg(args.get(i), "--tools")?;
            }
            "--no-tools" => {
                i += 1;
                out.tools_deny = list_arg(args.get(i), "--no-tools")?;
            }
            other => {
                return Err(format!("unknown argument '{other}'\n\n{USAGE}"));
            }
        }
        i += 1;
    }

    if out.force && out.mode.as_deref() != Some("curate") {
        return Err(format!("--force is only valid with --curate\n\n{USAGE}"));
    }
    if out.json && out.mode.as_deref() != Some("print") {
        return Err(format!("--json is only valid with --print\n\n{USAGE}"));
    }
    // `--send`, `--curate` and `--check` never build an agent, so a tool
    // filter would be silently dead there.
    let filtered = !out.tools_allow.is_empty() || !out.tools_deny.is_empty();
    let run_mode = matches!(
        out.mode.as_deref(),
        None | Some("cli") | Some("serve") | Some("print")
    );
    if filtered && !run_mode {
        return Err(format!(
            "--tools/--no-tools need a run mode (cli, --serve, --print)\n\n{USAGE}"
        ));
    }
    Ok(out)
}

fn set_mode(out: &mut Args, mode: &str) -> Result<(), String> {
    if let Some(prev) = &out.mode {
        if prev != mode {
            return Err(format!(
                "conflicting modes --{prev} and --{mode}\n\n{USAGE}"
            ));
        }
    }
    out.mode = Some(mode.to_string());
    Ok(())
}

/// The value of a comma-separated list flag. An empty value is legal and means
/// "no filter", matching the environment variable.
fn list_arg(value: Option<&String>, flag: &str) -> Result<Vec<String>, String> {
    let value = value
        .filter(|v| !v.starts_with('-'))
        .ok_or_else(|| format!("usage: thegan {flag} \"read,grep\"\n\n{USAGE}"))?;
    Ok(value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect())
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        crate::error!("{e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    // Parse the whole command line before touching the environment: `--help`
    // and a typo must never depend on the service's configuration — and, above
    // all, must never silently start a second service instance. Every argument
    // is validated, so a stray flag after the mode cannot be ignored.
    let args = parse_args(&std::env::args().skip(1).collect::<Vec<_>>())?;
    if args.help {
        print!("{USAGE}");
        return Ok(());
    }
    if args.version {
        println!("thegan {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let mode = args.mode.clone().unwrap_or_else(|| "cli".to_string());

    // Manual CLI/service invocations share the env file the installer writes
    // for systemd. Existing shell/systemd variables win; --help/--version have
    // already returned above and stay independent of local configuration.
    match config::load_env_file() {
        Ok(Some(path)) => crate::debug!("environment: loaded {}", path.display()),
        Ok(None) => {}
        Err(e) => {
            // A service started by systemd already has its EnvironmentFile
            // values, and --send needs no config at all. Do not let a file
            // syntax our small parser does not know break those paths. An
            // explicitly selected file is always authoritative.
            let explicit = std::env::var_os("THEGAN_ENV_FILE").is_some_and(|v| !v.is_empty());
            let service_has_env = std::env::var_os("TELEGRAM_TOKEN").is_some();
            if explicit || !(mode == "send" || (service_has_env && mode != "cli")) {
                return Err(e);
            }
            crate::error!("env file ignored: {e}");
        }
    }

    match mode.as_str() {
        // The default: a local terminal session. No Telegram token or chat id
        // is read, and no Telegram connection is opened.
        "cli" => {
            let mut cfg = Config::from_env_cli()?;
            apply_tool_filter(&mut cfg, &args)?;
            let agent = prepare(&cfg)?;
            cli::run(agent, cfg).await?;
        }
        // One turn, then exit. Built for scripts: see src/headless.rs.
        "print" => {
            let mut cfg = Config::from_env_cli()?;
            apply_tool_filter(&mut cfg, &args)?;
            // A scripted run must not be able to change the assistant's
            // memory. The curated profile is still read and injected.
            cfg.memory.log_enabled = false;
            cfg.memory.distill_on_new = false;
            cfg.memory.distill_on_shutdown = false;
            let prompt = match args.text.clone() {
                Some(t) if t != "-" => t,
                _ => read_stdin_prompt()?,
            };
            let agent = prepare(&cfg)?;
            headless::run(agent, cfg, prompt, args.json).await?;
        }
        // The Telegram service is explicit now; a bare invocation never opens
        // a long-poll connection.
        "serve" => {
            let mut cfg = Config::from_env()?;
            apply_tool_filter(&mut cfg, &args)?;
            let agent = prepare(&cfg)?;
            telegram::serve(&cfg, agent).await?;
        }
        "send" => {
            let text = args.text.ok_or("usage: thegan --send \"<message>\"")?;
            telegram::send_to_running(&text).await?;
        }
        // Fold the log + staged proposals into a fresh core profile. Meant to
        // be run from a systemd timer; needs no Telegram connection for the
        // model call, but reports the result into the configured chat.
        "curate" => {
            let cfg = Config::from_env()?;
            let mem = Memory::new(cfg.memory.clone());
            if !args.force && !mem.needs_curation() {
                crate::info!("memory: no staged proposals; skipping curation");
                return Ok(());
            }
            let provider = agent::Provider::new(cfg.api, &cfg.api_key, &cfg.model);
            let (report, usage) = mem.curate(&provider).await?;
            crate::info!("memory: {report}");
            let footer = status::memory_footer(provider.label(), &cfg.model, &usage);
            let message = telegram::curate_notice(&report, &footer);
            telegram::send_message(&cfg, &message).await?;
        }
        "check" => {
            let cfg = Config::from_env()?;
            println!("configuration ok");
            println!("  provider: {}", cfg.api.label());
            println!("  model:    {}", cfg.model);
            println!("  models:   {}", cfg.models.join(", "));
            println!(
                "  chat:     {}",
                cfg.allowed_chat
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "any (THEGAN_ALLOW_ANY=1)".to_string())
            );
            println!(
                "  send:     {}",
                cfg.send_chat
                    .map(|c| format!(
                        "chat {c}, up to {} MB per file",
                        cfg.max_send_bytes / 1_048_576
                    ))
                    .unwrap_or_else(|| "off (no chat connected)".to_string())
            );
            println!("  memory:   {}", cfg.memory.dir.display());
            println!("  tools:    {}", tool_filter_summary(&cfg));
            println!("  context:  {}", context_summary(&cfg));
        }
        _ => unreachable!("mode validated while parsing"),
    }
    Ok(())
}

/// One line for `--check`: the model's window and the compaction trigger it
/// produced, or a plain statement that the window is unknown. The threshold is
/// the number that matters — it is what fires mid-run.
fn context_summary(cfg: &Config) -> String {
    match cfg.context_window {
        Some(window) => format!(
            "window {} tok, compacting at {} tok (reserve {})",
            window,
            cfg.compact_threshold,
            window.saturating_sub(cfg.compact_threshold)
        ),
        None => format!(
            "compacting at {} tok; window unknown (set THEGAN_CONTEXT_WINDOW to size it)",
            cfg.compact_threshold
        ),
    }
}

/// Overlay the command-line tool filter on the environment one. Both sources
/// end up in [`Config`], so the registry is built from exactly one place.
fn apply_tool_filter(cfg: &mut Config, args: &Args) -> Result<(), String> {
    if !args.tools_allow.is_empty() {
        cfg.tools_allow = args.tools_allow.clone();
    }
    if !args.tools_deny.is_empty() {
        cfg.tools_deny = args.tools_deny.clone();
    }
    // A typo would otherwise hide every tool and look like a model failure.
    let unknown = tools::unknown_tool_names(&cfg.tools_allow, &cfg.tools_deny);
    if !unknown.is_empty() {
        return Err(format!(
            "unknown tool name(s): {}\nknown: {}\n\n{USAGE}",
            unknown.join(", "),
            tools::BUILTIN_NAMES.join(", ")
        ));
    }
    Ok(())
}

/// One line for `--check`, so a deploy can see the filter that is in force.
fn tool_filter_summary(cfg: &Config) -> String {
    match (cfg.tools_allow.is_empty(), cfg.tools_deny.is_empty()) {
        (true, true) => "all".to_string(),
        (false, true) => format!("only {}", cfg.tools_allow.join(",")),
        (true, false) => format!("all except {}", cfg.tools_deny.join(",")),
        (false, false) => format!(
            "only {} except {}",
            cfg.tools_allow.join(","),
            cfg.tools_deny.join(",")
        ),
    }
}

/// The prompt for `--print` when no text was given: everything on stdin.
fn read_stdin_prompt() -> Result<String, String> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| format!("stdin: {e}"))?;
    let prompt = buf.trim().to_string();
    if prompt.is_empty() {
        return Err("empty prompt: pass one after --print, or on stdin".to_string());
    }
    Ok(prompt)
}

/// Rotate the memory log and build the agent. Shared by both interactive
/// channels; nothing here touches Telegram.
fn prepare(cfg: &Config) -> Result<Agent, String> {
    if let Err(e) = Memory::new(cfg.memory.clone()).maintain() {
        crate::error!("memory maintain: {e}");
    }
    let jobs_root = crate::tools::spawn::jobs_root(&cfg.memory.dir);
    // `send_file` only exists where a chat does: the Telegram service installs
    // the uploader, the CLI does not and therefore never advertises the tool.
    let registry = match cfg.send_chat {
        Some(_) => ToolRegistry::new(jobs_root)
            .with_sender(std::sync::Arc::new(telegram::TelegramSender::new(cfg))),
        None => ToolRegistry::new(jobs_root),
    }
    .with_filter(cfg.tools_allow.clone(), cfg.tools_deny.clone());
    // Refuse a filter that leaves nothing to call, before the run starts. A
    // wildcard that matches no tool (say `mcp__*` without MCP servers) would
    // otherwise look exactly like a model that refuses to work.
    if let Some(problem) = registry.filter_problem(cfg.memory.enabled.then_some("memory")) {
        return Err(problem);
    }
    Ok(Agent::new(cfg.clone(), registry))
}

#[cfg(test)]
mod tests {
    use super::{parse_args, tool_filter_summary, Args};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_arguments_is_the_local_cli() {
        let a = parse_args(&[]).unwrap();
        assert_eq!(a, Args::default());
        assert_eq!(a.mode, None);
    }

    #[test]
    fn print_takes_an_optional_prompt() {
        let a = parse_args(&args(&["-p", "say hi"])).unwrap();
        assert_eq!(a.mode.as_deref(), Some("print"));
        assert_eq!(a.text.as_deref(), Some("say hi"));

        // No prompt: it comes from stdin, and a following flag is not eaten.
        let a = parse_args(&args(&["--print", "--json"])).unwrap();
        assert_eq!(a.mode.as_deref(), Some("print"));
        assert_eq!(a.text, None);
        assert!(a.json);

        // An explicit '-' also means stdin.
        let a = parse_args(&args(&["-p", "-"])).unwrap();
        assert_eq!(a.text.as_deref(), Some("-"));
    }

    #[test]
    fn tool_lists_parse_and_override() {
        let a = parse_args(&args(&["-p", "x", "--tools", "read, grep ,bash"])).unwrap();
        assert_eq!(a.tools_allow, vec!["read", "grep", "bash"]);
        let a = parse_args(&args(&["-p", "x", "--no-tools", "write,edit"])).unwrap();
        assert_eq!(a.tools_deny, vec!["write", "edit"]);
        // An empty value means "no filter", like an unset variable.
        let a = parse_args(&args(&["-p", "x", "--tools", ""])).unwrap();
        assert!(a.tools_allow.is_empty());
    }

    #[test]
    fn flag_combinations_that_cannot_work_are_refused() {
        assert!(parse_args(&args(&["--json"])).is_err());
        assert!(parse_args(&args(&["--json", "--serve"])).is_err());
        assert!(parse_args(&args(&["--force"])).is_err());
        // A filter needs a mode that builds an agent. The local CLI is the
        // default and does build one, so a bare `--tools` is fine.
        assert!(parse_args(&args(&["--tools", "read", "--curate"])).is_err());
        assert!(parse_args(&args(&["--send", "hi", "--tools", "read"])).is_err());
        assert!(parse_args(&args(&["--tools", "read"])).is_ok());
        assert!(parse_args(&args(&["--tools"])).is_err());
        assert!(parse_args(&args(&["--print", "a", "--serve"])).is_err());
        assert!(parse_args(&args(&["--nonsense"])).is_err());
        // The same mode twice is not a conflict.
        assert!(parse_args(&args(&["-p", "a", "--print"])).is_ok());
    }

    #[test]
    fn check_summarises_the_filter() {
        let mut cfg = crate::config::Config {
            telegram_token: String::new(),
            api: crate::agent::Api::OpenRouter,
            api_key: "k".into(),
            model: "m".into(),
            models: Vec::new(),
            persist_model: false,
            allowed_chat: None,
            system_prompt: String::new(),
            language: "en".into(),
            max_turns: 1,
            context_window: None,
            compact_threshold: 1000,
            utility_model: String::new(),
            summary_interval: 15,
            summary_first: 10,
            upload_dir: std::env::temp_dir(),
            vision: false,
            max_upload_bytes: 1024,
            send_chat: None,
            max_send_bytes: 1024,
            boot_notice: false,
            job_notify: false,
            daily_budget: None,
            cost_max_lines: 10,
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
            memory: crate::config::MemoryConfig {
                enabled: false,
                log_enabled: false,
                dir: std::env::temp_dir(),
                core_max_bytes: 0,
                inject_bytes: 0,
                log_max_lines: 0,
                distill_on_new: false,
                distill_on_shutdown: false,
                curate_auto: true,
            },
        };
        assert_eq!(tool_filter_summary(&cfg), "all");
        cfg.tools_allow = vec!["read".into()];
        assert_eq!(tool_filter_summary(&cfg), "only read");
        cfg.tools_deny = vec!["write".into()];
        assert_eq!(tool_filter_summary(&cfg), "only read except write");
    }
}
