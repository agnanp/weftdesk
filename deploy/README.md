# deploy

## Overview
Packaging, installation, and systemd/udev deployment scripts for installing Weftdesk on Debian, Ubuntu, and Raspberry Pi OS hosts behind `tailscale serve`.

## Interface
- `[deploy/build-deb.sh:script]`: Builds `dist/weftdesk_${VERSION}_${ARCH}.deb` using `Cargo.toml` version and host `dpkg` architecture.
- `[deploy/install.sh:WEFTDESK_REPO]`: Downloads and installs the latest GitHub release `.deb` for `amd64`/`arm64` (default repo `agnanp/weftdesk`) and runs `weftdesk-setup`.
- `[deploy/setup.sh:WEFTDESK_ALLOW_USER,WEFTDESK_USERNAME,WEFTDESK_PASSWORD,DISPLAY,XAUTHORITY]`: Source-build installer configuring Tailscale, `/dev/uinput`, `drmtap-helper`, optional `ufw`, `tailscale serve`, and `weftdesk.service`.
- `[deploy/weftdesk-setup:WEFTDESK_ALLOW_USER,WEFTDESK_USERNAME,WEFTDESK_PASSWORD,DISPLAY,XAUTHORITY]`: Post-package setup helper writing systemd drop-in `override.conf` and configuring `tailscale serve`.
- `[deploy/weftdesk.service:Unit/Service/Install]`: Systemd user unit executing `%h/.local/bin/weftdesk` (rewritten to `/usr/bin/weftdesk` in `.deb`) with `Restart=on-failure`, `RestartSec=5`.
- `[deploy/99-weftdesk-uinput.rules:udev_rule]`: Udev rule granting `uaccess` and `static_node=uinput` on `KERNEL=="uinput", SUBSYSTEM=="misc"`.

## Invariants
- `[deploy/build-deb.sh:HELPER]`: Packaging aborts with exit 1 if `drmtap-helper` is missing under `target/release/build`.
- `[deploy/install.sh:ARCH,DEB_URL]`: Only `amd64` and `arm64` architectures are accepted; aborts with exit 1 if no matching release asset exists.
- `[deploy/setup.sh:ALLOW_USER]`, `[deploy/weftdesk-setup:ALLOW_USER]`: Aborts with exit 1 if neither `WEFTDESK_ALLOW_USER` nor Tailscale `LoginName` is non-empty.
- `[deploy/setup.sh:SERVICE_FILE]`, `[deploy/weftdesk-setup:OVERRIDE_FILE]`: Escapes `\`, `"`, and `%` (`%%`) in environment values and restricts permissions to `0600` whenever credentials are written (`override.conf` is always `0600`).

## Side Effects
- `[deploy/build-deb.sh:cargo_build,dpkg-deb]`: Runs `cargo build --release --locked` if needed and writes `dist/weftdesk_${VERSION}_${ARCH}.deb`; embedded `postinst` runs `modprobe uinput`, `udevadm`, and `setcap cap_sys_admin+ep /usr/libexec/drmtap-helper`.
- `[deploy/install.sh:curl_apt_exec]`: Queries GitHub releases API, installs `.deb` via `sudo apt-get install -y --reinstall`, and `exec`s `weftdesk-setup`.
- `[deploy/setup.sh:tailscale_install_up,tailscale_serve,ufw,uinput_drmtap,systemd_user]` and `[deploy/weftdesk-setup:tailscale_install_up,tailscale_serve,ufw,systemd_user]`: Installs/starts Tailscale if missing, runs `sudo tailscale serve --bg --https=7443 http://127.0.0.1:7443`, optionally adds a `ufw` UDP rule on `tailscale0`, writes systemd user unit/drop-in files, and runs `systemctl --user daemon-reload/enable/restart weftdesk.service`.

## Verification
- Run: `cargo test`
