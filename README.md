# wlcast-client

Cross-platform native desktop client (`wlcast`) for [wlcast](https://github.com/wlcast/wlcast) built on `wlcast-core`, `winit`, `wgpu`, and `softbuffer`.

## Ecosystem

| Repository | Role |
|---|---|
| [`wlcast/wlcast`](https://github.com/wlcast/wlcast) | Core protocol, atlas packer, `iroh` / WebRTC transport, client engine & UniFFI SDK |
| [`wlcast/wlcast-server`](https://github.com/wlcast/wlcast-server) | Linux Wayland / XWayland / X11 streaming server (`wlcast-server`) |
| [`wlcast/wlcast-client`](https://github.com/wlcast/wlcast-client) | **This repo** — Cross-platform desktop client (`wlcast`) |
| [`wlcast/wlcast.github.io`](https://wlcast.github.io/) | Project website & interactive architecture demo |

## Quick Start

```bash
# Connect via WebRTC signaling server
cargo run --release -- 127.0.0.1:9000 --token secret

# Connect via iroh QUIC P2P / Relay ticket (auto-detected)
cargo run --release -- "wlcast-iroh:..."

# Connect via iroh with a custom relay or LAN-only mode
cargo run --release -- "wlcast-iroh:..." --iroh-relay https://relay.example.com
cargo run --release -- "wlcast-iroh:..." --iroh-relay disabled
```

## License

MIT
