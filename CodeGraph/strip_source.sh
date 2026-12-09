#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
BINARY="$SCRIPT_DIR/CodeGraph-Demo"

if [[ ! -f "$BINARY" ]]; then
    echo "Error: CodeGraph-Demo was not found." >&2
    echo "Build the project first with ./build.sh." >&2
    exit 1
fi

if [[ "${1:-}" != "--force" ]]; then
    echo
    echo "WARNING: This will permanently remove the CodeGraph source tree," \
         "build scripts, tests, documentation, and Cargo files from this folder."
    echo "Only CodeGraph-Demo will remain."
    echo
    read -r -p "Continue? [y/N] " answer
    case "$answer" in
        [yY]|[yY][eE][sS]) ;;
        *) echo "Cancelled."; exit 0 ;;
    esac
fi

TMP_DIR="$(mktemp -d)"
cleanup() {
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

cp -- "$BINARY" "$TMP_DIR/CodeGraph-Demo"
chmod +x "$TMP_DIR/CodeGraph-Demo"

# Remove everything in the project directory, then restore the executable.
find "$SCRIPT_DIR" -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +
mv -- "$TMP_DIR/CodeGraph-Demo" "$SCRIPT_DIR/CodeGraph-Demo"

echo "Source cleanup complete. Only CodeGraph-Demo remains."
