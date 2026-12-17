#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release/weftdesk"

if ! command -v tailscale >/dev/null 2>&1; then
  if ! command -v curl >/dev/null 2>&1; then
    echo "error: tailscale is not installed and curl is missing. Install Tailscale from https://tailscale.com/download" >&2
    exit 1
  fi
  echo "Tailscale not found. Installing Tailscale (sudo required)..."
  curl -fsSL https://tailscale.com/install.sh | sh
fi

read_ts_status() {
  local out
  out="$(tailscale status --json 2>/dev/null || true)"
  [[ -n "$out" ]] || { echo "||"; return; }
  python3 -c '
import json, sys
try:
    s = json.loads(sys.stdin.read())
except Exception:
    print("||")
    sys.exit(0)
state = s.get("BackendState", "")
self_node = s.get("Self") or {}
uid = str(self_node.get("UserID", ""))
login = (s.get("User") or {}).get(uid, {}).get("LoginName", "")
dns = self_node.get("DNSName", "").rstrip(".")
print(f"{state}|{login}|{dns}")
' <<< "$out"
}

# Read Tailscale state, login, and MagicDNS hostname; log in if not running.
IFS='|' read -r TS_STATE TS_LOGIN TS_DNS < <(read_ts_status)
if [[ "$TS_STATE" != "Running" || -z "$TS_LOGIN" ]]; then
  echo "Tailscale is not logged in (state: ${TS_STATE:-unknown}). Running 'sudo tailscale up'..."
  sudo tailscale up
  IFS='|' read -r TS_STATE TS_LOGIN TS_DNS < <(read_ts_status)
fi

ALLOW_USER="${WEFTDESK_ALLOW_USER:-$TS_LOGIN}"
if [[ -z "$ALLOW_USER" ]]; then
  echo "error: could not detect Tailscale login (is tailscale up?). Set WEFTDESK_ALLOW_USER and retry." >&2
  exit 1
fi

if [[ ! -x "$BIN" ]]; then
  echo "Building release binary..."
  (cd "$ROOT" && cargo build --release --locked)
fi

echo "1/4 Configuring /dev/uinput and DRM/KMS capture helper (sudo required)..."
sudo cp "$ROOT/deploy/99-weftdesk-uinput.rules" /etc/udev/rules.d/
sudo modprobe uinput
sudo udevadm control --reload-rules
sudo udevadm trigger --action=add --subsystem-match=misc --sysname-match=uinput

HELPER="$(find "$ROOT/target/release/build" -name 'drmtap-helper' -type f 2>/dev/null | head -n 1 || true)"
if [[ -n "$HELPER" ]]; then
  sudo install -Dm755 "$HELPER" /usr/libexec/drmtap-helper
  sudo setcap cap_sys_admin+ep /usr/libexec/drmtap-helper
fi

if command -v ufw >/dev/null 2>&1 && sudo ufw status | grep -q "Status: active"; then
  echo "2/4 Allowing WebRTC UDP on tailscale0 in ufw..."
  sudo ufw allow in on tailscale0 to any proto udp >/dev/null
else
  echo "2/4 Firewall (ufw) not active — skipping."
fi

echo "3/4 Exposing HTTPS via tailscale serve..."
sudo tailscale serve --bg --https=7443 http://127.0.0.1:7443

echo "4/4 Installing binary and starting systemd user service..."
install -Dm755 "$BIN" "$HOME/.local/bin/weftdesk"
mkdir -p "$HOME/.config/systemd/user"

# Optional browser login credentials (saved with 0600 permissions)
AUTH_USER="${WEFTDESK_USERNAME:-}"
AUTH_PASS="${WEFTDESK_PASSWORD:-}"
if [[ -t 0 && -z "$AUTH_PASS" ]]; then
  read -r -p "Browser login username [${USER}]: " AUTH_USER
  AUTH_USER="${AUTH_USER:-$USER}"
  read -r -s -p "Browser login password (leave empty to skip): " AUTH_PASS
  echo
fi

SERVICE_FILE="$HOME/.config/systemd/user/weftdesk.service"
sed \
  -e "s|^Environment=WEFTDESK_ALLOW_USER=.*|Environment=WEFTDESK_ALLOW_USER=$ALLOW_USER|" \
  -e "s|^Environment=DISPLAY=.*|Environment=DISPLAY=${DISPLAY:-:0}|" \
  -e "s|^Environment=XAUTHORITY=.*|Environment=XAUTHORITY=${XAUTHORITY:-%h/.Xauthority}|" \
  "$ROOT/deploy/weftdesk.service" > "$SERVICE_FILE"

if [[ -n "$AUTH_PASS" ]]; then
  AUTH_USER="${AUTH_USER:-$USER}" AUTH_PASS="$AUTH_PASS" SERVICE_FILE="$SERVICE_FILE" python3 -c '
import os
def esc(s): return s.replace("\\", "\\\\").replace("\"", "\\\"").replace("%", "%%")
def env_line(k, v): return "Environment=\"" + k + "=" + esc(v) + "\"\n"
with open(os.environ["SERVICE_FILE"], "r+") as f:
    lines = [l for l in f if not l.startswith(("#Environment=WEFTDESK_USERNAME=", "#Environment=WEFTDESK_PASSWORD=", "Environment=WEFTDESK_USERNAME=", "Environment=WEFTDESK_PASSWORD="))]
    out = []
    for l in lines:
        out.append(l)
        if l.startswith("Environment=WEFTDESK_ALLOW_USER="):
            out.append(env_line("WEFTDESK_USERNAME", os.environ["AUTH_USER"]))
            out.append(env_line("WEFTDESK_PASSWORD", os.environ["AUTH_PASS"]))
    f.seek(0)
    f.writelines(out)
    f.truncate()
'
  chmod 600 "$SERVICE_FILE"
fi

systemctl --user daemon-reload
systemctl --user enable weftdesk.service
systemctl --user restart weftdesk.service

echo
echo "Weftdesk is running for $ALLOW_USER."
if [[ -n "$TS_DNS" ]]; then
  echo "Open: https://$TS_DNS:7443"
else
  echo "Open: https://<your-hostname>.<tailnet>.ts.net:7443"
fi
