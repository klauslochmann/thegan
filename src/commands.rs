//! One command table for both surfaces.
//!
//! The Telegram poll loop and the local CLI used to parse slash commands with
//! their own hand-rolled `if`/`match` chains, which drifted apart: Telegram
//! accepted `/cost yesterday` as "7 days" and `/new xyz` as a plain `/new`,
//! the CLI rejected both, and only one of them knew `/help`. Everything a
//! channel needs to know about a command — its name, its usage line, how many
//! arguments it takes and whether it needs the agent lock or the memory log —
//! now lives here, so the two surfaces cannot disagree again.
//!
//! Parsing is deliberately strict: an argument a command does not understand
//! is an error, not a silent fallback. That matters most for `/new`, which
//! clears the conversation.

use std::sync::Mutex;

use crate::cli::Command;

/// The bot's own `@username`, learned from `getMe` when the Telegram service
/// starts. Used to ignore commands addressed to another bot in a group; until
/// it is known, every `@suffix` is accepted.
static BOT_USERNAME: Mutex<Option<String>> = Mutex::new(None);

/// Remember the bot's username (called once by the Telegram service).
pub fn set_bot_username(name: &str) {
    let name = name.trim().trim_start_matches('@');
    if name.is_empty() {
        return;
    }
    if let Ok(mut slot) = BOT_USERNAME.lock() {
        *slot = Some(name.to_string());
    }
}

fn bot_username() -> Option<String> {
    match BOT_USERNAME.lock() {
        Ok(s) => s.clone(),
        Err(e) => {
            crate::error!("bot username lock poisoned, ignoring the @-mention guard: {e}");
            None
        }
    }
}

/// The channels a command is available on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Telegram,
    Cli,
}

/// What a command needs from the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Needs {
    /// Takes the agent lock for a moment (a report or a memory edit).
    pub agent: bool,
    /// Runs a model call and can take a while (`/compact`, `/jobs`).
    pub blocking: bool,
    /// Reads or writes the memory log — unavailable with `THEGAN_MEMORY=off`
    /// or `core`.
    pub memory: bool,
    /// The Telegram service answers `/stop` from the poll loop itself.
    pub telegram_only: bool,
}

impl Needs {
    const fn new(agent: bool, blocking: bool, memory: bool, telegram_only: bool) -> Self {
        Self {
            agent,
            blocking,
            memory,
            telegram_only,
        }
    }
    /// A read-only report: needs the lock, changes nothing.
    const REPORT: Self = Self::new(true, false, false, false);
    /// A memory edit: needs the lock and an enabled memory.
    const MEMORY: Self = Self::new(true, false, true, false);
}

/// One row of the table. `usage` is the exact line a wrong invocation gets, so
/// the error message and `/help` can never drift apart.
pub struct Spec {
    pub name: &'static str,
    /// Argument pattern as shown to the user, e.g. `[days]`.
    pub args: &'static str,
    pub help: &'static str,
    pub needs: Needs,
    /// Which channels offer it. The CLI has `/exit` and no `/stop`; Telegram
    /// has `/stop` and no `/exit`.
    pub surfaces: &'static [Surface],
}

impl Spec {
    /// `usage: /cost [days]` — the one line every channel prints.
    pub fn usage(&self) -> String {
        if self.args.is_empty() {
            format!("usage: /{}", self.name)
        } else {
            format!("usage: /{} {}", self.name, self.args)
        }
    }

    fn on(&self, surface: Surface) -> bool {
        self.surfaces.contains(&surface)
    }
}

/// The table. Order is the order `/help` and the Telegram menu show.
pub const SPECS: &[Spec] = &[
    Spec {
        name: "stop",
        args: "",
        help: "Cancel the running turn immediately, even mid-turn.",
        needs: Needs::new(false, false, false, true),
        surfaces: &[Surface::Telegram],
    },
    Spec {
        name: "new",
        args: "[forget]",
        help: "Start a fresh session; durable facts are distilled first. \
               forget skips that. Neither form changes existing memory.",
        needs: Needs::new(true, false, false, false),
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "compact",
        args: "",
        help: "Compress the conversation history into a summary now.",
        needs: Needs::new(true, true, false, false),
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "model",
        args: "[n|id]",
        help: "List the models in THEGAN_MODELS and switch between them. Telegram \
               remembers the choice, the CLI keeps it for this session.",
        needs: Needs::REPORT,
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "memory",
        args: "",
        help: "Show the curated profile and log statistics.",
        needs: Needs::REPORT,
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "cost",
        args: "[days]",
        help: "What the last N days (default 7) of model calls cost, per day and by source \
               (turn, compact, distill, curate, summary, jobs).",
        needs: Needs::REPORT,
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "status",
        args: "",
        help: "Uptime, active model, the last turn and today's spend.",
        needs: Needs::REPORT,
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "jobs",
        args: "[all]",
        help: "List running background jobs (newest first); all adds the finished ones.",
        needs: Needs::new(true, true, false, false),
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "mcp",
        args: "",
        help: "One line per configured MCP server: transport, tools and connection state.",
        needs: Needs::REPORT,
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "remember",
        args: "<text>",
        help: "Append a durable fact to the memory log.",
        needs: Needs::MEMORY,
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "forget",
        args: "<id|text>",
        help: "Remove matching memory entries.",
        needs: Needs::MEMORY,
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "promote",
        args: "<id>",
        help: "Stage a memory entry for the curated profile.",
        needs: Needs::MEMORY,
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "approve",
        args: "",
        help: "Apply the candidate profile (used with THEGAN_CURATE_AUTO=0).",
        needs: Needs::MEMORY,
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "reject",
        args: "",
        help: "Discard the candidate profile.",
        needs: Needs::MEMORY,
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "help",
        args: "",
        help: "Show this help.",
        needs: Needs::new(false, false, false, false),
        surfaces: &[Surface::Telegram, Surface::Cli],
    },
    Spec {
        name: "exit",
        args: "",
        help: "Leave the CLI.",
        needs: Needs::new(false, false, false, false),
        surfaces: &[Surface::Cli],
    },
];

/// The table row a parsed command belongs to, so a channel can read its policy
/// (does it need the agent? is it blocking?) without matching on the command.
pub fn spec_of(command: &Command) -> Option<&'static Spec> {
    let name = match command {
        Command::Stop => "stop",
        Command::New { .. } => "new",
        Command::Compact => "compact",
        Command::Model(_) => "model",
        Command::Memory => "memory",
        Command::Cost(_) => "cost",
        Command::Status => "status",
        Command::Jobs { .. } => "jobs",
        Command::Mcp => "mcp",
        Command::Remember(_) => "remember",
        Command::Forget(_) => "forget",
        Command::Promote(_) => "promote",
        Command::Approve => "approve",
        Command::Reject => "reject",
        Command::Help => "help",
        Command::Exit => "exit",
    };
    spec(name)
}

/// Hidden aliases: accepted for muscle memory, deliberately not listed in
/// `/help` (which is generated from the table).
fn alias(name: &str) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("quit") {
        Some("exit")
    } else if name.eq_ignore_ascii_case("start") {
        // Telegram clients send /start from their start button. It is the
        // friendliest possible entry point, so answer with the command list.
        Some("help")
    } else {
        None
    }
}

/// The table row for `name`, case-insensitively, aliases included.
pub fn spec(name: &str) -> Option<&'static Spec> {
    let name = alias(name).unwrap_or(name);
    SPECS.iter().find(|s| s.name.eq_ignore_ascii_case(name))
}

/// Commands offered on `surface`, in table order.
pub fn specs_on(surface: Surface) -> Vec<&'static Spec> {
    SPECS.iter().filter(|s| s.on(surface)).collect()
}

/// True when `name` is a command this surface knows. Used to decide whether a
/// slash command is answered here or handed to the model.
pub fn known_on(name: &str, surface: Surface) -> bool {
    spec(name).is_some_and(|s| s.on(surface))
}

/// Whether a slash word looks like a command rather than a path or a filename.
fn is_command_word(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Split a `token@botname` command word into `(name, Some(botname))`.
pub fn command_token(text: &str) -> Option<(&str, Option<&str>)> {
    let token = text.split_whitespace().next()?;
    let rest = token.strip_prefix('/')?;
    match rest.split_once('@') {
        Some((name, bot)) => Some((name, Some(bot))),
        None => Some((rest, None)),
    }
}

/// Parse one line for `surface`. `None` means "ordinary prompt text". `Some(Err)`
/// carries the exact reply for a malformed or unavailable command.
pub fn parse(line: &str, surface: Surface) -> Option<Result<Command, String>> {
    let line = line.trim();
    let (name, bot) = command_token(line)?;
    let arg = arg_of(line);
    // A command addressed to another bot is not ours: in a group, several bots
    // see the same update, and only one of them is meant.
    if let (Some(bot), Some(own)) = (bot, bot_username().as_deref()) {
        if !bot.eq_ignore_ascii_case(own) {
            return None;
        }
    }
    let Some(spec) = spec(name) else {
        // A command-shaped word (letters, digits, `_`, `-`) that is not in the
        // table is almost always a typo, and answering it beats asking the
        // model what `/stats` might have meant. A path-like word (`/tmp/foo`,
        // `/home/x`) stays ordinary text.
        // … and only without an `@bot` suffix: with one, the post may be aimed
        // at a different bot, and guessing would answer a stranger's command.
        return (bot.is_none() && is_command_word(name))
            .then(|| Err(format!("unknown command '/{name}' (try /help)")));
    };
    if !known_on(spec.name, surface) {
        return Some(Err(format!(
            "/{} is not available here ({} only).",
            spec.name,
            if spec.surfaces == [Surface::Telegram] {
                "Telegram"
            } else {
                "the local CLI"
            }
        )));
    }
    match parse_command(spec, &arg) {
        Ok(cmd) => Some(Ok(cmd)),
        Err(e) => Some(Err(e)),
    }
}

/// Everything after the command word, trimmed. `splitn` on the first space
/// keeps the argument text intact (a fact with several words stays one fact).
fn arg_of(line: &str) -> String {
    match line.split_once(char::is_whitespace) {
        Some((_, rest)) => rest.trim().to_string(),
        None => String::new(),
    }
}

/// The argument rules, one arm per command shape. `spec` is already known.
fn parse_command(spec: &Spec, arg: &str) -> Result<Command, String> {
    let usage = || spec.usage();
    match spec.name {
        "stop" => no_arg(spec, arg).map(|()| Command::Stop),
        "new" => match arg {
            "" => Ok(Command::New { forget: false }),
            "forget" => Ok(Command::New { forget: true }),
            other => Err(format!("{} (got {other:?})", usage())),
        },
        "compact" => no_arg(spec, arg).map(|()| Command::Compact),
        "model" => Ok(Command::Model((!arg.is_empty()).then(|| arg.to_string()))),
        "memory" => no_arg(spec, arg).map(|()| Command::Memory),
        "cost" => match arg {
            "" => Ok(Command::Cost(None)),
            other => match other.parse::<u64>() {
                Ok(n) if n >= 1 => Ok(Command::Cost(Some(n))),
                Ok(n) => Err(format!("{} (got {n}: days start at 1)", usage())),
                Err(_) => Err(format!("{} (got {other:?})", usage())),
            },
        },
        "status" => no_arg(spec, arg).map(|()| Command::Status),
        "jobs" => match arg {
            "" => Ok(Command::Jobs { all: false }),
            "all" => Ok(Command::Jobs { all: true }),
            other => Err(format!("{} (got {other:?})", usage())),
        },
        "mcp" => no_arg(spec, arg).map(|()| Command::Mcp),
        "remember" => required(spec, arg).map(Command::Remember),
        "forget" => required(spec, arg).map(Command::Forget),
        "promote" => required(spec, arg).map(Command::Promote),
        "approve" => no_arg(spec, arg).map(|()| Command::Approve),
        "reject" => no_arg(spec, arg).map(|()| Command::Reject),
        "help" => no_arg(spec, arg).map(|()| Command::Help),
        "exit" | "quit" => no_arg(spec, arg).map(|()| Command::Exit),
        other => Err(format!("unknown command '/{other}' (try /help)")),
    }
}

fn no_arg(spec: &Spec, arg: &str) -> Result<(), String> {
    if arg.is_empty() {
        Ok(())
    } else {
        Err(format!("{} (got {arg:?})", spec.usage()))
    }
}

fn required(spec: &Spec, arg: &str) -> Result<String, String> {
    if arg.is_empty() {
        Err(spec.usage())
    } else {
        Ok(arg.to_string())
    }
}

/// The help text for `surface`, generated from the table so it cannot drift
/// from the parser.
pub fn help(surface: Surface) -> String {
    let mut out = String::from("Commands:\n");
    for spec in specs_on(surface) {
        let head = if spec.args.is_empty() {
            format!("/{}", spec.name)
        } else {
            format!("/{} {}", spec.name, spec.args)
        };
        out.push_str(&format!("  {head:<17} {}\n", spec.help));
    }
    match surface {
        Surface::Telegram => out.push_str(
            "\nAnything else is a prompt for the model. Unknown command-like /words \
             are rejected; path-like /text stays a prompt.\n",
        ),
        Surface::Cli => out.push_str(
            "\nAnything else is a prompt for the model; unknown command-like /words \
             are rejected.\n\
             Ctrl-C stops a running turn; at the prompt it exits immediately \
             (no shutdown distillation).\n",
        ),
    }
    out
}

/// The commands the Telegram menu should advertise, longest name first so
/// Telegram's own ordering is stable.
pub fn telegram_menu() -> Vec<(&'static str, &'static str)> {
    let mut out: Vec<(&'static str, &'static str)> = specs_on(Surface::Telegram)
        .into_iter()
        .map(|s| (s.name, s.help))
        .collect();
    out.sort_by_key(|(name, _)| *name);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tg(line: &str) -> Option<Result<Command, String>> {
        parse(line, Surface::Telegram)
    }

    fn cli(line: &str) -> Option<Result<Command, String>> {
        parse(line, Surface::Cli)
    }

    #[test]
    fn plain_text_is_not_a_command() {
        assert!(tg("hello").is_none());
        assert!(tg("  hello /world").is_none());
        // A path-like slash word stays text: `/tmp/foo` is not a typo.
        assert!(tg("/tmp/foo").is_none());
        assert!(tg("/home/lochmann/notes.txt").is_none());
        assert!(cli("/tmp/foo").is_none());
    }

    /// A command-shaped typo is answered instead of being handed to the model.
    #[test]
    fn a_typo_close_to_a_command_is_reported() {
        assert!(matches!(tg("/stats"), Some(Err(ref e)) if e.contains("unknown command")));
        assert!(matches!(cli("/remeber x"), Some(Err(ref e)) if e.contains("unknown command")));
        // With an `@bot` suffix the post may belong to another bot; leave it.
        assert!(tg("/stats@otherbot").is_none());
    }

    #[test]
    fn command_tokens_tolerate_a_bot_suffix() {
        assert!(matches!(
            tg("/status@Thegan161161bot"),
            Some(Ok(Command::Status))
        ));
        assert!(matches!(tg("/STATUS"), Some(Ok(Command::Status))));
        assert_eq!(command_token("/jobs@x all"), Some(("jobs", Some("x"))));
    }

    #[test]
    fn arguments_are_validated_instead_of_silently_ignored() {
        // A stray word must never be ignored — least of all on /new.
        assert!(matches!(tg("/new xyz"), Some(Err(ref e)) if e.contains("usage: /new")));
        assert!(matches!(tg("/cost abc"), Some(Err(ref e)) if e.contains("usage: /cost")));
        assert!(matches!(tg("/jobs abc"), Some(Err(ref e)) if e.contains("usage: /jobs")));
        assert!(matches!(tg("/approve xyz"), Some(Err(ref e)) if e.contains("usage: /approve")));
        assert!(matches!(tg("/status now"), Some(Err(ref e)) if e.contains("usage: /status")));
        assert!(matches!(tg("/compact please"), Some(Err(ref e)) if e.contains("usage: /compact")));
        assert!(matches!(tg("/stop it"), Some(Err(ref e)) if e.contains("usage: /stop")));
        // Valid forms still parse.
        assert!(matches!(
            tg("/new forget"),
            Some(Ok(Command::New { forget: true }))
        ));
        assert!(matches!(tg("/cost 30"), Some(Ok(Command::Cost(Some(30))))));
        assert!(matches!(tg("/cost"), Some(Ok(Command::Cost(None)))));
        assert!(matches!(
            tg("/jobs all"),
            Some(Ok(Command::Jobs { all: true }))
        ));
    }

    #[test]
    fn a_slash_command_takes_its_arguments_verbatim() {
        assert!(matches!(
            tg("/remember  a   durable   fact "),
            Some(Ok(Command::Remember(ref t))) if t == "a   durable   fact"
        ));
        assert!(matches!(tg("/remember"), Some(Err(ref e)) if e == "usage: /remember <text>"));
    }

    #[test]
    fn each_surface_offers_its_own_commands() {
        assert!(matches!(tg("/stop"), Some(Ok(Command::Stop))));
        assert!(matches!(cli("/stop"), Some(Err(ref e)) if e.contains("not available here")));
        // A known command of the other surface is a clear error, not a prompt
        // that would cost a model call.
        assert!(matches!(tg("/quit"), Some(Err(ref e)) if e.contains("not available here")));
        assert!(matches!(cli("/exit"), Some(Ok(Command::Exit))));
        assert!(matches!(cli("/quit"), Some(Ok(Command::Exit))));
        assert!(matches!(tg("/exit"), Some(Err(ref e)) if e.contains("not available here")));
        assert!(matches!(tg("/help"), Some(Ok(Command::Help))));
        // Telegram's start button lands on the command list.
        assert!(matches!(tg("/start"), Some(Ok(Command::Help))));
        assert!(matches!(cli("/start"), Some(Ok(Command::Help))));
    }

    #[test]
    fn help_lists_exactly_the_commands_of_that_surface() {
        let t = help(Surface::Telegram);
        assert!(t.contains("/stop"));
        assert!(t.contains("/jobs [all]"));
        assert!(!t.contains("/exit"));
        let c = help(Surface::Cli);
        assert!(c.contains("/exit"));
        assert!(!c.contains("/stop "));
        // Every table row is documented, and no usage line is missing.
        for spec in SPECS {
            assert!(
                help(Surface::Cli).contains(spec.name) || !spec.on(Surface::Cli),
                "missing {} in the CLI help",
                spec.name
            );
            assert!(!spec.usage().is_empty());
        }
    }

    #[test]
    fn telegram_menu_matches_the_telegram_surface() {
        let menu = telegram_menu();
        let names: Vec<&str> = menu.iter().map(|(n, _)| *n).collect();
        assert!(names.contains(&"stop"));
        assert!(!names.contains(&"exit"));
        assert_eq!(names.len(), specs_on(Surface::Telegram).len());
        // Every advertised command is parseable and has a description.
        for (name, help) in menu {
            assert!(!help.is_empty(), "{name} has no description");
            assert!(known_on(name, Surface::Telegram));
            assert!(!help.contains('`'), "{name} leaks Markdown: {help}");
        }
    }
}
