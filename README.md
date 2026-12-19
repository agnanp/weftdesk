<p align="left">
  <img src="web/icon.svg" alt="Weftdesk logo" width="72" height="72" />
</p>

# Weftdesk

Your Linux desktop, right in your browser — on a laptop or your phone, from anywhere on your private Tailscale network.

No open ports, no relay servers, no client app to install. Just a single tiny host service and an installable web app built for both desktop and touchscreens.

## Requirements

- Linux desktop — works on **Wayland** (GNOME, KDE, Raspberry Pi OS `labwc`), **X11**, and login screens
- [Tailscale](https://tailscale.com/download) logged in on host and viewer

## Install

### Option 1: One-command install (Ubuntu / Debian / Raspberry Pi OS)

```bash
curl -fsSL https://raw.githubusercontent.com/agnanp/weftdesk/main/deploy/install.sh | bash
```

Downloads the `.deb` for your architecture (`amd64` or `arm64`), installs it, configures `/dev/uinput` (`uaccess`) and `tailscale serve`, prompts for an optional browser password, and starts `weftdesk.service`.

### Option 2: Build `.deb` locally

```bash
sudo apt update
sudo apt install -y build-essential cmake pkg-config nasm libstdc++-12-dev libdrm-dev libegl-dev libgles-dev libseccomp-dev libcap-dev

./deploy/build-deb.sh
sudo apt install ./dist/weftdesk_0.2.0_$(dpkg --print-architecture).deb
weftdesk-setup
```

### Option 3: Quick setup from source

```bash
./deploy/setup.sh
```

## Usage

1. Open the URL printed by setup (`https://<host>.<tailnet>.ts.net:7443`) in any browser on your tailnet.
2. **Android PWA:** Chrome menu (`⋮`) → **Install app** for fullscreen mode.
   - **Touch modes (Menu):** Trackpad (default, with double-tap & hold to drag), Point, or Drag.
   - **Gestures:** 2-finger pinch to zoom (100%–400%), 2-finger drag to pan (or scroll at 100%), 2-finger tap to right-click.
   - **Keyboard & Keys:** tap `⌨` for Android keyboard + special keys (`Ctrl`, `Alt`, `Super`, `Esc`, `Tab`, arrows), or **Paste** to type from clipboard.
3. **Password:** set during setup or change anytime via **Menu → Password** (stored as Argon2id hash in `~/.config/weftdesk/auth.json`, mode `0600`).
4. **Multiple hosts:** open **Menu → Hosts** (or `https://<host>.<tailnet>.ts.net:7443/hosts`) to auto-discover Weftdesk hosts on your tailnet, including previously seen offline hosts.
5. **File transfer:** open **Menu → Files** (or `https://<host>.<tailnet>.ts.net:7443/files`) to browse/search `$HOME`, download multi-GB files with native browser resume, upload multi-GB files with resumable chunked transfers, and create, rename, or delete folders.

## Useful Commands

```bash
systemctl --user status weftdesk.service       # check status
journalctl --user -u weftdesk.service -f       # view logs (set RUST_LOG=weftdesk=debug for verbose)
weftdesk-setup                                 # reconfigure Tailscale serve / password
```


---

## System Overview

Weftdesk is a single-binary Linux remote desktop and file-transfer host running behind `tailscale serve` on `127.0.0.1:7443`, serving an embedded vanilla HTML/JS/CSS PWA for desktop and mobile browsers.

## Subdirectories & System Boundaries

- `src`: [./src/README.md](./src/README.md) — Rust host service (`axum` HTTP/1.1 server, Tailscale + Argon2id auth, DRM/X11 capture, OpenH264 encoding, `str0m` WebRTC + `/dev/uinput`, Tailscale host discovery, and `$HOME`-confined file transfer/management).
- `web`: [./web/README.md](./web/README.md) — Embedded vanilla HTML/JS/CSS PWA (`/`, `/hosts`, `/files`, `manifest.webmanifest`, `sw.js`).
- `deploy`: [./deploy/README.md](./deploy/README.md) — `.deb` packaging, curl installer, `weftdesk-setup`, systemd user unit, and `/dev/uinput` udev rules.

## Global Invariants

- `#![forbid(unsafe_code)]` is enforced across the entire Rust crate (`src/main.rs`).
- All HTTP routes fail closed on `Tailscale-User-Login == WEFTDESK_ALLOW_USER`; all mutating routes require `Sec-Fetch-Site: same-origin`; protected APIs require a valid `weftdesk_session` cookie when password auth is enabled.
- File APIs are confined to canonical `$HOME`, deny `~/.config/weftdesk`, `~/.cache/weftdesk`, `~/.ssh`, `~/.gnupg` (and `auth::config_path` parent), block destructive operations on `$HOME` or denied ancestors, and operate independently of the single-viewer WebRTC session.
- `web/sw.js` registers no `fetch` handler so WebRTC signaling and file transfers bypass the service worker.

## Global Side Effects

- Binds `127.0.0.1:7443` (proxied via `tailscale serve`), binds a UDP socket on the Tailscale IPv4 address for WebRTC, and invokes `tailscale ip -4` / `tailscale status --json`.
- Opens kernel DRM/KMS or X11 display and `/dev/uinput` for screen capture and virtual input injection.
- Reads and writes `auth.json` (mode `0600`) and `known_hosts.json` under `~/.config/weftdesk`, stages resumable uploads under `~/.cache/weftdesk/uploads` (mode `0700`), and mutates user files under `$HOME` on explicit `/api/files/*` requests.

## System Verification

- Run: `cargo test`
