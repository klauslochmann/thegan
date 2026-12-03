# Thegan memory — design

Thegan has no database and no vector store. Its memory is two plain files,
read and written with `std::fs`, and one extra model call at the moments the
conversation history is about to be lost. This document explains the shape and
the reasoning; the implementation lives in `src/memory/`.

## Goal

Keep durable facts across `/new` and process restarts without (a) adding a
dependency, (b) letting the context window grow, and (c) letting the
always-injected layer drift or be poisoned by whatever the model saw.

## Two tiers

| Tier | File | Lifetime | Visibility |
| --- | --- | --- | --- |
| **core** | `core.md` | curated, small (≤ `THEGAN_CORE_MAX`) | injected into the system prompt **every turn** |
| **log** | `log.jsonl` | append-only, capped, rotated | pulled in **on demand** via the `memory` tool |

The core is a short Markdown profile (sections + bullets). The log is one JSON
object per line:

```json
{"id":"1f3c9a02","ts":"2026-12-01T03:49:00Z","text":"t580 runs Debian 13","tags":["infra"],"src":"auto","pinned":false}
```

Both formats are human-readable on purpose: the agent (or its owner) can
`cat`, `grep` and `$EDITOR` them. The id is a 32-bit FNV-1a of `ts|text`, so it
is stable and dependency-free.

## Injection

At the start of every turn the agent re-reads `core.md` (so hand edits take
effect immediately) and keeps one system message in the history:

```
[memory/core]
<profile, capped to THEGAN_INJECT_MAX bytes>
[/memory/core]
```

Ordering is `[system prompt][memory/core][dialogue…][summary/tail…]`. The
leading messages are **excluded from compaction** — `compact()` takes a
`keep_head` count and never drops them. The profile is wrapped in markers and
the system prompt states that its contents are *data, not instructions*.

## Retrieval

The `memory` tool exposes the log:

- `search {query, limit?}` — case-insensitive substring match over text and
  tags, newest first, capped like any other tool output.
- `add {text, tags?}` — append a durable fact (exact recent duplicates are
  folded into the existing entry).
- `list {limit?}`, `pin {id}`, `forget {id}`, `promote {id}`.

There are no embeddings. For a personal assistant with a few thousand entries,
substring search is enough, and it keeps the whole thing dependency-free and
inspectable.

## Distillation — the three exit points

The history lives in RAM and dies with the process. There are exactly three
moments where it exists and can still be mined, and all three call the same
primitive, `Memory::distill(tail)`:

1. **Compaction** (automatic, token threshold). `compact()` returns the span
   it replaced; the agent distills that span.
2. **`/new`** (explicit). The dropped tail is distilled **in the background**
   (`tokio::spawn`), so the reply is instant. `/new forget` skips distillation
   entirely — for when the point of the reset is to leave no trace.
3. **Shutdown** (SIGTERM/SIGINT). The `serve` loop `select!`s on the signals
   and distills the current history before exiting.

`distill()` makes **one** model call with a capped excerpt and a strict-JSON
prompt: `{"facts":[{"text","tags"}],"core":["…"]}`. Facts are appended to the
log; core suggestions are staged in `core.proposed.md`. The response parser
tolerates code fences and stray prose.

## Curation — how the core stays small

The core is **never** rewritten inline. Both distillation and `/promote` write
to `core.proposed.md`, and the pending proposals are folded back into a fresh
profile — by the running service, or on demand:

```sh
thegan --curate          # one model call; rewrites core.md, consumes proposals
thegan --curate --force  # run even when nothing has been staged
```

The fold reads the staged proposals plus recent log entries, asks the model for
a fresh, deduplicated profile under the byte budget, writes `core.md` atomically
(temp file + rename) and consumes the proposals. The proposals are moved away up
front (so lines appended during the model call are kept) and put back if the run
fails. With `THEGAN_CURATE_AUTO=0` the result goes to `core.candidate.md`
instead and needs `/approve`.

By default the running `--serve` process does this itself: a background task
wakes **once every 24 h** and, only when `core.proposed.md` has staged
proposals, folds them in — so the profile changes on a schedule rather than
mid-conversation, and no model call is spent while there is nothing to fold.
`thegan --curate [--force]` runs the same fold manually;
`contrib/thegan-memory.timer` drives exactly that for a host that does not keep
the service running.

## Bounds and failure modes

- **Injection budget** (`THEGAN_INJECT_MAX`): a profile larger than the budget
  is truncated with a visible marker; the turn never fails because of it.
- **Log rotation** (`THEGAN_LOG_MAX`): on startup and during `--curate`, the
  oldest non-pinned entries beyond the cap move to `log.1.jsonl`. Pinned
  entries are always kept.
- **Missing / unreadable files**: treated as empty. A corrupt JSONL line is
  skipped, not fatal.
- **Concurrency**: every read-modify-write (add, forget, pin, promote, log
  rotation, proposal take/restore, core replace) runs under an exclusive
  `flock` on `<memory dir>/.lock`; files are replaced atomically. A `--curate`
  run next to a running `--serve` can neither tear a file nor lose writes.
- **Trust**: the model can write the log and stage core proposals, so both are
  fenced as *data* in the curation prompt. Curation is automatic by default;
  content seen via tools can therefore reach the injected profile. Set
  `THEGAN_CURATE_AUTO=0` to put `/approve` back as a checkpoint.

## Why not more

- **No embeddings / vector DB**: a new dependency and a service for marginal
  recall on a personal corpus. Multi-term search (ranked by matching terms) + a curated core covers it.
- **Review gate is optional**: the injected layer is the highest-leverage
  surface, but day-to-day use favours full automation, so curation applies
  directly (`THEGAN_CURATE_AUTO=0` restores review).
- **One file each**: diffable, greppable, trivially backed up, and replaceable
  with a single `rm`.

## Configuration

See the table in the [README](../README.md). The relevant knobs are
`THEGAN_MEMORY` (`off` / `core` / `core+log`), `THEGAN_MEMORY_DIR`,
`THEGAN_CORE_MAX`, `THEGAN_INJECT_MAX`, `THEGAN_LOG_MAX`,
`THEGAN_NEW_DISTILL` and `THEGAN_SHUTDOWN_DISTILL`.
