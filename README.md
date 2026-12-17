# taildesk

Clean-room Apache-2.0 remote desktop host for Linux (X11) over Tailscale and WebRTC (`str0m`, OpenH264, `x11rb`, `uinput`).

## Requirements

- Linux with an X11 session (Wayland-only sessions only expose XWayland windows)
- Tailscale logged in on host and viewer
- System build packages (Ubuntu / Raspberry Pi OS):

```bash
sudo apt update
sudo apt install -y build-essential cmake pkg-config nasm libstdc++-12-dev
```

## Quick Setup (Recommended)

```bash
./deploy/setup.sh
```

Installs and logs in to Tailscale if needed, builds `taildesk` if needed, detects your Tailscale login, sets up `/dev/uinput` (`uaccess`), configures `tailscale serve` (and `ufw` if active), starts the `systemd --user` service, and prints your `https://<host>.<tailnet>.ts.net:7443` URL.

## Manual Setup

### 1. Allow non-root `/dev/uinput` access

Uses `uaccess` instead of the `input` group so processes cannot sniff `/dev/input/event*`:

```bash
sudo cp deploy/99-taildesk-uinput.rules /etc/udev/rules.d/
sudo modprobe uinput
sudo udevadm control --reload-rules && sudo udevadm trigger
```

### 2. Build

```bash
cargo build --release
```

### 3. Expose over Tailscale and run

```bash
tailscale serve --bg --https=7443 http://127.0.0.1:7443

# If using ufw, allow WebRTC UDP on tailscale0
sudo ufw allow in on tailscale0 to any proto udp

TAILDESK_ALLOW_USER="you@example.com" ./target/release/taildesk
```

Open `https://<hostname>.<tailnet>.ts.net:7443` in a browser on your tailnet.

Set `RUST_LOG=taildesk=debug` for input/UDP diagnostics.

### 4. Optional: `systemd --user` service

Edit `TAILDESK_ALLOW_USER` (and `DISPLAY`/`XAUTHORITY` if needed) in `deploy/taildesk.service`, then:

```bash
install -Dm755 target/release/taildesk ~/.local/bin/taildesk
install -Dm644 deploy/taildesk.service ~/.config/systemd/user/taildesk.service
systemctl --user daemon-reload
systemctl --user enable --now taildesk.service
```
