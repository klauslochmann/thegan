# Troubleshooting

Work top to bottom. Every check here is read-only.

## The service does not start

```sh
systemctl --user status thegan --no-pager
journalctl --user -u thegan -n 80 --no-pager
```

- `Failed to load environment files: No such file or directory` — the unit
  expects `~/.config/thegan/env`. The installer only writes `env.example`;
  copy it and fill it in.
- `missing or malformed THEGAN_CHAT` — the chat id is empty, has quotes, or is
  not a number. Negative ids (groups) are allowed.
- `TELEGRAM_TOKEN not set` — the variable is misspelled or the env file was not
  read (wrong path, wrong permissions, or no `EnvironmentFile=` line).
- `Unit thegan.service not found` — the unit lives in the user directory; run
  `systemctl --user daemon-reload` after any change, and check
  `~/.config/systemd/user/thegan.service` exists.

## The service stops when the SSH session ends

`loginctl enable-linger "$USER"` was not run, or was run after enabling. Run
it, then `systemctl --user restart thegan`. Verify with
`loginctl show-user "$USER" --property=Linger` → `Linger=yes`.

## The bot never answers

1. Is the process alive? `systemctl --user status thegan` and
   `ps -o pid,etime,rss,cmd -C thegan`.
2. Is the configuration complete? `thegan --check` validates the env file
   offline; for the token itself use the `getMe` request from
   [telegram-bot-setup.md](telegram-bot-setup.md) (`401` means wrong or revoked).
3. Is the message coming from the allowed chat? A message from any other chat
   is dropped silently, by design. Compare with `THEGAN_CHAT`.
4. Is the model key valid? An invalid or unfunded provider key shows up in the
   journal as an HTTP 401/402 from the provider, and the turn ends with an
   error instead of a reply.
5. Stale messages: Telegram keeps undelivered updates. Messages older than
   `THEGAN_MAX_AGE` (600 s default) are dropped, so a message sent while the
   service was down may never be answered. Send a new one.

## Replies are slow or the turn dies

- A local model on the same small box competes for CPU with the agent. Prefer a
  hosted provider on a Pi 3.
- `THEGAN_TURN_TIMEOUT` (300 s default) force-stops a stuck turn; raise it only
  if the provider is genuinely slow.
- Watch memory: the binary is small, but a large attachment or a long
  conversation can push a 1 GB Pi 3 into swap. `THEGAN_COMPACT_AT` lowers the
  point at which history is compacted.
- The status footer is the fastest diagnosis: provider, model, tokens and cost
  per turn. `unknown` cost means the provider reported none; `n/a` means the
  call used no tokens.

## Wrong architecture or missing binary

```sh
uname -m
file ~/.local/bin/thegan
```

Releases cover `x86_64`, `aarch64` and `armv7` (musl) on Linux, plus macOS.
`armv7l` on a 32-bit Raspberry Pi OS must get the armv7 build; if the installer
picked the wrong target, download the tarball for the exact target from the
GitHub releases page and verify the `.sha256` yourself. The binary is static,
so no Rust toolchain and no shared libraries are needed.

## A restart killed a running job

Units installed before `KillMode=process` was added kill the whole control
group on restart, taking background `spawn` jobs with them. Check the unit:

```sh
grep -n KillMode ~/.config/systemd/user/thegan.service
```

If the line is missing, adding `KillMode=process` under `[Service]` and running
`systemctl --user daemon-reload` fixes it. Trade-off: `systemctl --user stop
thegan` then no longer stops those jobs.

## Token was exposed

In BotFather: `/revoke` → pick the bot → copy the new token into
`~/.config/thegan/env` → `systemctl --user restart thegan`. Rotating the
provider key works the same way at the provider's dashboard.

## Updating

Re-run the installer, then `systemctl --user restart thegan`. The installer
never overwrites the unit or the env file, so an update cannot silently change
the configuration. Keep a copy of the previous binary if the user wants a
rollback path.
