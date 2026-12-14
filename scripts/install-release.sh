#!/usr/bin/env bash
set -euo pipefail

# One-line binary installer for agent-bus (downloads signed macOS universal release from GitHub).
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/theabecaster/agent-bus/main/scripts/install-release.sh | sh

REPO="theabecaster/agent-bus"
BIN_DIR="${AGENT_BUS_BIN_DIR:-$HOME/.local/bin}"
OS="$(uname -s)"

if [[ "$OS" != "Darwin" ]]; then
  echo "Prebuilt universal binaries are currently published for macOS." >&2
  echo "On Linux, clone and build from source: git clone https://github.com/$REPO && cd agent-bus && ./install.sh" >&2
  exit 1
fi

TAG="${AGENT_BUS_VERSION:-$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)}"
if [[ -z "$TAG" ]]; then
  echo "error: could not resolve latest release tag from GitHub" >&2
  exit 1
fi

URL="https://github.com/$REPO/releases/download/$TAG/agent-bus-${TAG}-macos-universal.tar.gz"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "==> Downloading agent-bus $TAG (macOS universal, signed)..."
curl -fL "$URL" -o "$TMP_DIR/agent-bus.tar.gz"
tar -xzf "$TMP_DIR/agent-bus.tar.gz" -C "$TMP_DIR"

mkdir -p "$BIN_DIR"
install -m 0755 "$TMP_DIR/agent-bus-${TAG}-macos-universal/agent-bus" "$BIN_DIR/agent-bus"
ln -sf "$BIN_DIR/agent-bus" "$BIN_DIR/agent-bus-mcp"
ln -sf "$BIN_DIR/agent-bus" "$BIN_DIR/agent-bus-wait"
ln -sf "$BIN_DIR/agent-bus" "$BIN_DIR/agent-bus-ui"

echo "==> Installed to $BIN_DIR"
if [[ ":${PATH}:" != *":${BIN_DIR}:"* ]]; then
  echo "Add to PATH: export PATH=\"$BIN_DIR:\$PATH\""
fi

echo "==> Launching agent-bus UI for onboarding..."
exec "$BIN_DIR/agent-bus" ui --open
