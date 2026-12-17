#!/usr/bin/env bash
set -euo pipefail

REPO="${WEFTDESK_REPO:-agnanp/weftdesk}"
ARCH="$(dpkg --print-architecture)"
case "$ARCH" in
  amd64|arm64) ;;
  *)
    echo "error: unsupported architecture '$ARCH' (supported: amd64, arm64)" >&2
    exit 1
    ;;
esac

echo "Fetching latest release for $REPO ($ARCH)..."
DEB_URL="$(
  curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" | python3 -c "
import json, sys
rel = json.load(sys.stdin)
for a in rel.get('assets', []):
    name = a.get('name', '')
    if name.endswith('_${ARCH}.deb'):
        print(a['browser_download_url'])
        sys.exit(0)
sys.exit(1)
"
)" || {
  echo "error: could not find a *_${ARCH}.deb asset in the latest release of $REPO" >&2
  exit 1
}

TMP_DEB="$(mktemp --suffix=.deb)"
trap 'rm -f "$TMP_DEB"' EXIT

echo "Downloading $DEB_URL..."
curl -fsSL "$DEB_URL" -o "$TMP_DEB"

echo "Installing weftdesk package (sudo required)..."
sudo apt-get install -y --reinstall "$TMP_DEB"

exec weftdesk-setup
