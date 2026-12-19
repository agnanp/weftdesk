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
