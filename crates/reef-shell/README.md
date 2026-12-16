# reef-shell

The core of Reef's desktop app (R3.39, R3.41): its connection to the daemon, which needs-you-now items it notifies, its menu bar or tray and its `reef://` links. It builds and is tested on macOS and Linux, and has no UI toolkit; the Tauri app in `shell/` implements its `Platform` trait. See [docs/desktop.md](../../docs/desktop.md), [ADR 0093](../../docs/adr/0093-the-desktop-shell-and-raised-items.md) and [ADR 0121](../../docs/adr/0121-the-desktop-shell-on-linux.md).
