#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

echo "Building TinCan release binary for Linux (x86_64)..."
cargo build --release -p tincan-app --bin tincan

STAGE="$ROOT/dist/staging-linux/TinCan"
rm -rf "$STAGE"
mkdir -p "$STAGE"

cp "$ROOT/target/release/tincan" "$STAGE/tincan"
chmod +x "$STAGE/tincan"
cp "$ROOT/assets/tincan.png" "$STAGE/tincan.png"
cp "$ROOT/crates/tincan-app/linux/register-links" "$STAGE/register-links"
chmod +x "$STAGE/register-links"

cat > "$STAGE/install.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$HOME/.local/bin" "$HOME/.local/share/icons/hicolor/512x512/apps" "$HOME/.local/share/applications"

cp "$DIR/tincan" "$HOME/.local/bin/tincan"
chmod +x "$HOME/.local/bin/tincan"
cp "$DIR/tincan.png" "$HOME/.local/share/icons/hicolor/512x512/apps/tincan.png"

cat > "$HOME/.local/share/applications/tincan.desktop" <<DESKTOP
[Desktop Entry]
Name=TinCan
Comment=Private end-to-end encrypted chat and file sharing over Tailscale
Exec=$HOME/.local/bin/tincan %u
Icon=tincan
Terminal=false
Type=Application
Categories=Network;InstantMessaging;Chat;
MimeType=x-scheme-handler/tincan;
DESKTOP

if command -v xdg-mime >/dev/null 2>&1; then
    xdg-mime default tincan.desktop x-scheme-handler/tincan || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$HOME/.local/share/applications" || true
fi

echo "TinCan installed! Launch it from your app menu or run: tincan"
EOF
chmod +x "$STAGE/install.sh"

mkdir -p "$ROOT/dist"
tar -czf "$ROOT/dist/TinCan-Linux-x86_64.tar.gz" -C "$ROOT/dist/staging-linux" TinCan
rm -rf "$ROOT/dist/staging-linux"
echo "Created $ROOT/dist/TinCan-Linux-x86_64.tar.gz"
