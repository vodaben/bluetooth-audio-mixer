#!/usr/bin/env bash
# Build a release binary for Proxmox VE 9 (Debian 13, x86_64).
# Needs a Linux x86_64 host with glibc <= 2.41, Rust, and libdbus-1-dev + pkg-config.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release
mkdir -p dist
install -m 0755 target/release/bluetooth-audio-mixer dist/bluetooth-audio-mixer
strip dist/bluetooth-audio-mixer
echo "Built dist/bluetooth-audio-mixer (max glibc: $(objdump -T dist/bluetooth-audio-mixer | grep -oE 'GLIBC_[0-9.]+' | sort -Vu | tail -1))"
