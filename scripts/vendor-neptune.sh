#!/bin/sh
# Fetch neptune-core v0.20.1 into vendor/ and apply the wasm32 patch.
set -eu
cd "$(dirname "$0")/.."
REV=404f73795b7281c341687727c5c82a9a540b4b28
DEST=vendor/neptune-core
if [ ! -d "$DEST/.git" ]; then
  mkdir -p vendor
  git clone --quiet https://github.com/Neptune-Crypto/neptune-core.git "$DEST"
fi
# By the full commit hash, never by the tag: a moved tag must not move the code.
git -C "$DEST" fetch --quiet origin "$REV"
git -C "$DEST" checkout --quiet --force "$REV"
test "$(git -C "$DEST" rev-parse HEAD)" = "$REV"
test -z "$(git -C "$DEST" status --porcelain)" || { echo "vendor/neptune-core has local changes" >&2; exit 1; }
git -C "$DEST" apply ../../patches/neptune-core-wasm32.patch
echo "vendor/neptune-core at v0.20.1 ($REV) with patches/neptune-core-wasm32.patch"
