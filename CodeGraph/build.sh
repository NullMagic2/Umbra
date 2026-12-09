#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

if ! command -v cargo >/dev/null 2>&1; then
    echo "Error: Cargo was not found in PATH." >&2
    echo "Install Rust with rustup and try again." >&2
    exit 1
fi

# Keep Cargo's target directory outside the source tree. This also keeps the
# build path short and makes wxDragon/CMake builds more robust.
export CARGO_TARGET_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/codegraph/cargo-target"
mkdir -p "$CARGO_TARGET_DIR"

printf '[1/3] Removing stale GUI executable...\n'
rm -f "$SCRIPT_DIR/CodeGraph-Demo"

printf '[2/3] Building CodeGraph library and wxDragon interface...\n'
printf '      Cargo target: %s\n' "$CARGO_TARGET_DIR"
cargo build --release --workspace

printf '[3/3] Publishing wxDragon demo executable...\n'
GUI_BINARY="$CARGO_TARGET_DIR/release/codegraph_demo"
if [[ ! -f "$GUI_BINARY" ]]; then
    echo "Error: wxDragon demo executable was not produced: $GUI_BINARY" >&2
    exit 1
fi

cp "$GUI_BINARY" "$SCRIPT_DIR/CodeGraph-Demo"
chmod +x "$SCRIPT_DIR/CodeGraph-Demo"

printf '\nBuild complete: %s\n' "$SCRIPT_DIR/CodeGraph-Demo"
printf 'The executable above is the Rust + wxDragon interface.\n'
