#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 2 ]; then
  echo "Usage: $0 <path-to-wlcast-binary> <output-dir>" >&2
  exit 1
fi

BIN_PATH="$1"
OUT_DIR="$2"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

APP_DIR="$OUT_DIR/wlcast.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$BIN_PATH" "$APP_DIR/Contents/MacOS/wlcast"
chmod +x "$APP_DIR/Contents/MacOS/wlcast"
cp "$SCRIPT_DIR/Info.plist" "$APP_DIR/Contents/Info.plist"

if command -v codesign >/dev/null 2>&1; then
  codesign --deep --force --sign - "$APP_DIR"
fi

echo "Packaged macOS app bundle: $APP_DIR"
