#!/usr/bin/env bash
set -euo pipefail

# Build, codesign (Developer ID Application + Hardened Runtime), optionally notarize,
# and package macOS universal (arm64 + x86_64) release artifacts for GitHub Releases.
#
# Usage:
#   ./scripts/release.sh [version]
#
# Optional env vars:
#   SIGN_IDENTITY   - codesign identity (auto-detects "Developer ID Application" if unset)
#   NOTARY_PROFILE  - xcrun notarytool keychain profile name (enables notarization + stapling)

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="${1:-v$(awk -F'"' '/^version =/{print $2; exit}' "$REPO_DIR/Cargo.toml")}"
DIST_DIR="$REPO_DIR/dist/$VERSION"

if ! command -v cargo >/dev/null 2>&1; then
  if command -v rustup >/dev/null 2>&1; then
    export PATH="$(dirname "$(rustup which cargo)"):$PATH"
  else
    echo "error: cargo not found" >&2
    exit 1
  fi
fi

SIGN_IDENTITY="${SIGN_IDENTITY:-$(security find-identity -v -p codesigning | awk -F'"' '/Developer ID Application/{print $2; exit}')}"
if [[ -z "$SIGN_IDENTITY" ]]; then
  echo "error: no 'Developer ID Application' signing identity found in Keychain." >&2
  echo "Set SIGN_IDENTITY explicitly or install a Developer ID Application cert." >&2
  exit 1
fi

echo "==> Release: $VERSION"
echo "==> Signing identity: $SIGN_IDENTITY"

rm -rf "$DIST_DIR"
mkdir -p "$DIST_DIR"

echo "==> Running release tests..."
cargo test --release --manifest-path "$REPO_DIR/Cargo.toml"

echo "==> Building universal macOS binary (aarch64 + x86_64)..."
cargo build --release --target aarch64-apple-darwin --manifest-path "$REPO_DIR/Cargo.toml"
cargo build --release --target x86_64-apple-darwin --manifest-path "$REPO_DIR/Cargo.toml"

UNIVERSAL_BIN="$DIST_DIR/agent-bus"
lipo -create \
  "$REPO_DIR/target/aarch64-apple-darwin/release/agent-bus" \
  "$REPO_DIR/target/x86_64-apple-darwin/release/agent-bus" \
  -output "$UNIVERSAL_BIN"
chmod 0755 "$UNIVERSAL_BIN"

echo "==> Signing standalone universal binary..."
codesign --force --options runtime --timestamp --sign "$SIGN_IDENTITY" "$UNIVERSAL_BIN"
codesign --verify --strict --verbose=2 "$UNIVERSAL_BIN"

# Generate minimalist macOS .icns icon cleanly via CoreGraphics/sips (no external tools).
ICONSET_DIR="$DIST_DIR/AgentBus.iconset"
mkdir -p "$ICONSET_DIR"
/usr/bin/swift - "$ICONSET_DIR" <<'SWIFT'
import AppKit
import Foundation

let outDir = CommandLine.arguments[1]
let sizes: [(Int, String)] = [
    (16, "icon_16x16.png"), (32, "icon_16x16@2x.png"),
    (32, "icon_32x32.png"), (64, "icon_32x32@2x.png"),
    (128, "icon_128x128.png"), (256, "icon_128x128@2x.png"),
    (256, "icon_256x256.png"), (512, "icon_256x256@2x.png"),
    (512, "icon_512x512.png"), (1024, "icon_512x512@2x.png"),
]

for (px, name) in sizes {
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px,
        bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
        colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
    )!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    let rect = NSRect(x: 0, y: 0, width: px, height: px)
    let pad = CGFloat(px) * 0.08
    let card = rect.insetBy(dx: pad, dy: pad)
    let radius = card.width * 0.23
    let bgPath = NSBezierPath(roundedRect: card, xRadius: radius, yRadius: radius)
    let grad = NSGradient(
        starting: NSColor(calibratedRed: 0.486, green: 0.525, blue: 1.0, alpha: 1.0),
        ending: NSColor(calibratedRed: 0.345, green: 0.369, blue: 0.894, alpha: 1.0)
    )!
    grad.draw(in: bgPath, angle: -45)

    // Minimalist live bridge arrow mark
    let strokeW = CGFloat(px) * 0.078
    let arrow = NSBezierPath()
    arrow.lineCapStyle = .round
    arrow.lineJoinStyle = .round
    arrow.lineWidth = strokeW
    let cy = CGFloat(px) * 0.5
    arrow.move(to: NSPoint(x: CGFloat(px) * 0.30, y: cy))
    arrow.line(to: NSPoint(x: CGFloat(px) * 0.70, y: cy))
    arrow.move(to: NSPoint(x: CGFloat(px) * 0.52, y: CGFloat(px) * 0.68))
    arrow.line(to: NSPoint(x: CGFloat(px) * 0.70, y: cy))
    arrow.line(to: NSPoint(x: CGFloat(px) * 0.52, y: CGFloat(px) * 0.32))
    NSColor.white.setStroke()
    arrow.stroke()

    NSGraphicsContext.restoreGraphicsState()
    let data = rep.representation(using: .png, properties: [:])!
    try data.write(to: URL(fileURLWithPath: "\(outDir)/\(name)"))
}
SWIFT

ICNS_PATH="$DIST_DIR/AgentBus.icns"
iconutil -c icns "$ICONSET_DIR" -o "$ICNS_PATH"
rm -rf "$ICONSET_DIR"

# Build pure Mach-O AgentBus.app bundle (no shell scripts inside Contents/MacOS).
APP_DIR="$DIST_DIR/AgentBus.app"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
cp "$UNIVERSAL_BIN" "$APP_DIR/Contents/MacOS/agent-bus"
cp "$ICNS_PATH" "$APP_DIR/Contents/Resources/AgentBus.icns"
rm -f "$ICNS_PATH"

SHORT_VER="${VERSION#v}"
cat > "$APP_DIR/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>AgentBus</string>
  <key>CFBundleDisplayName</key>
  <string>AgentBus</string>
  <key>CFBundleIdentifier</key>
  <string>dev.agentbus.app</string>
  <key>CFBundleShortVersionString</key>
  <string>${SHORT_VER}</string>
  <key>CFBundleVersion</key>
  <string>${SHORT_VER}</string>
  <key>CFBundleExecutable</key>
  <string>agent-bus</string>
  <key>CFBundleIconFile</key>
  <string>AgentBus</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>LSUIElement</key>
  <true/>
</dict>
</plist>
PLIST

echo "==> Signing AgentBus.app..."
codesign --force --deep --options runtime --timestamp --sign "$SIGN_IDENTITY" "$APP_DIR"
codesign --verify --deep --strict --verbose=2 "$APP_DIR"

# Package 1: AgentBus.app zip (ditto preserves macOS signatures & extended attributes cleanly)
APP_ZIP="$DIST_DIR/AgentBus-${VERSION}-macos-universal.zip"
ditto -c -k --keepParent "$APP_DIR" "$APP_ZIP"

# Package 2: Drag-and-drop DMG (AgentBus.app + /Applications symlink)
DMG_STAGE="$DIST_DIR/dmg-stage"
DMG_PATH="$DIST_DIR/AgentBus-${VERSION}-macos-universal.dmg"
mkdir -p "$DMG_STAGE"
cp -R "$APP_DIR" "$DMG_STAGE/AgentBus.app"
ln -s /Applications "$DMG_STAGE/Applications"
hdiutil create -volname "AgentBus" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DMG_PATH" >/dev/null
rm -rf "$DMG_STAGE"
codesign --force --timestamp --sign "$SIGN_IDENTITY" "$DMG_PATH"

# Package 3: CLI tarball (signed universal binary + README + LICENSE)
TAR_STAGE="$DIST_DIR/agent-bus-${VERSION}-macos-universal"
TAR_PATH="$DIST_DIR/agent-bus-${VERSION}-macos-universal.tar.gz"
mkdir -p "$TAR_STAGE"
cp "$UNIVERSAL_BIN" "$TAR_STAGE/agent-bus"
cp "$REPO_DIR/README.md" "$REPO_DIR/LICENSE" "$TAR_STAGE/"
tar -czf "$TAR_PATH" -C "$DIST_DIR" "agent-bus-${VERSION}-macos-universal"
rm -rf "$TAR_STAGE"

# Optional Apple Notarization + Stapling when NOTARY_PROFILE is configured.
if [[ -n "${NOTARY_PROFILE:-}" ]]; then
  echo "==> Submitting DMG for Apple notarization (profile: $NOTARY_PROFILE)..."
  xcrun notarytool submit "$DMG_PATH" --keychain-profile "$NOTARY_PROFILE" --wait
  xcrun stapler staple "$DMG_PATH"
  xcrun notarytool submit "$APP_ZIP" --keychain-profile "$NOTARY_PROFILE" --wait
  xcrun stapler staple "$APP_DIR"
  ditto -c -k --keepParent "$APP_DIR" "$APP_ZIP"
  echo "==> Notarized and stapled!"
else
  echo "==> Signed with Developer ID Application (Hardened Runtime)."
  echo "    Tip: to also Apple-notarize & staple, store credentials once:"
  echo "      xcrun notarytool store-credentials agent-bus-notary --apple-id <you> --team-id <team> --password <app-specific-pw>"
  echo "    then run: NOTARY_PROFILE=agent-bus-notary ./scripts/release.sh $VERSION"
fi

# Generate SHA256SUMS.txt
(
  cd "$DIST_DIR"
  shasum -a 256 \
    "AgentBus-${VERSION}-macos-universal.dmg" \
    "AgentBus-${VERSION}-macos-universal.zip" \
    "agent-bus-${VERSION}-macos-universal.tar.gz" > SHA256SUMS.txt
)

rm -f "$UNIVERSAL_BIN"
echo "==> Artifacts ready in $DIST_DIR:"
ls -lh "$DIST_DIR"
cat "$DIST_DIR/SHA256SUMS.txt"
