# wlcast-client

Cross-platform native desktop client (`wlcast` / `wlcast-gui`) for [wlcast](https://github.com/wlcast/wlcast) built on `wlcast-core`, `winit`, `wgpu`, and `softbuffer`.

## Features

- **Native Seamless Windows**: Every remote Linux Wayland/XWayland/X11 window renders as a real OS window with HiDPI scaling, hardware H.264 decoding (`VideoToolbox` on macOS, `MediaFoundation` on Windows, `OpenH264` fallback), and `wgpu` / `softbuffer` presentation.
- **Cross-Platform System Tray & Session Manager**:
  - **Windows & macOS**: Native system tray / menu bar (`tray-icon`) with running app controls, remote `.desktop` app launcher, `Open Links Locally` toggle, reconnect, and remote SNI tray icon forwarding.
  - **Linux**: Pure-Rust D-Bus StatusNotifierItem (`ksni`, zero GTK/libappindicator C dependencies).
- **Ergonomic CLI & Persistent Profiles**: Positional `<ticket-or-host:port>`, `--profile`, `--save-profile`, `--list-profiles`, persisted to the standard OS config directory (`0600` on Unix).
- **Desktop Integration**: Bidirectional text & image clipboard, native desktop notifications (Windows / macOS Notification Center / Linux `notify-send`), local browser URL opening, and macOS `Cmd ↔ Ctrl` shortcut mapping (enabled by default on macOS, toggleable via CLI or menu bar).

## Ecosystem

| Repository | Role |
|---|---|
| [`wlcast/wlcast`](https://github.com/wlcast/wlcast) | Core protocol, atlas packer, `iroh` / WebRTC transport, client engine & UniFFI SDK |
| [`wlcast/wlcast-server`](https://github.com/wlcast/wlcast-server) | Linux Wayland / XWayland / X11 streaming server (`wlcast-server`) |
| [`wlcast/wlcast-client`](https://github.com/wlcast/wlcast-client) | **This repo** — Cross-platform desktop client (`wlcast` / `wlcast-gui`) |
| [`wlcast/wlcast-apple`](https://github.com/wlcast/wlcast-apple) | Native SwiftUI + VideoToolbox macOS/iOS client |
| [`wlcast/wlcast-android`](https://github.com/wlcast/wlcast-android) | Native Kotlin + Jetpack Compose + MediaCodec Android client |
| [`wlcast/wlcast.github.io`](https://wlcast.github.io/) | Project website & interactive architecture demo |

## Quick Start

```bash
# Connect via WebRTC signaling server
wlcast 127.0.0.1:9000 --token secret

# Connect via iroh QUIC P2P / Relay ticket (auto-detected)
wlcast "wlcast-iroh:..."

# Save a named profile and reconnect later with one flag
wlcast "wlcast-iroh:..." --mic --save-profile home
wlcast --profile home
wlcast --list-profiles

# Custom iroh relay or LAN-only mode
wlcast "wlcast-iroh:..." --iroh-relay https://relay.example.com
wlcast "wlcast-iroh:..." --iroh-relay disabled

# Choose H.264 decoder explicitly (auto | videotoolbox | mf | openh264)
wlcast 127.0.0.1:9000 --decoder auto

# Disable macOS Cmd <-> Ctrl swap if you want raw Super key
wlcast --profile home --no-macos-cmd-as-ctrl
```

## Prebuilt Releases

Download from [GitHub Releases](https://github.com/wlcast/wlcast-client/releases):

- **Windows (`x86_64`)**: `wlcast-windows-x86_64.zip` contains both `wlcast.exe` (CLI) and `wlcast-gui.exe` (no console window, shows native error dialogs).
- **macOS (`arm64`)**: `wlcast-macos-arm64.app.zip` (`wlcast.app` bundle with Retina HiDPI `Info.plist`) and standalone `wlcast-macos-arm64` CLI binary.
- **Linux (`x86_64`)**: `wlcast-linux-x86_64.tar.gz` (run `./install.sh` to install `~/.local/bin/wlcast`, `.desktop` entry, and SVG icon) or standalone `wlcast-linux-x86_64`.

## License

MIT
