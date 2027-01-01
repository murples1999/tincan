#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

ARCH="$(uname -m)"
if [ "$ARCH" = "arm64" ]; then
    ARCH_LABEL="AppleSilicon"
else
    ARCH_LABEL="Intel"
fi

echo "Building TinCan release binary for macOS ($ARCH_LABEL)..."
cargo build --release -p tincan-app --bin tincan

APP_DIR="$ROOT/dist/TinCan.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$ROOT/target/release/tincan" "$APP_DIR/Contents/MacOS/tincan"
chmod +x "$APP_DIR/Contents/MacOS/tincan"

# Generate AppIcon.icns from assets/tincan.png using macOS sips + iconutil
ICONSET="$ROOT/dist/TinCan.iconset"
rm -rf "$ICONSET"
mkdir -p "$ICONSET"
for sz in 16 32 128 256 512; do
    sips -z "$sz" "$sz" "$ROOT/assets/tincan.png" --out "$ICONSET/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    if [ "$sz2" -le 512 ]; then
        sips -z "$sz2" "$sz2" "$ROOT/assets/tincan.png" --out "$ICONSET/icon_${sz}x${sz}@2x.png" >/dev/null
    fi
done
iconutil -c icns "$ICONSET" -o "$APP_DIR/Contents/Resources/AppIcon.icns"
rm -rf "$ICONSET"

cat > "$APP_DIR/Contents/Info.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>TinCan</string>
    <key>CFBundleDisplayName</key>
    <string>TinCan</string>
    <key>CFBundleIdentifier</key>
    <string>dev.tincan.TinCan</string>
    <key>CFBundleVersion</key>
    <string>0.3.2</string>
    <key>CFBundleShortVersionString</key>
    <string>0.3.2</string>
    <key>CFBundleExecutable</key>
    <string>tincan</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleURLName</key>
            <string>TinCan Invite Link</string>
            <key>CFBundleURLSchemes</key>
            <array>
                <string>tincan</string>
            </array>
        </dict>
    </array>
</dict>
</plist>
EOF

# Ad-hoc sign so Apple Silicon Macs can launch cleanly
codesign --force --deep --sign - "$APP_DIR"

# Create drag-to-Applications DMG
DMG_STAGE="$ROOT/dist/dmg-stage"
rm -rf "$DMG_STAGE"
mkdir -p "$DMG_STAGE"
cp -R "$APP_DIR" "$DMG_STAGE/TinCan.app"
ln -s /Applications "$DMG_STAGE/Applications"

DMG_OUT="$ROOT/dist/TinCan-macOS-${ARCH_LABEL}.dmg"
rm -f "$DMG_OUT"
hdiutil create -volname "TinCan" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DMG_OUT"
rm -rf "$DMG_STAGE"

echo "Created $DMG_OUT"
