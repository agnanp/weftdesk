#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="$(awk -F'"' '/^version = / {print $2; exit}' "$ROOT/Cargo.toml")"
ARCH="$(dpkg --print-architecture)"
BIN="$ROOT/target/release/weftdesk"

if [[ ! -x "$BIN" ]]; then
  echo "Building release binary..."
  (cd "$ROOT" && cargo build --release --locked)
fi

HELPER="$(find "$ROOT/target/release/build" -path '*/libdrmtap-sys-*/out/drmtap-helper' -type f | head -n 1)"
if [[ -z "$HELPER" ]]; then
  echo "error: drmtap-helper not found in target/release/build (rebuild with cargo build --release)" >&2
  exit 1
fi

STAGE="$(mktemp -d)"
chmod 755 "$STAGE"
trap 'rm -rf "$STAGE"' EXIT

mkdir -p \
  "$STAGE/DEBIAN" \
  "$STAGE/usr/bin" \
  "$STAGE/usr/libexec" \
  "$STAGE/etc/udev/rules.d" \
  "$STAGE/usr/lib/systemd/user"

install -Dm755 "$BIN" "$STAGE/usr/bin/weftdesk"
install -Dm755 "$HELPER" "$STAGE/usr/libexec/drmtap-helper"
install -Dm755 "$ROOT/deploy/weftdesk-setup" "$STAGE/usr/bin/weftdesk-setup"
install -Dm644 "$ROOT/deploy/99-weftdesk-uinput.rules" "$STAGE/etc/udev/rules.d/99-weftdesk-uinput.rules"

sed 's|^ExecStart=.*|ExecStart=/usr/bin/weftdesk|' \
  "$ROOT/deploy/weftdesk.service" > "$STAGE/usr/lib/systemd/user/weftdesk.service"
chmod 644 "$STAGE/usr/lib/systemd/user/weftdesk.service"

cat > "$STAGE/DEBIAN/control" <<EOF
Package: weftdesk
Version: $VERSION
Section: net
Priority: optional
Architecture: $ARCH
Depends: python3, libdrm2, libseccomp2, libcap2, libcap2-bin
Recommends: tailscale
Maintainer: agnanp <https://github.com/agnanp/weftdesk>
Description: Clean-room Apache-2.0 remote desktop host over Tailscale and WebRTC
 Streams an X11 desktop over WebRTC (str0m + OpenH264) with an embedded PWA
 viewer for desktop and Android.
EOF

cat > "$STAGE/DEBIAN/postinst" <<'EOF'
#!/usr/bin/env bash
set -e
modprobe uinput 2>/dev/null || true
if command -v udevadm >/dev/null 2>&1; then
  udevadm control --reload-rules 2>/dev/null || true
  udevadm trigger --action=add --subsystem-match=misc --sysname-match=uinput 2>/dev/null || true
fi
if command -v setcap >/dev/null 2>&1 && [ -x /usr/libexec/drmtap-helper ]; then
  setcap cap_sys_admin+ep /usr/libexec/drmtap-helper 2>/dev/null || true
fi
echo "Weftdesk installed. Run 'weftdesk-setup' as your desktop user to finish setup."
EOF
chmod 755 "$STAGE/DEBIAN/postinst"

mkdir -p "$ROOT/dist"
OUT="$ROOT/dist/weftdesk_${VERSION}_${ARCH}.deb"
dpkg-deb --build --root-owner-group "$STAGE" "$OUT"
echo "Built: $OUT"
