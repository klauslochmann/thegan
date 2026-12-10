# Thegan skills

Packaged SKILL.md skills built from this repository.

## raspberry-pi-telegram-agent

Install and operate Thegan on a Raspberry Pi or any small Linux box, driven
from a Telegram bot. No scripts, markdown only.

```
raspberry-pi-telegram-agent/
├── SKILL.md
└── references/
    ├── telegram-bot-setup.md
    └── troubleshooting.md
```

### Packaging for a marketplace

The upload must be a ZIP with exactly one top-level folder, and the `name` in
the frontmatter must match that folder name:

```sh
cd ~/thegan/skills
zip -r raspberry-pi-telegram-agent.zip raspberry-pi-telegram-agent \
  -x '.*' -x '__MACOSX/*'
unzip -l raspberry-pi-telegram-agent.zip
```

`unzip -l` must show `raspberry-pi-telegram-agent/SKILL.md` at the top, not
`SKILL.md` alone and not a double-nested folder.

### Local use without a marketplace

Agents that read the SKILL.md standard load a skill from a directory. Copy or
symlink the folder into the agent's skills directory, for example:

```sh
# Claude Code
ln -s ~/thegan/skills/raspberry-pi-telegram-agent ~/.claude/skills/raspberry-pi-telegram-agent

# OpenClaw
ln -s ~/thegan/skills/raspberry-pi-telegram-agent ~/.openclaw/skills/raspberry-pi-telegram-agent
```

The folder name must match `name:` in the frontmatter exactly, lowercase with
hyphens only.

### Before publishing

- No secrets in any file; the skill only references paths where secrets live.
- The install command in the skill is the same one the README documents.
- Re-read `SKILL.md` after any change to the installer, the unit file or the
  environment variables; stale instructions are worse than none.
