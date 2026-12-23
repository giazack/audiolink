#!/usr/bin/env bash
# Crea un pacchetto .deb da un binario release già compilato.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="${1:-$ROOT/target/release/audiolink}"
OUT="${2:-$ROOT/dist}"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)"
ARCH="$(dpkg --print-architecture)"

[[ -n "$VERSION" ]] || { echo "versione non trovata in Cargo.toml" >&2; exit 1; }
[[ -x "$BIN" ]] || { echo "binario non trovato o non eseguibile: $BIN" >&2; exit 1; }

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
chmod 755 "$STAGE"

mkdir -p "$STAGE/DEBIAN" \
    "$STAGE/usr/bin" \
    "$STAGE/usr/lib/systemd/user" \
    "$STAGE/usr/share/doc/audiolink"

install -Dm755 "$BIN" "$STAGE/usr/bin/audiolink"
install -Dm644 "$ROOT/packaging/audiolink-recv.service" "$STAGE/usr/lib/systemd/user/audiolink-recv.service"
install -Dm644 "$ROOT/packaging/audiolink-send.service" "$STAGE/usr/lib/systemd/user/audiolink-send.service"
install -Dm644 "$ROOT/LICENSE" "$STAGE/usr/share/doc/audiolink/LICENSE"
install -Dm644 "$ROOT/README.md" "$STAGE/usr/share/doc/audiolink/README.md"
install -Dm644 "$ROOT/README.it.md" "$STAGE/usr/share/doc/audiolink/README.it.md"
install -Dm644 "$ROOT/packaging/deb/copyright" "$STAGE/usr/share/doc/audiolink/copyright"
install -Dm755 "$ROOT/packaging/deb/postinst" "$STAGE/DEBIAN/postinst"

cat > "$STAGE/DEBIAN/control" <<EOF
Package: audiolink
Version: ${VERSION}-1
Section: sound
Priority: optional
Architecture: ${ARCH}
Maintainer: giazack <giazack@users.noreply.github.com>
Depends: libc6, pulseaudio-utils
Description: Stream system audio from one Linux PC to another over a LAN
 AudioLink captures the default sink monitor with parec and plays it
 on another PC with paplay, using an HMAC-SHA256 authenticated TCP
 link and a low-latency drop-oldest buffer.
 .
 Run 'audiolink setup' on both PCs to pair them and enable autostart.
EOF

mkdir -p "$OUT"
DEB="$OUT/audiolink_${VERSION}-1_${ARCH}.deb"
if dpkg-deb --help 2>&1 | grep -q -- '--root-owner-group'; then
    dpkg-deb --build --root-owner-group "$STAGE" "$DEB"
else
    dpkg-deb --build "$STAGE" "$DEB"
fi
echo "Creato: $DEB"
