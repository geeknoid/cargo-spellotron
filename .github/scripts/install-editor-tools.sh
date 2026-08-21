#!/usr/bin/env bash
# Downloads pinned Neovim and Helix release builds for the editor client tests, into the directory
# given as the first argument (default: ./.editor-tools). Prints the environment the test runners
# want; when GITHUB_ENV is set it also appends them, so a CI job can use the editors in later steps.
#
# The apt versions of these editors are too old on some runners — the Neovim tests use client APIs
# that only exist in recent releases — so a pinned download is what keeps the tests reproducible.
set -euo pipefail

NVIM_VERSION="${NVIM_VERSION:-v0.11.2}"
HELIX_VERSION="${HELIX_VERSION:-25.07.1}"

dest="${1:-$PWD/.editor-tools}"
mkdir -p "$dest"
cd "$dest"

if [ ! -x "nvim-linux-x86_64/bin/nvim" ]; then
  echo "Downloading Neovim $NVIM_VERSION..."
  curl -fsSL -o nvim.tar.gz \
    "https://github.com/neovim/neovim/releases/download/${NVIM_VERSION}/nvim-linux-x86_64.tar.gz"
  tar xzf nvim.tar.gz
  rm -f nvim.tar.gz
fi

if [ ! -x "helix-${HELIX_VERSION}-x86_64-linux/hx" ]; then
  echo "Downloading Helix $HELIX_VERSION..."
  curl -fsSL -o helix.tar.xz \
    "https://github.com/helix-editor/helix/releases/download/${HELIX_VERSION}/helix-${HELIX_VERSION}-x86_64-linux.tar.xz"
  tar xf helix.tar.xz
  rm -f helix.tar.xz
fi

nvim_bin="$dest/nvim-linux-x86_64/bin/nvim"
hx_bin="$dest/helix-${HELIX_VERSION}-x86_64-linux/hx"
helix_runtime="$dest/helix-${HELIX_VERSION}-x86_64-linux/runtime"

"$nvim_bin" --version | head -1
"$hx_bin" --version

if [ -n "${GITHUB_ENV:-}" ]; then
  {
    echo "NVIM=$nvim_bin"
    echo "HX=$hx_bin"
    echo "HELIX_RUNTIME=$helix_runtime"
  } >> "$GITHUB_ENV"
fi

echo "NVIM=$nvim_bin"
echo "HX=$hx_bin"
echo "HELIX_RUNTIME=$helix_runtime"
