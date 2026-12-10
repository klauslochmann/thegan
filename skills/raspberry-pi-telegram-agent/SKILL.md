---
name: raspberry-pi-telegram-agent
description: Sets up and operates Thegan, a self-hosted AI agent that runs as one static Rust binary on a Raspberry Pi (or any small Linux box) and is driven from a Telegram bot with no inbound ports and no Docker. Use when the user wants their own always-on assistant on their own hardware, asks to install thegan, wants an agent reachable through Telegram, or wants an agent that can inspect logs, files and systemd services on that machine.
when_to_use: |
  - User wants a self-hosted AI agent on a Raspberry Pi, an old laptop, a NAS or a small VPS
  - User asks to install thegan, or to control an agent from Telegram instead of a web dashboard
  - User wants an agent that reads logs, files, processes and services on their own machine
  - User asks how to create a Telegram bot for their own agent with @BotFather
  - User asks how to keep an agent running after logout or reboot with systemd
  - Do NOT use for: cloud agent platforms, Docker or Kubernetes agent stacks, agents exposed on an inbound HTTP port, or chat front ends other than Telegram
---

# Raspberry Pi Telegram Agent (Thegan)

Install and operate Thegan: a single static Rust binary, roughly 2 MB of RAM at
idle, outbound-only via Telegram long polling. No Docker, no database, no open
port, no port forwarding.

Two phases. Phase A is a one-time setup. Phase B is what the user does with it
afterwards. Work through Phase A step by step and stop at every point where a
secret or a state change is involved.

## Ground rules

1. Never print, echo or log the Telegram bot token or any provider API key.
   Read it back only as a masked value (`...last4`) or not at all. Tokens leak
   into chat histories, shell history and journals.
2. Ask before every write: creating `~/.config/thegan/env`, editing a systemd
   unit, installing the binary, enabling a service. Read-only inspection needs
   no permission; state changes do.
3. Never overwrite an existing `~/.config/systemd/user/thegan.service` or an
   existing `~/.config/thegan/env`. If either exists, read it and report what
   is there instead of replacing it.
4. Do not set `THEGAN_ALLOW_ANY=1`. It lets any Telegram chat drive the agent
   on the user's machine. `THEGAN_CHAT` is the intended access control.
5. The agent has shell access by design. Say so plainly before installing, and
   recommend a machine the user is willing to give an assistant access to.

## Prerequisites

Check these before downloading anything:

```sh
uname -s; uname -m            # Linux, x86_64 / aarch64 / armv7l
command -v curl; command -v sha256sum || command -v shasum
systemctl --user --version     # only needed for the service (Linux)
```

A Raspberry Pi 3 (armv7l), a Pi 4/5 (aarch64) and any x86_64 Linux box all
work. macOS works for the binary but the service is Linux/systemd only.

## Phase A — setup

### 1. Install the binary

```sh
curl -fsSL https://thegan.klauslochmann.com/install.sh | sh
```

The installer verifies the release checksum, puts the binary in
`~/.local/bin` (override with `THEGAN_INSTALL_DIR`) and, on systemd hosts,
writes the user unit plus an `env.example` template without touching existing
files. Warn the user that piping a remote script into a shell is a real trust
decision; the alternative is downloading the release tarball for the right
target and checking the `.sha256` by hand.

### 2. Create the Telegram bot

Full walkthrough: [references/telegram-bot-setup.md](references/telegram-bot-setup.md).
Short form:

1. In Telegram, open [@BotFather](https://t.me/BotFather), send `/newbot`,
   pick a display name and a username ending in `bot`.
2. BotFather replies with the token. Have the user keep it in the env file
   only — do not let it appear in the chat transcript.
3. Tell the user to message [@userinfobot](https://t.me/userinfobot) and note
   the numeric id it replies with. That number is `THEGAN_CHAT`.

### 3. Pick a model provider

The default is OpenRouter with `deepseek/deepseek-v4.1-flash`; OpenAI,
Anthropic and Google are also supported. Ask which provider the user already
pays for rather than assuming, then set `THEGAN_PROVIDER` and the matching key:
`OPENROUTER_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` or
`GOOGLE_API_KEY`/`GEMINI_API_KEY`.

### 4. Write the environment file

Target: `~/.config/thegan/env`, mode 600, outside any git repository. Minimal
content:

```
TELEGRAM_TOKEN=<token from BotFather>
OPENROUTER_API_KEY=<provider key>
THEGAN_CHAT=<numeric id from @userinfobot>
```

Start from the installed `~/.config/thegan/env.example` rather than inventing
values; it documents every option. The full variable reference is at
https://thegan.klauslochmann.com/docs.html. Have the user paste the secrets
themselves if they prefer, then `chmod 600 ~/.config/thegan/env`.

### 5. Enable the service

```sh
systemctl --user daemon-reload
loginctl enable-linger "$USER"
systemctl --user enable --now thegan
```

`enable-linger` matters on a headless Pi: without it the user service stops
when the last session ends. Order matters too — reload, then linger, then
enable.

### 6. Verify

```sh
systemctl --user status thegan --no-pager
journalctl --user -u thegan -n 50 --no-pager
```

Then send the bot a plain message from the allowed chat and confirm a reply.
A working turn ends with a status footer showing provider, model, host, a
context-fill bar, token counts, duration and the turn's cost in USD. If there
is no reply, work through [references/troubleshooting.md](references/troubleshooting.md).

## Phase B — operating it

Explain what the user now has:

- It runs on their machine and keeps running across logout and reboot.
- It can read files, logs and service state, run shell commands, fetch URLs and
  search the web, and it asks before changing anything.
- Files sent to the bot are saved and can be summarised; images go to the model
  as vision content when the model supports it.
- Memory lives in plain files under `~/.local/share/thegan/`: `core.md` (always
  injected), `log.jsonl` (searchable episodic log). `/compact` and `/new`
  manage context, `/model` switches models per session, `/stop` aborts a turn.
- Long work belongs in `spawn` jobs, which survive a turn and report back; it
  is not a cron replacement — use systemd timers for recurring tasks.

Common follow-ups and what to do:

- **Updates:** re-run the installer, then `systemctl --user restart thegan`.
  Newer units set `KillMode=process` so background jobs survive the restart;
  units installed earlier need that line added by hand.
- **Cost control:** cheap models and a cheap utility model for status lines;
  `THEGAN_STATUS=off` hides the cost footer, `THEGAN_COMPACT_AT` and
  `THEGAN_MAX_TURNS` bound a single turn.
- **Exposure check:** there is nothing to expose — confirm the machine has no
  inbound port opened for it. If the user wants a local CLI instead of
  Telegram, plain `thegan` runs against stdin/stdout with the same tools.

## Boundaries

- Do not run the agent as root, and do not move the env file into a world-
  readable location.
- Do not add `sudo` requirements: the whole point is a user service.
- Do not promise a specific model quality or cost; report the numbers the
  status footer actually shows.
- Do not paste the token into a public issue, gist or CI log when debugging.
