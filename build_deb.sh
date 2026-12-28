#!/usr/bin/env bash
set -euo pipefail
umask 022

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

SKIP_BUILD=0
BUILD_ARGS=()
for arg in "$@"; do
    case "$arg" in
        --skip-build)
            SKIP_BUILD=1
            ;;
        --skip-tests)
            BUILD_ARGS+=("--skip-tests")
            ;;
        -h|--help)
            cat <<'EOF'
Usage: ./build_deb.sh [--skip-tests] [--skip-build]

Builds Umbra Code Editor and packages it as an installable Ubuntu/Debian .deb:
  umbra-code-editor_<version>_<arch>.deb

Options:
  --skip-tests   Skip running `cargo test` during the build.
  --skip-build   Package an already-built ./umbra-code-editor without rebuilding.
  -h, --help     Show this help message.

Set DEB_VERSION to override the package version from Cargo.toml.
EOF
            exit 0
            ;;
        *)
            echo "Error: Unknown option: $arg" >&2
            echo "Run './build_deb.sh --help' for usage." >&2
            exit 1
            ;;
    esac
done

for tool in dpkg dpkg-deb; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "Error: Required packaging tool '$tool' was not found." >&2
        echo "Install it with: sudo apt install dpkg" >&2
        exit 1
    fi
done

if (( SKIP_BUILD == 0 )); then
    "$SCRIPT_DIR/build.sh" "${BUILD_ARGS[@]}"
fi

BINARY="$SCRIPT_DIR/umbra-code-editor"
if [[ ! -f "$BINARY" ]]; then
    echo "Error: Release executable not found at $BINARY" >&2
    echo "Run ./build.sh first or omit --skip-build." >&2
    exit 1
fi

PKG_NAME="umbra-code-editor"
VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$SCRIPT_DIR/Cargo.toml" | head -n 1)"
VERSION="${DEB_VERSION:-$VERSION}"
if [[ -z "$VERSION" ]]; then
    echo "Error: Could not determine version from Cargo.toml." >&2
    exit 1
fi

dpkg --validate-version "$VERSION"
ARCH="$(dpkg --print-architecture)"
OUT_DEB="$SCRIPT_DIR/${PKG_NAME}_${VERSION}_${ARCH}.deb"

# Stage on native Linux /tmp so DEBIAN/ and installed files have exact POSIX permissions
# even when the source tree lives on an NTFS or external mount.
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/${PKG_NAME}-deb.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

STAGE_DIR="$WORK_DIR/pkg"
mkdir -p \
    "$STAGE_DIR/DEBIAN" \
    "$STAGE_DIR/usr/bin" \
    "$STAGE_DIR/usr/share/${PKG_NAME}" \
    "$STAGE_DIR/usr/share/applications" \
    "$STAGE_DIR/usr/share/icons/hicolor/256x256/apps" \
    "$STAGE_DIR/usr/share/doc/${PKG_NAME}"

install -m 0755 "$BINARY" "$STAGE_DIR/usr/bin/${PKG_NAME}"
cp -r "$SCRIPT_DIR/syntax_highlight_modules" "$STAGE_DIR/usr/share/${PKG_NAME}/"
find "$STAGE_DIR/usr/share/${PKG_NAME}/syntax_highlight_modules" -type d -exec chmod 0755 {} +
find "$STAGE_DIR/usr/share/${PKG_NAME}/syntax_highlight_modules" -type f -exec chmod 0644 {} +

install -m 0644 "$SCRIPT_DIR/resources/linux/umbra-code-editor.desktop" \
    "$STAGE_DIR/usr/share/applications/${PKG_NAME}.desktop"
install -m 0644 "$SCRIPT_DIR/resources/windows/umbra-icon.png" \
    "$STAGE_DIR/usr/share/icons/hicolor/256x256/apps/${PKG_NAME}.png"
install -m 0644 "$SCRIPT_DIR/README.md" \
    "$STAGE_DIR/usr/share/doc/${PKG_NAME}/README.md"

install -m 0644 "$SCRIPT_DIR/LICENSE" "$STAGE_DIR/usr/share/doc/${PKG_NAME}/copyright"
sdk_sources="${HEXTK_SDK_ROOT:-}/usr/share/hextk/rust-vendor"
doc="$STAGE_DIR/usr/share/doc/$PKG_NAME"
hextk_license="$(find "$sdk_sources" -maxdepth 2 -path "$sdk_sources/hex-toolkit-*/LICENSE" | head -n 1)"
harfrust_license="$(find "$sdk_sources" -maxdepth 2 -path "$sdk_sources/harfrust-*/LICENSE" | head -n 1)"
install -m 0644 "$hextk_license" "$doc/HexTk-LGPL"
install -m 0644 "$harfrust_license" "$doc/HarfRust-LICENSE"
install -m 0644 ARCHITECTURE.md "$doc/"
# Include the editor sources and instructions for relinking against the SDK.
tar --exclude=target --exclude=.git -czf "$doc/source.tar.gz" \
    Cargo.toml Cargo.lock LICENSE src CodeGraph build.rs build.sh build_deb.sh clean_build.sh \
    resources README.md ARCHITECTURE.md syntax_highlight_modules

# Detect exact Ubuntu/Debian runtime shared-library dependencies from the compiled ELF binary.
DEPENDS=""
if command -v dpkg-shlibdeps >/dev/null 2>&1; then
    SHLIB_DIR="$WORK_DIR/shlibs"
    mkdir -p "$SHLIB_DIR/debian"
    cat > "$SHLIB_DIR/debian/control" <<EOF
Source: ${PKG_NAME}

Package: ${PKG_NAME}
Architecture: ${ARCH}
EOF
    DEPENDS="$(cd "$SHLIB_DIR" && dpkg-shlibdeps -O "$STAGE_DIR/usr/bin/${PKG_NAME}" 2>/dev/null \
        | sed -n 's/^shlibs:Depends=//p' || true)"
fi

if [[ -z "$DEPENDS" ]]; then
    DEPENDS="libc6, libgcc-s1"
fi

INSTALLED_SIZE="$(du -sk "$STAGE_DIR/usr" | awk '{print $1}')"

cat > "$STAGE_DIR/DEBIAN/control" <<EOF
Package: ${PKG_NAME}
Version: ${VERSION}
Section: editors
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_SIZE}
Depends: ${DEPENDS}, python3, libglib2.0-bin, fonts-dejavu-core, libwayland-client0, libwayland-cursor0, libxkbcommon0, libx11-6
Suggests: cups-client, libvulkan1, libegl1, libgles2 | libgl1, libwayland-egl1, ffmpeg, xwayland
Maintainer: Umbra Code Editor Maintainers <umbra@localhost>
Description: Native Rust code editor with HexTk UI and CodeGraph AI context
 Umbra Code Editor is a native desktop code editor written in Rust using
 statically linked system HexTk (native Wayland and X11), CodeGraph structural indexing, Python-compatible
 syntax themes, and local AI coding assistant support for Unsloth Studio and
 Strata.
EOF
chmod 0644 "$STAGE_DIR/DEBIAN/control"

cat > "$STAGE_DIR/DEBIAN/postinst" <<'EOF'
#!/usr/bin/env bash
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi
EOF
chmod 0755 "$STAGE_DIR/DEBIAN/postinst"

cat > "$STAGE_DIR/DEBIAN/postrm" <<'EOF'
#!/usr/bin/env bash
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi
EOF
chmod 0755 "$STAGE_DIR/DEBIAN/postrm"

find "$STAGE_DIR" -type d -exec chmod 0755 {} +

printf '\nBuilding Ubuntu/Debian package...\n'
rm -f "$OUT_DEB"
dpkg-deb --root-owner-group --build "$STAGE_DIR" "$OUT_DEB"

printf '\nPackage created!\n'
printf '  Package: %s\n' "$OUT_DEB"
printf '  Install: sudo apt install %s\n' "./$(basename "$OUT_DEB")"
printf '  Run:     umbra-code-editor\n'
