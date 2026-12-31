#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

echo "Cross-compiling TinCan release binary for Windows (x86_64-pc-windows-gnu)..."
cargo build --release --target x86_64-pc-windows-gnu -p tincan-app --bin tincan

STAGE="$ROOT/dist/staging-windows/TinCan"
rm -rf "$STAGE"
mkdir -p "$STAGE"

cp "$ROOT/target/x86_64-pc-windows-gnu/release/tincan.exe" "$STAGE/TinCan.exe"

cat > "$STAGE/README.txt" <<'EOF'
TinCan — Private Tailscale Chat & Unlimited File Sharing
========================================================

Quick Start:
1. Double-click TinCan.exe to launch (no installation required).
2. If Tailscale isn't installed yet, TinCan will guide you through setting it up.
3. Click + to connect with friends on your Tailscale network or paste an invite code.

Note: If Windows SmartScreen asks about an unrecognized app (because this open-source
build is unsigned), click "More info" -> "Run anyway".
EOF

mkdir -p "$ROOT/dist"
(cd "$ROOT/dist/staging-windows" && python3 -c "
import os, zipfile
with zipfile.ZipFile('$ROOT/dist/TinCan-Windows-x86_64.zip', 'w', zipfile.ZIP_DEFLATED) as zf:
    for root, _, files in os.walk('TinCan'):
        for f in files:
            full = os.path.join(root, f)
            zf.write(full, full)
")
cp "$STAGE/TinCan.exe" "$ROOT/dist/TinCan-Windows-x86_64.exe"
rm -rf "$ROOT/dist/staging-windows"
echo "Created $ROOT/dist/TinCan-Windows-x86_64.exe and $ROOT/dist/TinCan-Windows-x86_64.zip"
