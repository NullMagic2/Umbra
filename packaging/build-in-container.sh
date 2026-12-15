#!/usr/bin/env bash
# Builds the .deb inside a clean Debian/Ubuntu container so the package matches that
# distribution's libraries. Usage: build-in-container.sh <distribution label>
set -euo pipefail
LABEL="${1:?distribution label, for example debian13}"
export DEBIAN_FRONTEND=noninteractive

apt-get update
apt-get install -y --no-install-recommends \
    ca-certificates curl build-essential dpkg-dev python3 git

# Only the Rust sources are shared. Compile and link on the target distribution.
if [[ ! -f /usr/share/cargo/registry/serde_json-1.0.145/Cargo.toml ]]; then
    pkg=/tmp/serde-json-dev.deb
    curl -fsSL --retry 3 -o "$pkg" \
        https://archive.ubuntu.com/ubuntu/pool/universe/r/rust-serde-json/librust-serde-json-dev_1.0.145-2_amd64.deb
    echo "6d12fa4d007ed16d74412782b85904815380ed6d763001da06cb9f1e406d5070  $pkg" | sha256sum -c -
    dpkg-deb --fsys-tarfile "$pkg" | tar -x -C / ./usr/share/cargo/registry/serde_json-1.0.145
fi
export CARGO_BUILD_JOBS=2

curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"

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
