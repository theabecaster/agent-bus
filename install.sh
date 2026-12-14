#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${AGENT_BUS_BIN_DIR:-$HOME/.local/bin}"
HEADLESS=0

for arg in "$@"; do
  case "$arg" in
    --headless|--no-ui) HEADLESS=1 ;;
  esac
done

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

# On macOS, create a tiny native ~/Applications/AgentBus.app launcher so users can
# open the UI from Spotlight or Applications directly.
if [[ "$(uname -s)" == "Darwin" ]]; then
  APP_DIR="$HOME/Applications/AgentBus.app"
  mkdir -p "$APP_DIR/Contents/MacOS"
  cat > "$APP_DIR/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>AgentBus</string>
  <key>CFBundleDisplayName</key>
  <string>AgentBus</string>
  <key>CFBundleIdentifier</key>
  <string>dev.agentbus.ui</string>
  <key>CFBundleVersion</key>
  <string>0.1.0</string>
  <key>CFBundleExecutable</key>
  <string>AgentBus</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>LSUIElement</key>
  <true/>
</dict>
</plist>
PLIST
  cat > "$APP_DIR/Contents/MacOS/AgentBus" <<LAUNCHER
#!/usr/bin/env bash
export PATH="$BIN_DIR:\$PATH"
if lsof -iTCP:4747 -sTCP:LISTEN -t >/dev/null 2>&1; then
  open "http://127.0.0.1:4747"
  exit 0
fi
exec "$BIN_DIR/agent-bus" ui --open
LAUNCHER
  chmod +x "$APP_DIR/Contents/MacOS/AgentBus"
  echo "==> Installed macOS launcher: $APP_DIR"
fi

echo "==> Installed CLI & symlinks in $BIN_DIR"

if [[ "$HEADLESS" -eq 1 ]]; then
  "$BIN_DIR/agent-bus" setup
else
  echo "==> Opening agent-bus UI for onboarding & service management..."
  echo "    (Run './install.sh --headless' if you prefer CLI-only setup.)"
  exec "$BIN_DIR/agent-bus" ui --open
fi
