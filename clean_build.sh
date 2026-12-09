#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

for arg in "$@"; do
    case "$arg" in
        -h|--help)
            cat <<'EOF'
Usage: ./clean_build.sh [--skip-tests]

Removes cached Cargo/wxWidgets build artifacts and the published Linux
executable, then runs ./build.sh from scratch.

Options are forwarded directly to ./build.sh.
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

printf 'Starting fresh build...\n\n'
exec "$SCRIPT_DIR/build.sh" "$@"
