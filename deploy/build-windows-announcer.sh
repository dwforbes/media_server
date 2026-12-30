#!/bin/sh
# Build the Windows announcer on this machine, and put it in one folder
# with its installer, ready to copy to the Windows box. Needs zig and
# cargo-zigbuild (brew install zig; cargo install cargo-zigbuild).
set -e
cd "$(dirname "$0")/.."
TARGET=x86_64-pc-windows-gnu
OUT=target/windows-announcer

rustup target add "$TARGET"
cargo zigbuild --release --target "$TARGET" -p media-announcer
mkdir -p "$OUT"
cp "target/$TARGET/release/media-announcer.exe" deploy/install-windows-announcer.ps1 "$OUT/"

echo "Copy this folder to the Windows box: $PWD/$OUT"
echo "There, in PowerShell opened as administrator, in that folder:"
echo "  powershell -ExecutionPolicy Bypass -File install-windows-announcer.ps1 -Server <media server address>"
