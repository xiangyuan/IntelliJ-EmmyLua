#!/usr/bin/env bash
# Builds luadbg.dylib (universal arm64 + x86_64) for the Unity Editor on macOS.
#
#   scripts/build-mac-universal.sh [UNITY_PLUGIN_DIR]
#
# If UNITY_PLUGIN_DIR (e.g. <project>/Assets/Plugins/Editor) is given, the dylib is copied there.
set -euo pipefail

cd "$(dirname "$0")/.."

TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)
for t in "${TARGETS[@]}"; do
  rustup target list --installed | grep -qx "$t" || rustup target add "$t"
  MACOSX_DEPLOYMENT_TARGET=11.0 cargo build --release --target "$t"
done

OUT=target/universal
mkdir -p "$OUT"
lipo -create \
  target/aarch64-apple-darwin/release/libluadbg.dylib \
  target/x86_64-apple-darwin/release/libluadbg.dylib \
  -output "$OUT/luadbg.dylib"
install_name_tool -id @rpath/luadbg.dylib "$OUT/luadbg.dylib"
codesign -f -s - "$OUT/luadbg.dylib"

file "$OUT/luadbg.dylib"
nm -gU "$OUT/luadbg.dylib" | grep ' _luadbg_' | sort -u -k3

if [[ $# -ge 1 ]]; then
  mkdir -p "$1"
  cp -f "$OUT/luadbg.dylib" "$1/"
  echo "copied to $1/luadbg.dylib (restart the Unity Editor to reload native plugins)"
fi
