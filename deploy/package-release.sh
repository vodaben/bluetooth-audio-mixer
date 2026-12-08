#!/usr/bin/env bash
# Build release archives for linux amd64 and arm64 into release/.
#   ./deploy/package-release.sh v0.1.0
# Needs Rust with the aarch64-unknown-linux-gnu target, cargo-zigbuild (with zig),
# pkg-config, and libdbus-1-dev for both amd64 and arm64 (Debian/Ubuntu multiarch).
# Binaries target glibc 2.30, so they run on Debian 11+, Ubuntu 20.04+ and Raspberry Pi OS bullseye+.
set -euo pipefail
VERSION="${1:?usage: $0 <version, e.g. v0.1.0>}"
GLIBC=2.30
cd "$(dirname "$0")/.."
mkdir -p release
for pair in amd64:x86_64 arm64:aarch64; do
  arch=${pair%%:*}; triple=${pair##*:}-unknown-linux-gnu
  if [ "$arch" = arm64 ]; then
    export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_SYSROOT_DIR=/
    export PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig
  fi
  cargo zigbuild --release --locked --target "$triple.$GLIBC"
  name="bluetooth-audio-mixer-$VERSION-linux-$arch"
  stage="$(mktemp -d)/$name"
  mkdir -p "$stage/dist"
  install -m 0755 "target/$triple/release/bluetooth-audio-mixer" "$stage/dist/bluetooth-audio-mixer"
  cp -r deploy README.md LICENSE "$stage/"
  tar --owner=0 --group=0 -C "$(dirname "$stage")" -czf "release/$name.tar.gz" "$name"
done
(cd release && sha256sum bluetooth-audio-mixer-"$VERSION"-linux-*.tar.gz > SHA256SUMS)
ls -l release
