# thegan

A minimal, Telegram-only agent in Rust. Its name is Old High German for a
*thegan* — a retainer or sworn servant, which is exactly what it is meant to
be: a small, loyal helper.

## Design goals

- **100% Rust, almost no dependencies.** Only `tokio`, `reqwest`, `serde` and
  `serde_json`. No framework, no SDK.
- **Our own agent loop**, ported from the Pi agent. One turn loop, sequential
  tool calls, a hard `max_turns` cap.
- **Telegram only.** The whole interface is `getUpdates` long-polling plus
  `sendMessage`, hand-rolled against the Bot API.
- **No security layer.** Every tool is always enabled. Run it in a place you
  trust; do not expose it.
- **Capped tool output.** Tool results are trimmed to ~2000 lines / 50 KB and
  `bash` is killed after `THEGAN_BASH_TIMEOUT` seconds, so one huge command
  cannot blow up the context or wedge the agent.
- **No memory.** Conversation history lives in RAM only and dies with the
  process. No database. The only file it writes is a one-integer cursor
  (`$XDG_STATE_HOME/thegan/offset`) so that a restart resumes the Telegram
  feed instead of replaying the message that was in flight.
- **No sub-agents.**
- **Background work via systemd.** There is no built-in scheduler. Timers call
  the binary in one-shot mode (`thegan --once "<prompt>"`).
- **Replies stream.** The model's text is edited into the Telegram message as
  it arrives, throttled to about one edit per second; the final answer is
  written in one last edit. A "typing…" indicator is refreshed for as long as
  the turn runs.
- **System prompt shaped like Pi's.** Identity + tools + rules + working
  directory, following the structure of Pi's `system-prompt.ts` but toned for a
  chat assistant that should act on the machine rather than answer abstractly.
  It also asks to be economical (fewest tool calls, stop once answered), stay
  on task, and change nothing without saying so first.

The one thing it does more than "minimal": it **compacts** the history with an
extra model call once the context grows large, so long turns keep working.

## Provider

`thegan` talks to **OpenRouter only** (`https://openrouter.ai/api/v1`). One API
key, one model string.

## Configuration (environment)

| Variable | Required | Default |
| --- | --- | --- |
| `TELEGRAM_TOKEN` | yes | — |
| `OPENROUTER_API_KEY` | yes | — |
| `THEGAN_MODEL` | no | `deepseek/deepseek-v4.1-flash` |
| `THEGAN_CHAT` | for `--once` | — |
| `THEGAN_PROMPT` | no | built-in |
| `THEGAN_MAX_TURNS` | no | `50` |
| `THEGAN_COMPACT_AT` | no | `24000` |
| `THEGAN_BASH_TIMEOUT` | no | `60` (seconds) |
| `THEGAN_LOG` | no | `info` (`quiet`/`info`/`debug`) |

## Usage

```sh
# long-running Telegram listener
thegan --serve

# one turn, result pushed to THEGAN_CHAT (for systemd timers)
thegan --once "summarize the last backup log"
```

### Logs

Everything goes to stderr, which systemd captures in the journal:

```sh
journalctl --user -u thegan -f
```

At `info` (default) it logs each message in, every tool call, replies (chars
and duration) and compactions; `THEGAN_LOG=debug` adds per-turn token usage and
tool result sizes. `THEGAN_LOG=quiet` keeps only errors.

### Chat commands

- `/new` — start a fresh session; the conversation history is dropped (the
  process keeps running).
- `/compact` — compress the history into a summary now, instead of waiting for
  the token threshold.

## systemd

See `contrib/thegan.service` for a user unit and
`contrib/thegan-backup.timer` for an example scheduled job.

## License

Dual-licensed under either of

- Apache License, Version 2.0 (`LICENSE-APACHE`)
- MIT license (`LICENSE-MIT`)

at your option.
