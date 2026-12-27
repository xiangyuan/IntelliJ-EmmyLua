#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CRATE_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_ROOT="$(cd "${CRATE_DIR}/../.." && pwd)"

ARCH="$(uname -m)"
if [[ "${ARCH}" == "aarch64" || "${ARCH}" == "arm64" ]]; then
  OUT_SUBDIR="linux/arm64"
else
  OUT_SUBDIR="linux/x64"
fi

echo "[emmy_luals] Building release binary for Linux (${ARCH})..."
(cd "${CRATE_DIR}" && cargo build --release)

OUT_DIR="${REPO_ROOT}/src/main/resources/luals/${OUT_SUBDIR}"
mkdir -p "${OUT_DIR}"
cp "${CRATE_DIR}/target/release/emmy_luals" "${OUT_DIR}/emmy_luals"
chmod +x "${OUT_DIR}/emmy_luals"
echo "[emmy_luals] Installed -> ${OUT_DIR}/emmy_luals"
