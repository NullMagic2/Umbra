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

# Provision the system SDK outside the editor checkout. Rust rlibs are
# compiler-specific, so rebuild the SDK in isolation on a compiler mismatch.
release=https://github.com/NullMagic2/HexTk/releases/download
sdk=/usr/lib/x86_64-linux-gnu/hextk
# A release builder may mount the verified SDK outside the checkout.
if [[ -n "${HEXTK_SDK_DEB:-}" ]]; then
    cp "$HEXTK_SDK_DEB" /tmp/hextk.deb
else
    curl -fsSL --retry 3 -o /tmp/hextk.deb "$release/v0.6.0-18/libhextk-dev_0.6.0-18_amd64.deb"
fi
echo "1284f23ca62053299a93d4e490cb27f7b22904d214f9d822db82353507bdb9b4  /tmp/hextk.deb" | sha256sum -c -
dpkg-deb --fsys-tarfile /tmp/hextk.deb | tar -x -C / ./usr/share/hextk/rust-vendor
if rustc -vV | cmp -s - <(dpkg-deb --fsys-tarfile /tmp/hextk.deb | tar -xOf - ".$sdk/rustc.txt"); then
    dpkg-deb --fsys-tarfile /tmp/hextk.deb | tar -x -C / ".$sdk"
else
    # The SDK links to exact distro sources in /usr/share/cargo/registry.
    # Stage only those sources, without installing Ubuntu binaries on other distributions.
    stage_source() {
        local name=$1 revision=$2 digest=$3
        local crate=${name//-/_}-${revision%-*}
        local file=librust-${name}-dev_${revision}_amd64.deb
        [[ -f /usr/share/cargo/registry/$crate/Cargo.toml ]] && return 0
        curl -fsSL --retry 3 -o "/tmp/$file" "https://archive.ubuntu.com/ubuntu/pool/universe/r/rust-$name/$file"
        echo "$digest  /tmp/$file" | sha256sum -c -
        dpkg-deb --fsys-tarfile "/tmp/$file" | tar -x -C / "./usr/share/cargo/registry/$crate"
    }
    stage_source itoa 1.0.15-1 9af14ae82dc919917680a289d4375e475174fce5e9d62e45fc74a6e8b039fcc0
    stage_source memchr 2.7.6-1 ecab92b25726b72237d5d67e59272910ee48f60aa283f4d9120d84cd9910cf00
    stage_source ryu 1.0.22-1 f0dfb08c35ab5ded81cc4f07b915ebeb8f975d336709760a1c31c80836ae5d1a
    stage_source serde 1.0.228-3 39d3257c936ff286b6fcef75f4a3ed0d49c1760afe1573f4c5be6bbe69c5992d
    stage_source serde-core 1.0.228-2 ab20f8412257475962fdeba7574e0184dc15c2da52fa6ba905dd50104e9191da
    stage_source serde-derive 1.0.228-2 15c4d98b9e875d2a987434813c5ceceedbae63f0cae5ef0c2d66899d58896943
    stage_source serde-json 1.0.145-2 6d12fa4d007ed16d74412782b85904815380ed6d763001da06cb9f1e406d5070
    curl -fsSL --retry 3 -o /tmp/hextk.tar.gz "$release/v0.6.0-18/hextk-0.6.0-18-src.tar.gz"
    echo "639b9bf24590a4876b0275c1f280021e3431ec30d18c8a0f7441d1a184dc02a6  /tmp/hextk.tar.gz" | sha256sum -c -
    tar -xzf /tmp/hextk.tar.gz -C /tmp hextk-0.6.0-18/packaging
    bash /tmp/hextk-0.6.0-18/packaging/install-prebuilt.sh / /tmp/hextk-build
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
