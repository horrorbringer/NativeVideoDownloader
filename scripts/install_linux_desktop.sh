#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"

echo "Building Native Video Downloader (release)..."
cd "$PROJECT_DIR"
cargo build --release

BIN_DIR="$HOME/.local/bin"
ICON_DIR="$HOME/.local/share/icons/hicolor/256x256/apps"
APP_DIR="$HOME/.local/share/applications"

mkdir -p "$BIN_DIR" "$ICON_DIR" "$APP_DIR"

cp "$PROJECT_DIR/target/release/native_video_downloader" "$BIN_DIR/native-video-downloader"
chmod +x "$BIN_DIR/native-video-downloader"
cp "$PROJECT_DIR/assets/app_icon.png" "$ICON_DIR/native-video-downloader.png"

cat > "$APP_DIR/native-video-downloader.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Native Video Downloader
Comment=Fast native video and audio downloader powered by Rust + Slint
Exec=$BIN_DIR/native-video-downloader
Icon=native-video-downloader
Terminal=false
Categories=Network;AudioVideo;Video;
StartupWMClass=native_video_downloader
EOF

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APP_DIR" || true
fi

echo "Installed Native Video Downloader to $BIN_DIR/native-video-downloader"
echo "Desktop entry created at $APP_DIR/native-video-downloader.desktop"
