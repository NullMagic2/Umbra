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

Builds the Linux release binary of Umbra Code Editor (wxDragon + GTK3)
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

missing_tools=()
for tool in cargo cmake pkg-config; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        missing_tools+=("$tool")
    fi
done
if ! command -v g++ >/dev/null 2>&1 && ! command -v clang++ >/dev/null 2>&1; then
    missing_tools+=("g++ (or clang++)")
fi

if (( ${#missing_tools[@]} > 0 )); then
    echo "Error: Missing required build tools: ${missing_tools[*]}" >&2
    echo "Install Rust (https://rustup.rs/) and your distro's C++/CMake build tools, then retry." >&2
    exit 1
fi

# Verify the Linux system libraries linked by wxdragon-sys (wxWidgets GTK3).
missing_pkgs=()
for pkg in gtk+-3.0 xkbcommon wayland-client x11 xtst sm ice libpng libjpeg expat libtiff-4 zlib; do
    if ! pkg-config --exists "$pkg"; then
        missing_pkgs+=("$pkg")
    fi
done

if (( ${#missing_pkgs[@]} > 0 )); then
    echo "Error: Missing pkg-config development libraries: ${missing_pkgs[*]}" >&2
    echo "Install wxWidgets/GTK3 build dependencies for your distro, for example:" >&2
    echo "  Ubuntu/Debian: sudo apt install build-essential cmake pkg-config libclang-dev libgtk-3-dev libxkbcommon-dev libwayland-dev libx11-dev libxtst-dev libsm-dev libice-dev libpng-dev libjpeg-dev libexpat1-dev libtiff-dev zlib1g-dev" >&2
    echo "  Fedora:        sudo dnf install gcc-c++ cmake pkgconf-pkg-config clang-devel gtk3-devel libxkbcommon-devel wayland-devel libX11-devel libXtst-devel libSM-devel libICE-devel libpng-devel libjpeg-turbo-devel expat-devel libtiff-devel zlib-devel" >&2
    echo "  Arch:          sudo pacman -S base-devel cmake pkgconf clang gtk3 libxkbcommon wayland libx11 libxtst libsm libice libpng libjpeg-turbo expat libtiff zlib" >&2
    exit 1
fi

# Keep Cargo/CMake build artifacts on native Linux storage with a short path.
# This avoids NTFS/FUSE permission issues and keeps wxWidgets builds reliable.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/umbra-code-editor/cargo-target}"
mkdir -p "$CARGO_TARGET_DIR"

# Disable wxWidgets' unused SDL audio backend so wxdragon-sys does not link -lSDL2
# when modern Ubuntu systems have SDL3 development headers installed instead of SDL2.
if [[ -z "${CMAKE_TOOLCHAIN_FILE:-}" ]]; then
    WX_CMAKE_DEFAULTS="$CARGO_TARGET_DIR/linux-wx-defaults.cmake"
    cat > "$WX_CMAKE_DEFAULTS" <<'EOF'
set(wxUSE_LIBSDL OFF CACHE BOOL "Disable unused SDL audio backend" FORCE)
EOF
    export CMAKE_TOOLCHAIN_FILE="$WX_CMAKE_DEFAULTS"
fi

if [[ -z "${CMAKE_BUILD_PARALLEL_LEVEL:-}" ]] && command -v nproc >/dev/null 2>&1; then
    export CMAKE_BUILD_PARALLEL_LEVEL="$(nproc)"
fi

if (( SKIP_TESTS == 0 )); then
    printf '[1/3] Running tests...\n'
    cargo test
else
    printf '[1/3] Skipping tests (--skip-tests)...\n'
fi

printf '[2/3] Building Umbra Code Editor (release)...\n'
printf '      Cargo target: %s\n' "$CARGO_TARGET_DIR"
cargo build --release

printf '[3/3] Publishing Linux executable...\n'
BINARY="$CARGO_TARGET_DIR/release/umbra-code-editor"
if [[ ! -f "$BINARY" ]]; then
    echo "Error: Release executable was not produced: $BINARY" >&2
    exit 1
fi

rm -f "$SCRIPT_DIR/umbra-code-editor"
cp "$BINARY" "$SCRIPT_DIR/umbra-code-editor"
chmod +x "$SCRIPT_DIR/umbra-code-editor"

printf '\nBuild complete!\n'
printf '  Executable: %s\n' "$SCRIPT_DIR/umbra-code-editor"
printf '  Themes:     %s\n' "$SCRIPT_DIR/syntax_highlight_modules"
printf '  Run with:   ./umbra-code-editor\n'
