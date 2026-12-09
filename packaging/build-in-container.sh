#!/usr/bin/env bash
# Builds the .deb inside a clean Debian/Ubuntu container so the package matches that
# distribution's libraries. Usage: build-in-container.sh <distribution label>
set -euo pipefail
LABEL="${1:?distribution label, for example debian13}"
export DEBIAN_FRONTEND=noninteractive

apt-get update
apt-get install -y --no-install-recommends \
    ca-certificates curl build-essential cmake pkg-config libclang-dev libssl-dev dpkg-dev python3 git \
    libgtk-3-dev libwebkit2gtk-4.1-dev libsoup-3.0-dev \
    libgl1-mesa-dev libegl1-mesa-dev libglu1-mesa-dev \
    libxkbcommon-dev libwayland-dev libx11-dev libxtst-dev libsm-dev libice-dev \
    libpng-dev libjpeg-dev libexpat1-dev libtiff-dev zlib1g-dev

curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"

export CARGO_TARGET_DIR=/tmp/umbra-target
./build_deb.sh --skip-tests

VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)"
mkdir -p dist
mv "umbra-code-editor_${VERSION}_amd64.deb" "dist/umbra-code-editor_${VERSION}_${LABEL}_amd64.deb"
ls -l dist
