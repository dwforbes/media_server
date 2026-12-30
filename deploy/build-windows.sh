#!/bin/sh
# Build the Windows programs on this machine, and put them in one folder
# with their installer, ready to copy to the Windows box. Needs zig and
# cargo-zigbuild (brew install zig; cargo install cargo-zigbuild).
set -e
cd "$(dirname "$0")/.."
TARGET=x86_64-pc-windows-gnu
OUT=target/windows

rustup target add "$TARGET"
cargo zigbuild --release --target "$TARGET" \
    -p media-server -p media-scanner -p media-enrich -p media-announcer
mkdir -p "$OUT"
for p in media-server media-scanner media-enrich media-announcer; do
    cp "target/$TARGET/release/$p.exe" "$OUT/"
done
cp deploy/install-windows.ps1 "$OUT/"

echo "Copy this folder to the Windows box: $PWD/$OUT"
echo "The top of install-windows.ps1 says how to run it there."
