#!/usr/bin/env bash
# Builds the snapshot the browser restores instead of booting:
# target/web/snapshot/snapshot.bin and snapshot.json, which the dev server
# serves under /snapshot/.
#
#   bash scripts/build-snapshot.sh [KERNEL] [CHUNKED_DISK_DIR] [OUT_DIR]
#
# Run build-linux.sh, build-rootfs.sh and chunk-rootfs.sh first. The
# snapshot is taken over the *chunked* disk, so the disk identity it records
# is the chunk manifest's id, which is what the browser's disk has. The
# machine is the browser's: 256 MiB of RAM and the command line the page
# boots with (RAM_MIB and CMDLINE below must match `ramMiB` and `DISK_CMDLINE`
# in web/src/main.ts; web/tests/snapshot.unit.ts checks that they do). The
# device layout comes from `Board::new`, which a test in rvpod-cli compares
# with the browser's machine.
#
# The snapshot is valid for every build of the emulator with the same state
# identity (see "Snapshots" in the README), so it need not be rebuilt for a
# change to the page. A change to the emulator's state-defining crates needs
# a new one, and until it is built the page cold boots and says why.
#
# The output directory is what phase 6c uploads.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

kernel=${1:-target/linux/Image}
chunked=${2:-target/web/rootfs}
out=${3:-target/web/snapshot}

RAM_MIB=256
CMDLINE="console=ttyS0 earlycon=sbi root=/dev/vda rw init=/sbin/rvpod-init"
# The shell's prompt: the snapshot is taken once the console ends with it, so
# a restored guest is at a prompt and not part way through starting.
PROMPT="rvpod# "

if [ ! -f "$kernel" ]; then
    echo "$kernel is missing: run scripts/build-linux.sh first" >&2
    exit 1
fi
if [ ! -f "$chunked/manifest.json" ]; then
    echo "$chunked/manifest.json is missing: run scripts/chunk-rootfs.sh first" >&2
    exit 1
fi

rm -rf "$out"
mkdir -p "$out"
cargo run --release -q -p rvpod-cli -- snapshot "$kernel" \
    --chunked "$chunked" \
    --append "$CMDLINE" \
    --ram-mib "$RAM_MIB" \
    --wait-for "$PROMPT" \
    --out "$out/snapshot.bin" \
    --json "$out/snapshot.json" 2> >(tail -n 3 >&2)
ls -l "$out"
