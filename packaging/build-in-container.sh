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

# Provision the system SDK outside the editor checkout. Rust rlibs are
# compiler-specific, so rebuild the SDK in isolation on a compiler mismatch.
release=https://github.com/NullMagic2/HexTk/releases/download
sdk=/usr/lib/x86_64-linux-gnu/hextk
# A release builder may mount the verified SDK outside the checkout.
if [[ -n "${HEXTK_SDK_DEB:-}" ]]; then
    cp "$HEXTK_SDK_DEB" /tmp/hextk.deb
else
    curl -fsSL --retry 3 -o /tmp/hextk.deb "$release/v0.6.0-10/libhextk-dev_0.6.0-10_amd64.deb"
fi
echo "82fb8eb99d08ab904be54645fc08518a8b4cd523380ee4e2a33cb6b538ec5fa2  /tmp/hextk.deb" | sha256sum -c -
dpkg-deb --fsys-tarfile /tmp/hextk.deb | tar -x -C / ./usr/share/hextk/rust-vendor
if rustc -vV | cmp -s - <(dpkg-deb --fsys-tarfile /tmp/hextk.deb | tar -xOf - ".$sdk/rustc.txt"); then
    dpkg-deb --fsys-tarfile /tmp/hextk.deb | tar -x -C / ".$sdk"
else
    curl -fsSL --retry 3 -o /tmp/hextk.tar.gz "$release/v0.6.0-10/hextk-0.6.0-10-src.tar.gz"
    echo "17d409d31291a8106ca31f3865088ee5ef98109ffbe22b129ce24462d9b8eb9d  /tmp/hextk.tar.gz" | sha256sum -c -
    tar -xzf /tmp/hextk.tar.gz -C /tmp hextk-0.6.0-10/packaging
    bash /tmp/hextk-0.6.0-10/packaging/install-prebuilt.sh / /tmp/hextk-build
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
