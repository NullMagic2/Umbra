#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

for arg in "$@"; do
    case "$arg" in
        -h|--help)
            cat <<'EOF'
Usage: ./clean_build.sh

Removes the Cargo build files and the published Linux
executable. It does not build anything; run ./build.sh afterwards.
EOF
            exit 0
            ;;
    esac
done

cd "$SCRIPT_DIR"
cargo clean
rm -f "$SCRIPT_DIR/umbra-code-editor"

printf 'Done. Run ./build.sh to build again.\n'
