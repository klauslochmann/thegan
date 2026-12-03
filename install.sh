#!/bin/sh
# Thegan installer — https://thegan.klauslochmann.com
#   curl -fsSL https://thegan.klauslochmann.com/install.sh | sh
# Env: THEGAN_VERSION (default: latest, e.g. v0.1.0)
#      THEGAN_INSTALL_DIR (default: ~/.local/bin)
#      THEGAN_ALLOW_UNVERIFIED=1 (only if the release has no .sha256 asset)
set -eu
REPO="klauslochmann/thegan"
os=$(uname -s); arch=$(uname -m)
case "$os" in
  Linux)  os_t="unknown-linux-musl" ;;
  Darwin) os_t="apple-darwin" ;;
  *) echo "thegan: unsupported OS: $os" >&2; exit 1 ;;
esac
case "$arch" in
  x86_64|amd64)  arch_t="x86_64" ;;
  aarch64|arm64) arch_t="aarch64" ;;
  armv7l|armv7|armv6l) arch_t="armv7"; [ "$os" = Linux ] && os_t="unknown-linux-musleabihf" ;;
  *) echo "thegan: unsupported architecture: $arch" >&2; exit 1 ;;
esac
target="${arch_t}-${os_t}"
dir="${THEGAN_INSTALL_DIR:-$HOME/.local/bin}"
if [ -n "${THEGAN_VERSION:-}" ]; then
  base="https://github.com/$REPO/releases/download/$THEGAN_VERSION"
else
  base="https://github.com/$REPO/releases/latest/download"
fi
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
name="thegan-$target"
echo "thegan: downloading $name ..."
curl -fsSL "$base/$name.tar.gz" -o "$tmp/$name.tar.gz"
if curl -fsSL "$base/$name.tar.gz.sha256" -o "$tmp/sum" 2>/dev/null; then
  want=$(cut -d' ' -f1 "$tmp/sum")
  case "$want" in
    *[!0-9a-fA-F]*|'') echo "thegan: malformed checksum file" >&2; exit 1 ;;
  esac
  [ "${#want}" -eq 64 ] || { echo "thegan: malformed checksum file" >&2; exit 1; }
  if command -v sha256sum >/dev/null 2>&1; then got=$(sha256sum "$tmp/$name.tar.gz" | cut -d' ' -f1)
  elif command -v shasum >/dev/null 2>&1; then got=$(shasum -a 256 "$tmp/$name.tar.gz" | cut -d' ' -f1)
  else echo "thegan: no SHA-256 tool found (need sha256sum or shasum)" >&2; exit 1; fi
  [ "$want" = "$got" ] || { echo "thegan: checksum mismatch" >&2; exit 1; }
  echo "thegan: checksum verified"
elif [ "${THEGAN_ALLOW_UNVERIFIED:-0}" = "1" ]; then
  echo "thegan: WARNING: checksum file unavailable, installing unverified (THEGAN_ALLOW_UNVERIFIED=1)" >&2
else
  echo "thegan: checksum file unavailable, refusing to install" >&2
  echo "thegan: set THEGAN_ALLOW_UNVERIFIED=1 to override (not recommended)" >&2
  exit 1
fi
tar xzf "$tmp/$name.tar.gz" -C "$tmp"
mkdir -p "$dir"
install -m 755 "$tmp/$name/thegan" "$dir/thegan"
echo "thegan: installed to $dir/thegan"
# On systemd hosts place the user unit and an env template so the documented
# quickstart works end to end. Existing units and env files are never touched.
if [ "$os" = Linux ] && command -v systemctl >/dev/null 2>&1; then
  unitdir="$HOME/.config/systemd/user"
  if [ ! -e "$unitdir/thegan.service" ]; then
    mkdir -p "$unitdir"
    # Quoted heredoc: nothing in the unit may be evaluated by the installer.
    # @INSTALL_DIR@ is substituted below so paths with spaces stay intact.
    cat > "$unitdir/thegan.service" <<'EOF'
[Unit]
Description=Thegan — minimal Telegram agent
After=network-online.target
Wants=network-online.target

[Service]
EnvironmentFile=%h/.config/thegan/env
WorkingDirectory=%h
EOF
    # printf keeps the install path literal, even if it contains spaces or
    # characters that would be special in a sed replacement.
    printf 'ExecStart="%s/thegan" --serve\n' "$dir" >> "$unitdir/thegan.service"
    cat >> "$unitdir/thegan.service" <<'EOF'
Restart=always
RestartSec=3
# spawn jobs call setsid() and live in their own session, but they stay in
# this unit's control group. The default KillMode=control-group would kill
# them on every stop/restart, so a deploy would abort a running build or
# download. KillMode=process stops only the main PID and lets the jobs
# finish. Trade-off: `systemctl --user stop thegan` no longer stops jobs;
# use `spawn action=stop` (or kill the process group) for that.
KillMode=process

[Install]
WantedBy=default.target
EOF
    echo "thegan: systemd user unit installed ($unitdir/thegan.service)"
    echo "thegan: enable it with: systemctl --user daemon-reload && loginctl enable-linger \$USER && systemctl --user enable --now thegan"
  fi
  cfgdir="$HOME/.config/thegan"
  if [ ! -e "$cfgdir/env" ] && [ ! -e "$cfgdir/env.example" ]; then
    mkdir -p "$cfgdir"
    cat > "$cfgdir/env.example" <<'EOF'
# Thegan configuration — copy to env in this directory, fill in, chmod 600.
# Full reference: https://thegan.klauslochmann.com/docs.html
TELEGRAM_TOKEN=
OPENROUTER_API_KEY=
# Your own Telegram chat id: message @userinfobot in Telegram; it replies with your id.
THEGAN_CHAT=
EOF
    chmod 600 "$cfgdir/env.example"
    echo "thegan: env template written to $cfgdir/env.example"
  fi
  if systemctl --user is-active --quiet thegan 2>/dev/null; then
    echo "thegan: a service is running with the old binary — apply the update with: systemctl --user restart thegan"
  fi
fi
case ":$PATH:" in *":$dir:"*) ;; *) echo "thegan: add $dir to your PATH" ;; esac
echo "thegan: next — fill ~/.config/thegan/env (template: env.example, see https://thegan.klauslochmann.com/docs.html) and run: thegan --serve"
