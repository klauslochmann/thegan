# Thegan

Your own AI agent on a Raspberry Pi, controlled through a local CLI or Telegram.

![Thegan running on a Raspberry Pi: a Telegram question about the system state, three shell tool calls and a cost footer](https://raw.githubusercontent.com/klauslochmann/thegan/main/site/assets/demo.gif)

*Reconstructed from a real end-to-end run on a Raspberry Pi (armv7,
2.2 MB static binary, 4.0 s, $0.001257); the terminal presentation is
rendered, not a phone recording.*

Thegan is a self-hosted agent for people who want an assistant that can
inspect files, logs and services on their own machine — without Docker, a web
dashboard or a large runtime. It is, in effect, a Rust reimplementation of the
[Pi agent](https://github.com/earendil-works/pi): the same turn loop, the same
tool set and the same system-prompt structure, ported to Rust. It is a single
static binary that runs outbound-only through Telegram long polling. It builds
for Linux (ARMv7, arm64, x86_64), macOS and Windows.

- **2.2 MB** static ARMv7 binary
- **About 2 MB RAM** at idle on a Raspberry Pi 3
- **No Docker, runtime or database**
- **No inbound ports** or port forwarding
- In effect a **Rust reimplementation of the Pi agent** — same tools, prompt structure and loop
- Bring your own **OpenAI, Anthropic, Google or OpenRouter** model
- **MIT / Apache-2.0** licensed

## Install

```sh
curl -fsSL https://thegan.klauslochmann.com/install.sh | sh
```

On Windows (PowerShell):

```powershell
irm https://thegan.klauslochmann.com/install.ps1 | iex
```

For the Telegram service, create a bot with [@BotFather](https://t.me/BotFather),
configure your bot token, model-provider key and chat ID, and run
`thegan --serve`. Your chat ID: message
[@userinfobot](https://t.me/userinfobot) in Telegram — it replies with your
numeric id. On Linux the installer also places the systemd user unit and an
`env.example` template (never overwriting existing files):

```sh
systemctl --user daemon-reload
loginctl enable-linger $USER
systemctl --user enable --now thegan
```

The complete setup is documented in the [installation guide](https://thegan.klauslochmann.com/docs.html).

## What can it do?

From Telegram, you can ask Thegan to:

- diagnose a failed backup or systemd service from its logs;
- inspect disk space, processes and configuration files;
- summarize a PDF, photo, voice note or other uploaded file;
- search the web and report the relevant sources;
- run recurring checks through ordinary systemd timers; and
- make changes only after asking for confirmation.

Thegan keeps its memory in two plain files, shows a live status in Telegram
while a turn runs, responds to `/stop` and reports the actual model cost at
the end of every turn. A local CLI is available with the same tools and
memory, without Telegram.

[Documentation](https://thegan.klauslochmann.com/docs.html) · [Releases](https://github.com/klauslochmann/thegan/releases) · [Website](https://thegan.klauslochmann.com/)

## Why Thegan?

Most AI agents are built as broad platforms with many dependencies. Thegan is
intentionally narrower: Telegram is the interface, Linux and systemd provide
the runtime, and plain files provide memory. That makes it small enough for a
Raspberry Pi, straightforward to audit and useful as a private server
assistant.

Its name is Old High German for a retainer or sworn servant — a small, loyal
helper.

## Design goals

- **100% Rust, deliberately few dependencies.** `tokio`, `reqwest`, `serde`,
  `serde_json` — and, for the `grep` tool only, ripgrep's own engine (`ignore`,
  `grep-searcher`, `grep-regex`, `grep-matcher`, `globset`), so `.gitignore`,
  `--glob` and context lines work without an `rg` installed anywhere. No
  framework, no SDK.
- **In effect a Rust reimplementation of the Pi agent.** The turn loop, the
  tool set and the system-prompt structure are the Pi agent's, ported to Rust:
  one turn loop, a hard
  `max_turns` cap, and a model that batches independent tool calls gets them
  executed at the same time — file mutations stay ordered by call.
- **Telegram or a local CLI.** `thegan --serve` runs the Telegram interface:
  `getUpdates` long-polling plus `sendMessage`, hand-rolled against the Bot
  API. It also **receives files**: photos, documents, voice/audio, video and
  stickers are downloaded via `getFile` and saved under `THEGAN_UPLOAD_DIR`.
  Images are inlined into the turn as vision content (disable with
  `THEGAN_VISION=off`) and every attachment's saved path is named in the
  prompt, so a text-only model can still open it with its own tools. If the
  model rejects image input, the turn is retried once without the images.
  A bare `thegan` starts the local CLI instead: stdin/stdout, no bot token, no
  chat ID, no Telegram connection.
- **No tool permission layer, but a tool filter.** Every tool is enabled unless
  `THEGAN_TOOLS`/`--tools` narrows the set (`THEGAN_NO_TOOLS`/`--no-tools`
  removes; a trailing `*` matches a family) — and a filter that would leave no
  tool at all is refused before the run, instead of looking like a model that
  refuses to work. Only the chat
  in `THEGAN_CHAT` may talk to the Telegram bot (service startup fails if it is
  missing or malformed; `THEGAN_ALLOW_ANY=1` opts out). Stale Telegram messages
  (`THEGAN_MAX_AGE`) are dropped. The local CLI is available to whoever can run
  the binary. Run it in a place you trust; do not expose it.
- **Capped tool output.** Tool results are trimmed to ~2000 lines / 50 KB and
  `bash` is killed after `THEGAN_BASH_TIMEOUT` seconds (the whole process
  group, so nothing is orphaned), and a turn is force-stopped after
  `THEGAN_TURN_TIMEOUT`, so one huge command cannot blow up the context or
  wedge the agent.
- **Long jobs outlive the turn (Unix only).** The `spawn` tool starts a command
  in its own session, logs it under `<memory dir>/jobs/<name>/` (with pid,
  process identity and exit code) and returns at once; later turns poll it with
  `spawn action=list`, read the log, or `spawn action=stop`. At most 8 jobs run
  at a time. Use it for builds, benchmarks and downloads instead of detaching
  inside `bash`. When a job stops running — exit code, or no exit code at all
  because it was killed — the service posts one short notice per batch into
  the chat, so a finished build or a crashed download does not wait for the
  next poll (`THEGAN_JOB_NOTIFY=off` mutes it; jobs that ended before the
  service started are never replayed). Delivery is at-least-once: the job is
  marked as reported only after the notice is queued, so a crash in between
  can repeat a notice but cannot lose one. A job whose wrapper exited while
  background children are still alive is reported with that caveat. On macOS
  jobs run, but leftover session members cannot be detected; on Windows
  `spawn` is unavailable. `contrib/thegan.service` uses `KillMode=process`, so
  jobs survive a service restart; a plain `systemctl stop` therefore leaves
  them running — stop them with `spawn action=stop`. The installer never
  overwrites an existing unit, so on a host installed before this change add
  `KillMode=process` to `~/.config/systemd/user/thegan.service` manually and
  run `systemctl --user daemon-reload`.
- **Files go both ways.** `send_file` uploads a local file or image into the
  chat as a document or a photo, so "send me that log" ends with a file you can
  open, not a path. It is available exactly where a chat is: the Telegram
  service offers it, the local CLI does not.
- **Web access.** `web_fetch` downloads any http(s) URL and returns its
  readable text (HTML stripped of tags and scripts). `web_search` tries a
  configurable ordered list of backends (`THEGAN_SEARCH_BACKENDS`, default
  `tavily,google,searxng,duckduckgo,wikipedia`) and returns the first that has results:
  **Tavily** (with `TAVILY_API_KEY`), **Google Programmable Search** (with
  `GOOGLE_SEARCH_API_KEY` and `GOOGLE_SEARCH_CX`), a self-hosted **SearxNG**
  (`THEGAN_SEARCH_URL`), the **DuckDuckGo Instant Answer API** and
  **Wikipedia**. Unconfigured backends are skipped, so it works with no key at
  all (via the two keyless APIs) and searches properly once you add Tavily,
  Google or a SearxNG. See [Web search](#web-search).
- **MCP servers (optional).** Point `THEGAN_MCP_SERVERS` at external
  [Model Context Protocol](https://modelcontextprotocol.io) servers and every
  tool they expose turns into a normal tool named `mcp__<server>__<tool>`.
  Both the current (2026-07-28, stateless) and the older streamable-HTTP/stdio
  handshake revisions are spoken, so existing servers work too. Nothing is
  started or contacted unless a server is configured. See [MCP](#mcp).
- **Small, file-based memory.** A curated profile (`core.md`) is injected every
  turn; each turn's conversation is distilled into an append-only, searchable
  log (`log.jsonl`) on compaction, `/new` and shutdown. Plain files, no
  database. See [docs/memory-design.md](docs/memory-design.md).
- **No sub-agents.**
- **Background work via systemd, long jobs via `spawn`.** There is no built-in
  scheduler for arbitrary jobs; timers or cron can pipe a prompt into the local
  CLI, and the `spawn` tool covers work that must outlive a single turn. The one
  exception is memory curation, which the running service performs itself (see
  [Memory](#memory)).
- **Live status, then the finished reply.** While a turn runs, the Telegram
  placeholder shows a live status line: after `THEGAN_SUMMARY_FIRST` seconds
  (default 10), then every `THEGAN_SUMMARY_INTERVAL` seconds (default 15) a
  cheap utility model (`THEGAN_UTILITY_MODEL`, default
  `google/gemma-4-26b-a4b-it`; empty = raw `⚙ bash …` labels) summarises the
  tool calls since the last tick in plain language, in `THEGAN_LANGUAGE` (the
  OS locale when unset, English as the last resort). A "typing…" indicator is
  refreshed for as long as the turn runs. The finished answer then replaces
  the placeholder in one edit, converted from Markdown to Telegram HTML (bold,
  italic, code, links, lists, quotes; tables become monospace blocks; plain
  text if Telegram rejects it). Provider responses are consumed as streams and
  end at the server's `[DONE]` marker — never by waiting for the connection to
  close, which some upstreams keep open.
- **Status footer.** Every finished turn ends with a plain-text status block,
  no emoji: provider and model on the first line, then host, a context-fill
  bar (`[####------]`), used/budget tokens, duration, model calls and the
  turn's cost in USD — from the provider's usage report (OpenRouter returns a
  cost directly; the others need `THEGAN_PRICE_IN`/`THEGAN_PRICE_OUT`), not
  guessed. The cost field is never dropped and never faked: a call that used
  no tokens shows `n/a`, a call whose cost the provider did not report shows
  `unknown`, and a reported figure is shown as-is (a reported zero as
  `$0.0000`). A
  turn's figure folds in its utility-model (status-line) calls; a distillation
  triggered by automatic compaction is billed once, in its own
  "Memory distilling finished" notice. Disable the whole block with
  `THEGAN_STATUS=off`.
- **One turn at a time, but never blocked.** A model turn runs in its own task,
  so the poll loop keeps answering: commands — above all `/stop` — take effect
  immediately even while a turn is in flight or the model stream stalls. Extra
  messages are **queued** (not rejected). A turn that stops making progress is
  force-stopped after `THEGAN_TURN_TIMEOUT`. The model client has
  connect/read deadlines, a per-chunk stall timeout and one retry, so a hung
  provider can never wedge the bot.
- **System prompt shaped like Pi's.** Identity + tools + rules + working
  directory, following the structure of Pi's `system-prompt.ts` but toned for a
  chat assistant that should act on the machine rather than answer abstractly.
  It also asks to be economical (gather what is needed, then stop) and to batch
  independent tool calls into one message, since they run at the same time and
  the batch costs about what its slowest call costs. Every claim carries its
  evidence: the path, or the command whose output was read. It asks to stay
  on task, and — a firm guardrail — to ask before changing anything: read-only
  inspection is free, but any state change (file writes, config/service edits,
  git push) must be stated verbatim and confirmed first.

The two things it does more than "minimal": it **compacts** the history with an
extra model call once the context grows large, and it **distills** durable
memory at the same moments — both cheap, both bounded.

Compaction is where a long run can quietly lose its evidence, so it is built to
keep pointers instead of vouching for claims. The trigger comes from the context
budget you state (`THEGAN_CONTEXT_WINDOW`) minus a reserve, rather than from a
fixed number against an unknown limit — and the budget is the point you want to
stay under, which is not always the model's maximum (`THEGAN_COMPACT_AT` states
the trigger outright when you would rather say the number itself). The span is replaced by a **structured checkpoint** (goal, constraints,
progress, decisions, next steps, critical context) and, when a checkpoint is
already there, the update preserves what is still true instead of writing a
fresh summary. A **file ledger** written by the code — which files were read,
which were changed — accumulates across compactions, so the model can re-read a
file instead of reconstructing its contents. Tool outputs in the kept tail are
shortened only when the tail is actually over budget; a result that fits is
kept whole.

## Providers

`thegan` speaks to four vendors. Pick one with `THEGAN_PROVIDER` (default
`openrouter`) and set that vendor's key:

| `THEGAN_PROVIDER` | Key env var | Endpoint | Example model |
| --- | --- | --- | --- |
| `openrouter` (default) | `OPENROUTER_API_KEY` | `openrouter.ai/api/v1/chat/completions` | `deepseek/deepseek-v4.1-flash` |
| `openai` | `OPENAI_API_KEY` | `api.openai.com/v1/chat/completions` | `gpt-6-luna` |
| `anthropic` | `ANTHROPIC_API_KEY` | `api.anthropic.com/v1/messages` | `claude-haiku-5-5` |
| `google` | `GOOGLE_API_KEY` or `GEMINI_API_KEY` | `generativelanguage.googleapis.com/v1beta` | `gemini-3.8-flash` |

The agent speaks one internal shape (OpenAI-style messages plus function
tools); each vendor's request, response and streaming format is translated in
`src/agent/provider/`. Tool calling, streamed provider handling and the status
footer behave the same for all four. Endpoints can be pointed at a proxy or a mock with
`THEGAN_OPENROUTER_URL`, `THEGAN_OPENAI_URL`, `THEGAN_ANTHROPIC_URL` or
`THEGAN_GOOGLE_URL`; every backend asks for an output ceiling of
`THEGAN_MAX_TOKENS` (default 32000 — generous, because a reasoning model's
hidden tokens count against it too).

## Configuration (environment)

Manual invocations read `~/.config/thegan/env` when it exists (or
`$XDG_CONFIG_HOME/thegan/env`), so the CLI and a hand-started `--serve` use
the same file as the systemd unit. Variables already present in the process
environment win; `THEGAN_ENV_FILE` points at a different file.

| Variable | Required | Default |
| --- | --- | --- |
| `THEGAN_ENV_FILE` | no | `~/.config/thegan/env` (loaded when present; existing environment wins) |
| `THEGAN_INSTALL_DIR` | no | `~/.local/bin` on Linux/macOS, `%LOCALAPPDATA%\Programs\thegan` on Windows (only read by `install.sh`/`install.ps1`) |
| `TELEGRAM_TOKEN` | for `--serve`/`--curate`/`--check` | — (not used by the local CLI) |
| `THEGAN_PROVIDER` | no | `openrouter` (`openrouter`/`openai`/`anthropic`/`google`) |
| `OPENROUTER_API_KEY` | yes for `openrouter` | — |
| `OPENAI_API_KEY` | yes for `openai` | — |
| `ANTHROPIC_API_KEY` | yes for `anthropic` | — |
| `GOOGLE_API_KEY` / `GEMINI_API_KEY` | yes for `google` | — |
| `THEGAN_MODEL` | no | `deepseek/deepseek-v4.1-flash` |
| `THEGAN_MODELS` | no | — (comma-separated `[provider:]model` entries offered by `/model`; unset means just `THEGAN_MODEL`) |
| `THEGAN_MAX_TOKENS` | no | `32000` (the output ceiling every backend asks for; generous because reasoning tokens count against it) |
| `THEGAN_REASONING` | no | — (`off` asks a reasoning model to omit reasoning tokens; unset leaves the provider default) |
| `THEGAN_REASONING_EFFORT` | no | — (the effort to ask for, translated per backend: OpenRouter `reasoning.effort`, OpenAI `reasoning_effort`) |
| `THEGAN_ENDPOINT` | no | — (generic endpoint override for every provider; a provider's own `THEGAN_*_URL` wins) |
| `THEGAN_HEADERS` | no | — (`;`-separated `Name: value` request headers, for a gateway) |
| `THEGAN_INSECURE_TLS` | no | off (any value but `0`/`false`/`no`/`off` stops verifying TLS certificates; for a self-signed endpoint on a private network) |
| `THEGAN_DEBUG_DIR` | no | — (dump every request and response as JSON here, credentials stripped, for a bug report) |
| `THEGAN_UTILITY_MODEL` | no | `google/gemma-4-26b-a4b-it` (cheap model for the live status summaries; empty falls back to raw `⚙ bash …` labels) |
| `THEGAN_SUMMARY_FIRST` | no | `10` (seconds before the first status summary of a turn) |
| `THEGAN_SUMMARY_INTERVAL` | no | `15` (seconds between further status summaries) |
| `THEGAN_CHAT` | for `--serve`/`--curate`/`--check` (unless `THEGAN_ALLOW_ANY=1`) | — (not used by the local CLI) |
| `THEGAN_ALLOW_ANY` | no | `0` (`1` lets any chat use the bot — dangerous) |
| `THEGAN_MAX_AGE` | no | `600` (seconds; older Telegram messages are dropped) |
| `THEGAN_CURATE_AUTO` | no | `1` (curation updates `core.md` fully automatically; `0` stages `core.candidate.md` for `/approve`) |
| `THEGAN_PROMPT` | no | built-in |
| `THEGAN_LANGUAGE` | no | OS locale, else `en` (`de`, `fr`, …; language of the status line and `/jobs` descriptions) |
| `THEGAN_MAX_TURNS` | no | `50` |
| `THEGAN_CONTEXT_WINDOW` | no | — (the budget to stay *within*; not necessarily the model's maximum. Unset: the trigger is the fixed `THEGAN_COMPACT_AT`, and startup warns if that is only the default) |
| `THEGAN_COMPACT_RESERVE` | no | `16384` (tokens kept free under the budget) |
| `THEGAN_COMPACT_AT` | no | `100000`, or `budget − reserve` when the budget is set (an explicit value always wins) |
| `THEGAN_BASH_TIMEOUT` | no | `60` (seconds) |
| `TAVILY_API_KEY` | no | — (enables the Tavily backend) |
| `THEGAN_TAVILY_URL` | no | `https://api.tavily.com/search` (endpoint override) |
| `GOOGLE_SEARCH_API_KEY` | no | — (Google Programmable Search key) |
| `GOOGLE_SEARCH_CX` | no | — (Google Programmable Search engine ID) |
| `THEGAN_GOOGLE_SEARCH_URL` | no | `https://www.googleapis.com/customsearch/v1` (endpoint override) |
| `THEGAN_SEARCH_BACKENDS` | no | `tavily,google,searxng,duckduckgo,wikipedia` (order in which search backends are tried) |
| `THEGAN_SEARCH_URL` | no | — (SearxNG base URL, e.g. `http://127.0.0.1:8080`) |
| `THEGAN_WEB_TIMEOUT` | no | `20` (seconds per web request) |
| `THEGAN_WEB_MAX_CHARS` | no | `20000` (cap on `web_fetch` output) |
| `THEGAN_MCP_SERVERS` | no | — (semicolon-separated MCP servers; empty means none) |
| `THEGAN_MCP_TIMEOUT` | no | `120` (seconds per MCP call) |
| `THEGAN_MCP_CONNECT_TIMEOUT` | no | `20` (seconds to connect/handshake) |
| `THEGAN_MCP_TIMEOUT_<NAME>` | no | — (per-server override of `THEGAN_MCP_TIMEOUT`) |
| `THEGAN_MCP_MAX_TOOLS` | no | `64` (most tools accepted from one server) |
| `THEGAN_HTTP_TIMEOUT` | no | `120` (seconds; non-streaming request deadline) |
| `THEGAN_STREAM_STALL` | no | `60` (seconds; abort a stalled stream) |
| `THEGAN_RETRIES` | no | `5` (extra attempts after a transient failure: a 408, a 429 or a 5xx) |
| `THEGAN_RETRY_BASE_MS` | no | `1000` (base of the exponential backoff between attempts; doubled per attempt, capped at 30 s, with jitter) |
| `THEGAN_TCP_KEEPALIVE` | no | `30` (seconds) |
| `THEGAN_TURN_TIMEOUT` | no | `300` (seconds; force-stop a stuck turn) |
| `THEGAN_STATUS` | no | on (`off` hides the status footer) |
| `THEGAN_JOB_NOTIFY` | no | on (`off`: no notice when a `spawn` job stops running) |
| `THEGAN_BOOT_NOTICE` | no | on (`off`: no "new process started" notice on boot) |
| `THEGAN_DAILY_BUDGET` | no | — (USD; report-only daily budget for the status footer and `/cost`) |
| `THEGAN_COST_MAX` | no | `2000` (lines in `cost.jsonl` before the oldest move to `cost.1.jsonl`) |
| `THEGAN_TOOLS` | no | — (comma-separated allow-list of tool names; unset means every tool, and a trailing `*` matches a family such as `mcp__*`) |
| `THEGAN_NO_TOOLS` | no | — (comma-separated deny-list, applied after `THEGAN_TOOLS`; `--no-tools` overrides it) |
| `THEGAN_PRICE_IN` | no | — (USD per 1M prompt tokens; fallback only) |
| `THEGAN_PRICE_OUT` | no | — (USD per 1M completion tokens; fallback only) |
| `THEGAN_VISION` | no | `on` (`off` never inlines images; only the saved path is sent) |
| `THEGAN_UPLOAD_DIR` | no | `$XDG_DATA_HOME/thegan/uploads` |
| `THEGAN_MAX_UPLOAD_MB` | no | `20` (attachments larger than this are refused) |
| `THEGAN_SEND_CHAT` | no | the chat from `THEGAN_CHAT` (chat `send_file` uploads to; an unset value reuses the allowed chat, and without a chat the tool is not offered) |
| `THEGAN_MAX_SEND_MB` | no | `20` (largest file `send_file` will upload) |
| `THEGAN_API_BASE` | no | — (override the Bot API base, for tests) |
| `THEGAN_SOCKET` | no | `/tmp/thegan.sock` on Unix, `%TEMP%\thegan.sock` on Windows (socket `--send` talks to) |
| `THEGAN_LOG` | no | `info` (`quiet`/`info`/`debug`) |
| `THEGAN_MEMORY` | no | `core+log` (`off`/`core`/`core+log`) |
| `THEGAN_MEMORY_DIR` | no | `$XDG_DATA_HOME/thegan` |
| `THEGAN_CORE_MAX` | no | `8192` (bytes) |
| `THEGAN_INJECT_MAX` | no | `6000` (bytes/turn) |
| `THEGAN_LOG_MAX` | no | `20000` (lines) |
| `THEGAN_NEW_DISTILL` | no | `on` |
| `THEGAN_SHUTDOWN_DISTILL` | no | `on` |

## Install

```sh
curl -fsSL https://thegan.klauslochmann.com/install.sh | sh
```

Prebuilt binaries (Linux, macOS and Windows; x86_64, arm64, armv7) are attached to every [release](https://github.com/klauslochmann/thegan/releases). Or build from source: `cargo install --git https://github.com/klauslochmann/thegan`.

## Usage
```sh
# local CLI (default): stdin/stdout, Telegram is not loaded
thegan

# headless: one turn, then exit. The answer is the only thing on stdout; tool
# activity and the cost footer go to stderr. With no prompt (or `-`) the prompt
# is read from stdin, and nothing is written to memory. `--json` turns stdout
# into one JSON object per line instead of prose; `--tools` narrows the tools
# this run may use — no write/edit here, so it cannot change the repository.
thegan -p "explain src/main.rs"
thegan -p --json --tools read,grep,list,bash < task.md > events.jsonl

# long-running Telegram listener
thegan --serve

# send a message into the history of the running --serve agent;
# this only uses the local socket and needs no model/Telegram config
thegan --send "continue with the previous task"

# fold the log + staged proposals into a fresh core profile; the running
# service already does this, so this is for a manual run or a host without
# --serve. Exits without a model call when nothing is staged, unless --force.
# The result is posted to THEGAN_CHAT.
thegan --curate

# show the command line help
thegan --help

# validate the Telegram configuration without any network call
thegan --check

# print the version
thegan --version
```

The CLI reads prompts from stdin and writes answers to stdout; tool activity,
logs and the cost footer go to stderr. It loads the same env file as the
service (see above). It accepts `/new`, `/compact`, `/model`, `/memory`,
`/cost`, `/status`, `/jobs`, `/mcp`, `/remember`, `/forget`, `/promote`,
`/approve`, `/reject`, `/help` and `/exit`. Ctrl-C stops a running turn; at
the prompt it exits immediately without shutdown distillation. On `/exit` or
EOF the CLI performs the same shutdown distillation as the service, with the
notice on stderr. Because the CLI uses the same memory directory as the
service, do not run both against the same `THEGAN_MEMORY_DIR` unless you want
them to share that memory (the file lock keeps writes safe, but the CLI does
not share the service's in-RAM history).

Every argument is validated: unknown or surplus flags are rejected with the
usage text. A stray flag never
starts a second listener — running two `--serve` processes against one bot
token makes Telegram answer `409 Conflict` and both instances starve for
updates.

### Built-in tools

`bash`, `read`, `write`, `edit`, `grep`, `list`, `memory`, `web_search`,
`web_fetch`, `send_file` and `spawn` — plus every tool of a configured MCP
server (see [MCP](#mcp)). `send_file` is the exception to "always on": it needs
a chat, so the Telegram service offers it and the local CLI does not. `read`,
`grep` and `list` are read-only and resolve their paths against a root; a host
that embeds the loop can confine them to an explicit file list, so a run only
sees the files it was given.

### Memory

Two files under `$THEGAN_MEMORY_DIR` (default `~/.local/share/thegan/`):

- `core.md` — a small curated profile, injected into the system prompt every
  turn as `[memory/core] … [/memory/core]`. Edit it by hand whenever you like;
  it is re-read at the start of each turn.
- `log.jsonl` — one JSON object per line (`id`, `ts`, `text`, `tags`, `src`,
  `pinned`), searchable on demand.
The agent reaches the log through the `memory` tool (`search`, `add`, `list`,
`pin`, `forget`, `promote`; `forget` takes an exact id). Distillation and `/new`
stage suggestions into `core.proposed.md`. The running service folds them,
plus pinned and recent log entries, into a fresh `core.md` — **once every
24 h**, and only when something has been staged, so it spends no model call
while there is nothing to fold. `thegan --curate [--force]` runs the same fold
on demand.
**This is fully automatic** — no approval step. Set `THEGAN_CURATE_AUTO=0` if
you prefer review: curation then writes `core.candidate.md` and `/approve`
(or `/reject`) decides. All read-modify-write access to the memory files is
serialised with a file lock, and proposals are taken atomically, so the service,
the curate job and background distillation cannot lose each other's writes. When
the log
exceeds `THEGAN_LOG_MAX` lines, the oldest non-pinned entries are rotated into
`log.1.jsonl`.

Durable facts are mined at the three points where history would otherwise be
lost: **compaction**, **`/new`** and **shutdown** (SIGTERM/SIGINT). On
Telegram, `/new` replies instantly and distills in the background; the CLI
waits for the distillation and prints its result. In addition, the service runs
a **daily maintenance** once every 24 hours: it mines the new part of the
conversation and then folds staged proposals into the profile. The event-driven
triggers stay in place, so history that is about to be discarded is never lost.
`THEGAN_CURATE_AUTO=0` still keeps the curation result behind `/approve`.

### Cost

Every billed model call appends one line to `$THEGAN_MEMORY_DIR/cost.jsonl`
(`ts`, `source`, `provider`, `model`, tokens, `cost`, `cost_known`) — written
even with `THEGAN_MEMORY=off`, since spend is not a memory feature. `/cost`
reads it back; `THEGAN_COST_MAX` rotates the file like the memory log.
`THEGAN_DAILY_BUDGET` is **report-only**: today's spend appears in the status
footer and a notice goes to the chat at most once per day when the budget is
exceeded. It never blocks a turn — a hard stop mid-work would be worse than a
visible overshoot, and calls without a reported price would make the limit
meaningless.

### Logs

Everything goes to stderr, which systemd captures in the journal:

```sh
journalctl --user -u thegan -f
```

At `info` (default) it logs each message in, every tool call, replies (chars
and duration), compactions and memory events; `THEGAN_LOG=debug` adds per-turn
token usage and tool result sizes. `THEGAN_LOG=quiet` keeps only errors.

### Chat commands

Both channels parse the same table, so command names and argument validation
match; the few channel-specific differences are documented below. An argument
that does not fit the command is refused with its usage line instead of being
silently ignored — `/cost yesterday` and `/new xyz` are errors, not a default
window or a silent `/new`. Unknown command-like `/words` are rejected with a
hint to `/help`; path-like slash text such as `/tmp/notes` stays ordinary
prompt text. `/start` is an alias for `/help`. `/help` lists the commands of
the channel you are on.

- `/stop` — cancel the running turn immediately (works mid-turn). The reply
  names how many queued messages were dropped.
- `/new [forget]` — start a fresh session. The history is dropped, but durable
  facts are distilled first; `/new forget` skips that and just clears
  everything. Telegram replies immediately and distills in the background;
  the CLI waits and prints the result. Neither form changes existing memory,
  and the reply never announces a distillation that did not start.
- `/compact` — compress the history into a summary now, instead of waiting for
  the token threshold.
- `/model [n|id]` — list the models in `THEGAN_MODELS` and switch between them
  (`/model 2` or `/model provider:model`). Telegram remembers the choice in
  `$XDG_DATA_HOME/thegan/model` and resumes it on the next start. The CLI
  starts from `THEGAN_MODEL` every time and keeps a switch for the running
  session only. For Telegram, `THEGAN_MODEL` is the fallback when the saved
  entry no longer resolves (unknown provider prefix, missing API key). Entries
  without a `provider:` prefix use `THEGAN_PROVIDER`.
- `/memory` — show the curated profile, its size and the log statistics,
  including whether the log is switched off (`THEGAN_MEMORY=core`).
- `/cost [days]` — what the last N days (default 7) of model calls cost, per
  day and by source (turn, compact, distill, curate, summary, jobs), counted
  from `$THEGAN_MEMORY_DIR/cost.jsonl` and `cost.1.jsonl` after a rotation.
  Calls the provider did not price are counted and named, so the total is never
  read as a complete bill. Day boundaries are UTC, matching the log.
- `/status` — uptime, active model, the last turn, history size and today's
  spend. History counts conversation messages after the system/profile head,
  so a fresh or just-cleared session shows 0.
- `/jobs [all]` — the `spawn` job list, newest first, with state and a one-line
  description per job; the default is running jobs only, `all` adds the
  finished ones (at most 25 lines). `spawn action=list` has the full detail.
- `/mcp` — one line per configured MCP server: transport, tool count and
  whether its session is currently connected. When `THEGAN_MCP_SERVERS` is set
  but unusable, the answer says so instead of "none configured".
- `/remember <text>` — append a durable fact to the log.
- `/forget <id|text>` — remove matching log entries.
- `/promote <id>` — stage a log entry for the curated profile.
- `/approve` / `/reject` — apply or discard the candidate profile written by
  `--curate` (only used with `THEGAN_CURATE_AUTO=0`).
- `/help` — the commands of the current channel, generated from the parser's own
  table.

`/status`, `/cost`, `/jobs` and `/mcp` are read-only, so Telegram answers them
even while a turn is running instead of replying "busy"; `/jobs` is also
snapshotted before it asks the utility model for descriptions, so a slow model
never delays `/stop` or the next message.

### Web search

The agent has two web tools: `web_search` (find pages) and `web_fetch` (read
one). `web_fetch` works on any public URL out of the box, no key. `web_search`
tries a fixed list of backends in order and returns the first that yields
results; the order is `THEGAN_SEARCH_BACKENDS`
(default `tavily,google,searxng,duckduckgo,wikipedia`):

1. **Tavily** — a real web search; requires `TAVILY_API_KEY`. The default first
   choice.
2. **Google Programmable Search** — the Custom Search JSON API; requires
   `GOOGLE_SEARCH_API_KEY` and `GOOGLE_SEARCH_CX`.
3. **SearxNG** — your own instance (`THEGAN_SEARCH_URL`, queried with
   `format=json`); run `docker run -d -p 8080:8080 searxng/searxng`.
4. **DuckDuckGo Instant Answer API** — no key, but only "instant answers"
   (abstracts, related topics).
5. **Wikipedia** — no key; solid for factual queries.

A backend that is not configured (no key, no URL) is skipped, so with no
configuration at all `web_search` still works through the two keyless backends.
Public search engines (DuckDuckGo HTML, Mojeek, Brave, Ecosia, Startpage) and
the public SearxNG instances sit behind JavaScript/bot walls and return nothing
useful to a script, which is why Tavily or a self-hosted SearxNG is the way to
a real search.

### MCP

Thegan can use tools from external MCP servers. Off by default: with no
`THEGAN_MCP_SERVERS` set, no subprocess is started and nothing is contacted.

```
THEGAN_MCP_SERVERS=files=stdio:/usr/bin/mcp-server-files /srv;wiki=http:https://mcp.example.com/mcp#SECRET
```

Semicolon separated, one entry per server:

- `name=stdio:<command> [args...]` — run a local server over stdin/stdout. The
  command is split on whitespace with quotes honoured and started directly, never
  through a shell, so `;`, `$` and globs stay literal.
- `name=http://host:port/path` — streamable HTTP.
- `name=http:https://host/mcp#token` — same, with a bearer token. The fragment
  is the token and never becomes part of the request URL.

The name must match `[a-z0-9_-]+` and must not contain `__`; it becomes part of
every tool name, so it cannot collide with a built-in one. A tool name may
contain characters a provider rejects in a function name, so it is sanitised
to `[A-Za-z0-9_-]` in the exposed name (the name sent to the server stays
unchanged), and a collision between two servers' exposed names is skipped with
a warning. Semicolons inside quotes are part of a command, not separators.
Calls are routed to the owning server, a connection that died or was cancelled
is re-established on the next call, and a server that cannot be reached at
startup is reported and skipped rather than blocking the others. Timeouts are
`THEGAN_MCP_TIMEOUT` (120 s) per call, or `THEGAN_MCP_TIMEOUT_<NAME>` for one
server, and `THEGAN_MCP_CONNECT_TIMEOUT` (20 s) for the connect/handshake. At
most `THEGAN_MCP_MAX_TOOLS` (64) tools are accepted from one server; the rest
are reported and skipped.

Set `THEGAN_MCP_SERVERS` in the environment *file* (the systemd
`EnvironmentFile`, e.g. `~/.config/thegan/env`). Both the service and manual
CLI invocations read it without a shell, so semicolons stay literal. Do not
`source` that file in a shell: `;` separates servers, and a shell reads it as
a command separator, so only the first server would survive. If you set the
variable directly in a shell, quote the whole value
(`THEGAN_MCP_SERVERS='a=...;b=...'`).

Tools, not resources, prompts or sampling: the client speaks `tools/list` and
`tools/call` and deliberately leaves the rest of the protocol alone.

### Attachments

Send a photo, document, voice/audio, video or sticker and Thegan fetches it
with `getFile` and saves it under `THEGAN_UPLOAD_DIR`
(default `~/.local/share/thegan/uploads/`). A caption, if present, becomes the
prompt; the saved path is always appended, so the agent can open the file with
its own tools.

Images are additionally sent to the model as inline vision content, so a
vision-capable model sees them directly. If your model is text-only (or you
prefer not to pay for image tokens), set `THEGAN_VISION=off`: Thegan then only
names the saved path. If a model rejects image input, the turn is retried once
automatically without the images. Attachments larger than `THEGAN_MAX_UPLOAD_MB`
(default 20 MB — Telegram's own bot limit) are refused with a short notice.

### Sending files and images

The other direction works with the same tool the agent already uses for
everything else: `send_file`. Ask for a file and Thegan uploads it into the
chat instead of naming a path you cannot open on a phone.

```
send me the config file and a screenshot of the site
```

The tool takes a `path` (required), a `caption` and a `kind` of `document`
(default — the file arrives as-is) or `photo` (a `jpg`/`png` is rendered inline
instead of as a file attachment). It posts through `sendDocument`/`sendPhoto`
with a hand-rolled multipart body, retries a 5xx or 429 up to three times and
reports the message id; a rejected upload comes back to the model as text, so it
can fix the path and try again in the same turn.

`send_file` only exists where a chat does. The Telegram service installs the
channel and offers the tool; the local CLI does not, so a `thegan` session in a
terminal never advertises an upload that could only fail — there, the answer
stays a path. Files up to `THEGAN_MAX_SEND_MB` (default 20, as for receiving)
can be sent, well inside what the Bot API allows (10 MB for a photo, 50 MB for
a document), because the file is read into memory on the way out; the upload has
its own 240-second timeout so it cannot outlive the turn.

## systemd

See `contrib/thegan.service` for a user unit. Memory curation is built in — the
service folds the profile itself — so `contrib/thegan-memory.timer` is only
needed on a host that does not keep `--serve` running. For a local, non-Telegram
job, pipe a prompt into the CLI (`printf '%s\n' 'summarize the log' | thegan`);
there is deliberately no one-shot mode and no CLI path that posts to Telegram.

## Upgrade and uninstall

Re-run the installer to upgrade; it replaces the binary and leaves the unit,
env and state untouched. A running service keeps the old binary in memory
until restarted: `systemctl --user restart thegan`.

Uninstall: `systemctl --user disable --now thegan`, remove
`~/.config/systemd/user/thegan.service` and `~/.local/bin/thegan`, then
`systemctl --user daemon-reload`. Config and durable state
(`~/.config/thegan`, `~/.local/share/thegan`) are optional to remove. On
Windows delete `%LOCALAPPDATA%\Programs\thegan` and the user environment
variables.

## License

Dual-licensed under either of

- Apache License, Version 2.0 (`LICENSE-APACHE`)
- MIT license (`LICENSE-MIT`)

at your option.
