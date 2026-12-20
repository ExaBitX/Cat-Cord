#!/bin/sh
set -eu

REPO="ExaBitX/Cat-Cord"
INSTALL_DIR="${CATCORD_BIN_DIR:-$HOME/.local/bin}"

need() { command -v "$1" >/dev/null 2>&1 || { echo "Missing required command: $1" >&2; exit 1; }; }
need curl
need uname

os=$(uname -s 2>/dev/null | tr '[:upper:]' '[:lower:]')
arch=$(uname -m 2>/dev/null)
case "$os" in
  linux) os="linux" ;;
  darwin) os="macos" ;;
  *) echo "Unsupported OS: $os (this installer supports Linux/macOS; Windows: download the .exe from Releases)" >&2; exit 1 ;;
esac
case "$arch" in
  x86_64|amd64) arch="x64" ;;
  aarch64|arm64) arch="arm64" ;;
  *) echo "Unsupported architecture: $arch" >&2; exit 1 ;;
esac

api="https://api.github.com/repos/${REPO}/releases/latest"
echo "Fetching latest Cat-Cord release..."
json=$(curl -fsSL "$api") || { echo "Failed to fetch release info from GitHub." >&2; exit 1; }
tag=$(printf '%s' "$json" | grep -o '"tag_name": *"[^"]*"' | head -n1 | sed 's/.*"\([^"]*\)"$/\1/')
[ -n "$tag" ] || { echo "Could not determine latest release tag." >&2; exit 1; }
echo "Latest release: $tag"

mkdir -p "$INSTALL_DIR"
tmpdir=$(mktemp -d 2>/dev/null || mktemp -d -t catcord)
trap 'rm -rf "$tmpdir"' EXIT INT TERM

download() {
  name="$1"
  url="https://github.com/${REPO}/releases/download/${tag}/${name}"
  echo "Downloading $name..."
  curl -fL --progress-bar -o "$tmpdir/$name" "$url"
}

patcher="catcord-patch-${os}-${arch}"
installer="catcord-installer-${os}-${arch}"
download "$patcher"
download "$installer"

install -m 755 "$tmpdir/$patcher" "$INSTALL_DIR/catcord-patch"
install -m 755 "$tmpdir/$installer" "$INSTALL_DIR/catcord-installer"

echo
echo "Installed:"
echo "  $INSTALL_DIR/catcord-patch"
echo "  $INSTALL_DIR/catcord-installer"
echo
case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *) echo "NOTE: $INSTALL_DIR is not in PATH. Add it with:"; echo "  export PATH=\"$INSTALL_DIR:\$PATH\""; echo ;;
esac
echo "Run the GUI installer:"
echo "  $INSTALL_DIR/catcord-installer"
