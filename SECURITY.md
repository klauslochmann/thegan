# Security policy

## Reporting a vulnerability

Please report suspected vulnerabilities **privately** through GitHub's
[private vulnerability reporting](https://github.com/klauslochmann/thegan/security/advisories/new)
rather than opening a public issue.

Include the affected version, platform, reproduction steps and impact. Remove
bot tokens, provider keys, chat ids and personal data from logs. You should
receive an initial response within a few days; this is a small project, so
there is no formal SLA.

## Supported versions

Security fixes target the latest release. Please reproduce on the latest
version before reporting.

## Security model and its limits

Thegan is a personal agent, not a multi-tenant service or a sandbox.

- Every tool is always enabled. There is no per-tool permission layer.
- The only access boundary is the single Telegram chat configured in
  `THEGAN_CHAT` (or the deliberately unsafe `THEGAN_ALLOW_ANY=1` opt-out).
  Keep the bot token and provider keys private and the env file readable only
  by its owner.
- Tools run with the privileges of the Thegan process. The system prompt asks
  for confirmation before state changes, but a prompt is **not** a security
  boundary and does not make arbitrary commands safe.
- Networking is outbound-only Telegram long polling; no inbound port is
  required. Messages and any data the agent sends to a model provider leave
  your machine and are subject to that provider's terms.
- Attachments are written to the configured upload directory. Treat files,
  web pages and model output as untrusted input.
- Run Thegan only on a machine and in an account you are willing to let it
  inspect and modify. For a stronger boundary, use a dedicated unprivileged
  user, a container or a VM, and restrict its credentials and network access.

The web installer verifies the release checksum when the `.sha256` asset is
available. A missing checksum is refused by default; the
`THEGAN_ALLOW_UNVERIFIED=1` override disables that protection and should only
be used after verifying the download by another route.
