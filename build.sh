#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

SKIP_TESTS=0
for arg in "$@"; do
    case "$arg" in
        --skip-tests)
            SKIP_TESTS=1
            ;;
        -h|--help)
            cat <<'EOF'
Usage: ./build.sh [--skip-tests]

Builds the Linux release binary of Umbra Code Editor (static system HexTk)
and publishes ./umbra-code-editor alongside syntax_highlight_modules/.

Options:
  --skip-tests   Skip running `cargo test` before the release build.
  -h, --help     Show this help message.
EOF
            exit 0
            ;;
        *)
            echo "Error: Unknown option: $arg" >&2
            echo "Run './build.sh --help' for usage." >&2
            exit 1
            ;;
    esac
done

# Use the same target directory as a direct Cargo invocation.
CARGO_TARGET_DIR="$(cargo metadata --no-deps --locked --format-version 1 |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
export CARGO_TARGET_DIR

if (( SKIP_TESTS == 0 )); then
    printf '[1/3] Running tests...\n'
    cargo test --locked
else
    printf '[1/3] Skipping tests (--skip-tests)...\n'
fi

printf '[2/3] Building Umbra Code Editor (release)...\n'
printf '      Cargo target: %s\n' "$CARGO_TARGET_DIR"
cargo build --release --locked

printf '[3/3] Publishing Linux executable...\n'
BINARY="$CARGO_TARGET_DIR/release/umbra-code-editor"
if [[ ! -f "$BINARY" ]]; then
    echo "Error: Release executable was not produced: $BINARY" >&2
    exit 1
fi

install -m 0755 "$BINARY" "$SCRIPT_DIR/umbra-code-editor"

printf '\nBuild complete!\n'
printf '  Executable: %s\n' "$SCRIPT_DIR/umbra-code-editor"
printf '  Themes:     %s\n' "$SCRIPT_DIR/syntax_highlight_modules"
printf '  Run with:   ./umbra-code-editor\n'
