#!/bin/sh
# Thegan installer — https://thegan.klauslochmann.com
#   curl -fsSL https://thegan.klauslochmann.com/install.sh | sh
# Env: THEGAN_VERSION (default: latest, e.g. v0.1.0), THEGAN_INSTALL_DIR (default: ~/.local/bin)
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
  if command -v sha256sum >/dev/null 2>&1; then got=$(sha256sum "$tmp/$name.tar.gz" | cut -d' ' -f1)
  else got=$(shasum -a 256 "$tmp/$name.tar.gz" | cut -d' ' -f1); fi
  [ "$want" = "$got" ] || { echo "thegan: checksum mismatch" >&2; exit 1; }
fi
tar xzf "$tmp/$name.tar.gz" -C "$tmp"
mkdir -p "$dir"
install -m 755 "$tmp/$name/thegan" "$dir/thegan"
echo "thegan: installed to $dir/thegan"
case ":$PATH:" in *":$dir:"*) ;; *) echo "thegan: add $dir to your PATH" ;; esac
echo "thegan: next — create ~/.config/thegan/env (see https://thegan.klauslochmann.com/docs.html) and run: thegan --serve"
