#!/usr/bin/env bash
# Cross-compiles luadbg.dll (Windows x86_64) from macOS/Linux using mingw-w64.
#
#   scripts/build-win-x64-cross.sh [UNITY_PLUGIN_DIR]
#
# Requires: x86_64-w64-mingw32-gcc (macOS: `brew install mingw-w64`).
set -euo pipefail

cd "$(dirname "$0")/.."

if ! command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
  echo "error: x86_64-w64-mingw32-gcc not found (on macOS: brew install mingw-w64)" >&2
  exit 1
fi

TARGET=x86_64-pc-windows-gnu
rustup target list --installed | grep -qx "$TARGET" || rustup target add "$TARGET"

CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
RUSTFLAGS="-C link-arg=-static-libgcc" \
  cargo build --release --target "$TARGET"

OUT=target/windows-x64
mkdir -p "$OUT"
cp -f "target/$TARGET/release/luadbg.dll" "$OUT/luadbg.dll"

if command -v x86_64-w64-mingw32-objdump >/dev/null 2>&1; then
  IMPORTS="$(x86_64-w64-mingw32-objdump -p "$OUT/luadbg.dll" | grep 'DLL Name:' || true)"
  echo "$IMPORTS"
  if echo "$IMPORTS" | grep -Eiq 'libgcc|libwinpthread|libstdc\+\+'; then
    echo "error: unexpected mingw runtime DLL dependency detected" >&2
    exit 1
  fi
  x86_64-w64-mingw32-objdump -p "$OUT/luadbg.dll" | grep 'luadbg_'
fi

if [[ $# -ge 1 ]]; then
  mkdir -p "$1"
  cp -f "$OUT/luadbg.dll" "$1/luadbg.dll"
  echo "copied to $1/luadbg.dll (restart the Unity Editor to reload native plugins)"
fi
