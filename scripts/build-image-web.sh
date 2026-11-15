#!/usr/bin/env bash
# Makes what the browser needs to run an image's container: the image's disk
# cut into chunks, and the snapshot of the machine with that disk attached and
# the image's own command running (the Python REPL, at its prompt).
#
#   target/web/images/NAME/manifest.json, chunks/<sha-256>
#   target/web/images/NAME/snapshot/snapshot.bin and snapshot.json
#
# The dev server serves it under /image/ (`node serve.mjs --image DIR`); the
# deploy publishes the same files under images/NAME/.
#
#   bash scripts/build-image-web.sh [NAME] [IMAGE_DISK] [WAIT_FOR]
#
# Run build-linux.sh, build-rootfs.sh, chunk-rootfs.sh and build-image.sh
# first (build-image.sh builds the disk with its bytecode compiled in: without
# it the REPL takes minutes to reach its prompt, and so does the snapshot). The
# snapshot is of the browser's machine with an image: 256 MiB of RAM, the root
# disk chunked, the image disk chunked and read-only as the second disk, and the
# command line the page boots with. WAIT_FOR is the text the container's
# terminal ends with when it is ready: the REPL's `>>> `.
#
# A snapshot is of one layout, so it is rebuilt when the root disk, the image or
# the emulator's state changes; until it is, the page cold boots and says why.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

name=${1:-python}
image=${2:-target/images/python-3-alpine.ext4}
wait_for=${3:->>> }
kernel=${KERNEL:-target/linux/Image}
rootfs=${ROOTFS_CHUNKED:-target/web/rootfs}
out=target/web/images/$name

RAM_MIB=256
CMDLINE="console=ttyS0 earlycon=sbi root=/dev/vda rw init=/sbin/rvpod-init"
PROMPT="rvpod# "

for need in "$kernel" "$image" "$rootfs/manifest.json"; do
    if [ ! -f "$need" ]; then
        echo "$need is missing: see the header of this script for what to run first" >&2
        exit 1
    fi
done

bash scripts/chunk-rootfs.sh "$image" "$out"
mkdir -p "$out/snapshot"
cargo run --release -q -p rvpod-cli -- snapshot "$kernel" \
    --chunked "$rootfs" \
    --chunked "$out,ro" \
    --append "$CMDLINE" \
    --ram-mib "$RAM_MIB" \
    --wait-for "$PROMPT" \
    --container "$wait_for" \
    --out "$out/snapshot/snapshot.bin" \
    --json "$out/snapshot/snapshot.json" 2> >(tail -n 3 >&2)
ls -l "$out/snapshot"
