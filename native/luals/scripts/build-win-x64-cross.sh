#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CRATE_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$CRATE_DIR/../.." && pwd)"

if ! command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
  echo "error: x86_64-w64-mingw32-gcc not found. Install via: brew install mingw-w64" >&2
  exit 1
fi

echo "[emmy_luals] Cross-compiling release binary for Windows x64 (x86_64-pc-windows-gnu)..."
(
  cd "$CRATE_DIR"
  CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
  RUSTFLAGS="-C link-arg=-static-libgcc" \
  cargo build --release --target x86_64-pc-windows-gnu
)

OUT_DIR="$REPO_ROOT/src/main/resources/luals/windows/x64"
mkdir -p "$OUT_DIR"
cp "$CRATE_DIR/target/x86_64-pc-windows-gnu/release/emmy_luals.exe" "$OUT_DIR/emmy_luals.exe"
echo "[emmy_luals] Installed -> $OUT_DIR/emmy_luals.exe"
