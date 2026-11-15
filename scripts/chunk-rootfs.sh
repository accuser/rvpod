#!/usr/bin/env bash
# Cuts the Alpine root disk into the chunks and manifest the browser fetches:
# target/web/rootfs/manifest.json and target/web/rootfs/chunks/<sha-256>.
# The dev server (web/serve.mjs) serves that directory under /disk/.
#
#   bash scripts/chunk-rootfs.sh [IMAGE] [OUT_DIR] [CHUNK_KIB]
#
# Run build-rootfs.sh first. It cuts any disk: an image disk from
# build-image.sh goes the same way, into a directory of its own, e.g.
# `bash scripts/chunk-rootfs.sh target/images/python-3-alpine.ext4
# target/web/images/python-3-alpine`. The chunk size defaults to what `rvpod
# chunk-image` uses. Phase 6 publishes the same output to a CDN: chunks are
# named by their hash, so they can be cached for ever.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

image=${1:-target/linux/rootfs.ext4}
out=${2:-target/web/rootfs}

if [ ! -f "$image" ]; then
    echo "$image is missing: run scripts/build-rootfs.sh first" >&2
    exit 1
fi

# A fresh directory, so chunks of an earlier image do not pile up.
rm -rf "$out"
args=("$image" "$out")
if [ -n "${3:-}" ]; then
    args+=(--chunk-kib "$3")
fi
cargo run --release -q -p rvpod-cli -- chunk-image "${args[@]}"
