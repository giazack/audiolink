#!/usr/bin/env bash
# Installa AudioLink come servizio utente (ruolo recv sul PC 11, send sul PC 122).
set -euo pipefail

ROLE=""
BIN=""
DRY_RUN=0
UNINSTALL=0

usage() {
    cat <<'EOF'
Uso: ./install.sh --role recv|send [--bin PATH] [--dry-run] [--uninstall]
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --role) ROLE="${2:-}"; shift 2 ;;
        --bin) BIN="${2:-}"; shift 2 ;;
        --dry-run) DRY_RUN=1; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
done

[[ "$ROLE" == "recv" || "$ROLE" == "send" ]] || { echo "specify --role recv or --role send" >&2; exit 2; }
UNIT="audiolink-${ROLE}.service"
DEST="$HOME/.local/bin/audiolink"
UNIT_DEST="$HOME/.config/systemd/user/$UNIT"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

run() {
    if (( DRY_RUN )); then
        printf '[dry-run] %s\n' "$*"
    else
        "$@"
    fi
}

if (( UNINSTALL )); then
    run systemctl --user disable --now "$UNIT" || true
    run rm -f "$UNIT_DEST" "$DEST"
    run systemctl --user daemon-reload
    echo "AudioLink ($ROLE) removed. The token in ~/.config/audiolink/token was left intact."
    exit 0
fi

# Le unit usano --config: senza configurazione non ha senso installare il servizio.
CONFIG="$HOME/.config/audiolink/config.toml"
[[ -f "$CONFIG" ]] || { echo 'run "audiolink setup" first' >&2; exit 2; }

if [[ -z "$BIN" ]]; then
    if [[ -f "$HOME/.cache/compila/audiolink/release/audiolink" ]]; then
        BIN="$HOME/.cache/compila/audiolink/release/audiolink"
    elif [[ -f "$SCRIPT_DIR/target/release/audiolink" ]]; then
        BIN="$SCRIPT_DIR/target/release/audiolink"
    else
        echo "binary not found: pass --bin PATH" >&2
        exit 1
    fi
fi
[[ -f "$BIN" ]] || { echo "binary not found: $BIN" >&2; exit 1; }

install_atomic() {
    local src="$1" dst="$2" mode="$3"
    local tmp="${dst}.tmp.$$"
    if (( DRY_RUN )); then
        printf '[dry-run] install atomico %s -> %s\n' "$src" "$dst"
        return 0
    fi
    install -Dm"$mode" "$src" "$tmp"
    if ! mv -f "$tmp" "$dst"; then
        rm -f "$tmp"
        return 1
    fi
}

if [[ "$(readlink -f "$BIN")" != "$(readlink -f "$DEST")" ]]; then
    install_atomic "$BIN" "$DEST" 755
fi
install_atomic "$SCRIPT_DIR/packaging/$UNIT" "$UNIT_DEST" 644
run systemctl --user daemon-reload
run systemctl --user enable "$UNIT"
run systemctl --user restart "$UNIT"
run loginctl enable-linger "$(id -un)" || true

echo "AudioLink ($ROLE) installed and started."
systemctl --user --no-pager status "$UNIT" || true
