#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}"
APP_DIR="$DATA_DIR/applications"
ICON_DIR="$DATA_DIR/icons/hicolor/scalable/apps"

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"

install -m 0755 "$SCRIPT_DIR/wlcast" "$BIN_DIR/wlcast"
install -m 0644 "$SCRIPT_DIR/wlcast.desktop" "$APP_DIR/wlcast.desktop"
install -m 0644 "$SCRIPT_DIR/wlcast.svg" "$ICON_DIR/wlcast.svg"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$APP_DIR" || true
fi

echo "Installed wlcast to $BIN_DIR/wlcast"
echo "Desktop entry installed to $APP_DIR/wlcast.desktop"
echo "Make sure $BIN_DIR is in your PATH."
