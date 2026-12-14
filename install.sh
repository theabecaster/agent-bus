#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${AGENT_BUS_BIN_DIR:-$HOME/.local/bin}"

# Prefer active rustup stable toolchain if `~/.cargo/bin/rustc` symlink is unavailable.
if ! command -v cargo >/dev/null 2>&1; then
  if command -v rustup >/dev/null 2>&1; then
    RUST_BIN="$(dirname "$(rustup which cargo)")"
    export PATH="$RUST_BIN:$PATH"
  else
    echo "error: Rust toolchain (cargo) not found. Install via https://rustup.rs" >&2
    exit 1
  fi
fi

echo "==> Building agent-bus (release)..."
cargo build --release --manifest-path "$REPO_DIR/Cargo.toml"

mkdir -p "$BIN_DIR"
install -m 0755 "$REPO_DIR/target/release/agent-bus" "$BIN_DIR/agent-bus"
ln -sf "$BIN_DIR/agent-bus" "$BIN_DIR/agent-bus-mcp"
ln -sf "$BIN_DIR/agent-bus" "$BIN_DIR/agent-bus-wait"
ln -sf "$BIN_DIR/agent-bus" "$BIN_DIR/agent-bus-ui"

echo "==> Installed binaries to $BIN_DIR:"
echo "    $BIN_DIR/agent-bus"
echo "    $BIN_DIR/agent-bus-mcp  -> agent-bus"
echo "    $BIN_DIR/agent-bus-wait -> agent-bus"
echo "    $BIN_DIR/agent-bus-ui   -> agent-bus"

if [[ ":${PATH}:" != *":${BIN_DIR}:"* ]]; then
  echo ""
  echo "NOTE: Add $BIN_DIR to your PATH (e.g. in ~/.zshrc or ~/.bashrc):"
  echo "  export PATH=\"$BIN_DIR:\$PATH\""
fi

echo ""
echo "==> Auto-configuring detected coding agent harnesses..."
"$BIN_DIR/agent-bus" setup "$@"
