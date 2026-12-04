# Telegram bot and chat id, step by step

Everything here happens in Telegram, before Thegan runs.

## 1. Create the bot

1. Open Telegram and search for `@BotFather` (verified account, blue check).
2. Send `/newbot`.
3. Give it a display name, e.g. `Klaus Pi Agent`.
4. Give it a username that ends in `bot`, e.g. `klaus_pi_agent_bot`. It must be
   globally unique.
5. BotFather replies with a line like
   `Use this token to access the HTTP API: 123456789:AA...`.

That token is the full credential for the bot. Anyone holding it can read the
bot's messages and send as it.

## 2. Token hygiene

- Store it only in `~/.config/thegan/env` with mode 600.
- Never echo it into a terminal that records history, never commit it, never
  paste it into a chat with an AI, never send it to a support thread.
- If it was exposed: in BotFather send `/revoke` and pick the bot to get a new
  token, then update the env file and restart the service.
- Thegan itself stores the token in cleartext in that env file; that is the
  expected design. It is the file's permissions that protect it.

## 3. Find the chat id

1. In Telegram, message `@userinfobot`.
2. It replies with an `Id:` line, e.g. `Id: 123456789`.
3. That number goes into `THEGAN_CHAT`.

Why it matters: Thegan serves exactly one chat. Messages from any other chat
are ignored, and the service refuses to start if `THEGAN_CHAT` is missing or
malformed. That is the access control — the agent runs shell commands on the
machine, so an open bot is an open shell.

For a group chat, the id is negative (e.g. `-1001234567890`) and only messages
from that group are served. Note that a group bot needs privacy mode disabled
in BotFather (`/setprivacy` → Disable) if it should see all messages.

`THEGAN_ALLOW_ANY=1` disables the restriction entirely. Do not use it.

## 4. Optional: make the bot usable

- `/setdescription`, `/setabouttext`, `/setuserpic` — cosmetics, but the user
  will see them.
- `/setcommands` with:

  ```
  stop - abort the running turn
  new - start a fresh session
  compact - compact the context now
  memory - show what is remembered
  model - list or switch models
  ```

- `/setjoingroups` → Disable, unless the bot is meant for a group. A
  single-chat setup is smaller and easier to reason about.

## 5. Check the bot from the shell

Read-only, prints no token, safe to run:

```sh
set -a; . "$HOME/.config/thegan/env"; set +a
curl -s "https://api.telegram.org/bot${TELEGRAM_TOKEN}/getMe" \
  | sed -E 's/"token":"[^"]*"/"token":"<redacted>"/'
```

A healthy answer is `{"ok":true,"result":{...}}` with the bot's username. If it
says `401 Unauthorized`, the token is wrong or was revoked.

The same file is read by `thegan --check`, which validates the configuration
(token present, chat id well formed) without any network call. It does not test
the token against Telegram — that is what the `getMe` request above is for.
