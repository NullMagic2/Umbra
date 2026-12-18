#!/usr/bin/env bash
# Builds the .deb inside a clean Debian/Ubuntu container so the package matches that
# distribution's libraries. Usage: build-in-container.sh <distribution label>
set -euo pipefail
LABEL="${1:?distribution label, for example debian13}"
export DEBIAN_FRONTEND=noninteractive

apt-get update
apt-get install -y --no-install-recommends \
    ca-certificates curl build-essential dpkg-dev python3 git

export CARGO_BUILD_JOBS=2

curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"

# Keep HexTk outside the editor tree. Pin the source so a replaced GitHub
# release cannot silently change the statically linked toolkit.
hextk_commit=87a18b0b0c90feb6ef7f9841d95b791afa5010ac
HEXTK_SDK_ROOT=$(mktemp -d)
export HEXTK_SDK_ROOT
if [[ -n "${HEXTK_SDK_DEB:-}" ]]; then
    echo "8a74ef8ef2f286884b381a682025b22c5776cf610613c978d72c05485813b318  $HEXTK_SDK_DEB" | sha256sum -c -
    sdk=./usr/lib/x86_64-linux-gnu/hextk
    if rustc -vV | cmp -s - <(dpkg-deb --fsys-tarfile "$HEXTK_SDK_DEB" | tar -xOf - "$sdk/rustc.txt"); then
        dpkg-deb -x "$HEXTK_SDK_DEB" "$HEXTK_SDK_ROOT"
    fi
fi
if [[ ! -d "$HEXTK_SDK_ROOT/usr/lib" ]]; then
    # HexTk's Cargo.toml uses the Ubuntu serde_json source by absolute path.
    if [[ ! -f /usr/share/cargo/registry/serde_json-1.0.145/Cargo.toml ]]; then
        curl -fsSL --retry 3 -o /tmp/serde-json.deb \
            https://archive.ubuntu.com/ubuntu/pool/universe/r/rust-serde-json/librust-serde-json-dev_1.0.145-2_amd64.deb
        echo "6d12fa4d007ed16d74412782b85904815380ed6d763001da06cb9f1e406d5070  /tmp/serde-json.deb" | sha256sum -c -
        dpkg-deb --fsys-tarfile /tmp/serde-json.deb | tar -x -C / ./usr/share/cargo/registry/serde_json-1.0.145
    fi
    # Build with this container's compiler and the toolkit's own lockfile.
    repo=$(mktemp -d)
    git init -q --bare "$repo"
    git -C "$repo" fetch -q --depth=1 https://github.com/NullMagic2/HexTk.git "$hextk_commit"
    source_dir=$(mktemp -d)
    git -C "$repo" archive "$hextk_commit" | tar -x -C "$source_dir"
    vendor="$HEXTK_SDK_ROOT/usr/share/hextk/rust-vendor"
    cargo vendor --versioned-dirs --locked --manifest-path "$source_dir/Cargo.toml" "$vendor"
    crate="$vendor/hex-toolkit-0.6.0"
    mv "$source_dir" "$crate"
    install -Dm644 "$crate/vendor/harfrust/LICENSE" "$vendor/harfrust-0.14.0+hex.1/LICENSE"
    # Cargo checks every crate in its directory source, including the local root.
    python3 - "$crate" <<'PY'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
files = {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
         for p in root.rglob("*") if p.is_file()}
(root / ".cargo-checksum.json").write_text(json.dumps({"files": files, "package": None}))
PY
    bash "$crate/packaging/install-prebuilt.sh" "$HEXTK_SDK_ROOT" /tmp/hextk-build
fi

export CARGO_TARGET_DIR=/tmp/umbra-target
VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)"
if [[ -n "${PACKAGE_REVISION:-}" ]]; then
    [[ "$PACKAGE_REVISION" =~ ^[1-9][0-9]*$ ]] || { echo "Invalid package revision" >&2; exit 1; }
    VERSION="$VERSION-$PACKAGE_REVISION"
fi
DEB_VERSION="$VERSION" ./build_deb.sh --skip-tests

mkdir -p dist
mv "umbra-code-editor_${VERSION}_amd64.deb" "dist/umbra-code-editor_${VERSION}_${LABEL}_amd64.deb"
ls -l dist
