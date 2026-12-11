#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

for arg in "$@"; do
    case "$arg" in
        -h|--help)
            cat <<'EOF'
Usage: ./clean_build.sh

Removes the cached Cargo/wxWidgets build files and the published Linux
executable. It does not build anything; run ./build.sh afterwards.
EOF
            exit 0
            ;;
    esac
done

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/umbra-code-editor/cargo-target}"

printf 'Cleaning Umbra Code Editor build artifacts...\n'
printf '  Removing: %s\n' "$SCRIPT_DIR/umbra-code-editor"
rm -f "$SCRIPT_DIR/umbra-code-editor"

if [[ -d "$CARGO_TARGET_DIR" ]]; then
    printf '  Removing: %s\n' "$CARGO_TARGET_DIR"
    rm -rf "$CARGO_TARGET_DIR"
fi

if [[ -d "$SCRIPT_DIR/target" ]]; then
    printf '  Removing: %s\n' "$SCRIPT_DIR/target"
    rm -rf "$SCRIPT_DIR/target"
fi

printf 'Done. Run ./build.sh to build again.\n'
