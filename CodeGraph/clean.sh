#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

CARGO_TARGET_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/codegraph/cargo-target"

echo "Cleaning CodeGraph build artifacts..."
rm -f "$SCRIPT_DIR/CodeGraph-Demo"
rm -rf "$CARGO_TARGET_DIR"
# Legacy output from versions before the Cargo workspace.
rm -rf "$SCRIPT_DIR/demo/target"
echo "Cleanup complete."
