#!/usr/bin/env bash
# Builds the disk for an OCI image: scripts/build-image.sh REF [OUT]
#
#   bash scripts/build-image.sh python:3-alpine
#   bash scripts/build-image.sh docker.io/library/alpine:3.20 target/images/alpine.ext4
#   bash scripts/build-image.sh lock:python
#
# `lock:NAME` is an image of guest/images.lock (scripts/image-lock.sh): built
# from the digest it pins, to the path its tag names. CI, the deploy and the
# nightly run all build this way, so what is tested is what is released.
#
# Pulls the linux/riscv64 image REF from its registry (anonymously), checks every
# blob against its digest, and writes an ext4 disk holding the crun bundle
# (config.json and rootfs/) to OUT, by default target/images/<name>.ext4 with
# the reference's punctuation turned into hyphens. Blobs are cached by digest
# in target/oci-cache (RVPOD_OCI_CACHE changes it), so a rebuild of an image
# pinned by digest, or of one whose layers are all cached, needs only the
# manifests. The resolved manifest digest is printed last (and logged as
# the build runs): to pin an image, build it as NAME@sha256:...
#
# Python's bytecode is compiled into the disk (rvpod image build
# --precompile): the image's own Python is run over its library in the guest,
# in a container made from the disk, and the .pyc files it writes are put in
# the image before the disk is made. python:3-alpine ships none, and without
# them each start compiles every module it imports, in the emulator, which
# costs seconds apiece. It needs the guest: the kernel and root disk from
# build-linux.sh and build-rootfs.sh, which takes minutes of emulated time to
# run. PRECOMPILE=0 skips it, for an image that has no Python.
#
# Attach the disk as the second disk, after the root disk from
# build-rootfs.sh; see "Images" in the README. Cut it for the browser with
#
#   bash scripts/chunk-rootfs.sh target/images/NAME.ext4 target/web/images/NAME
#
# It needs e2fsprogs and, unless it runs as root, fakeroot. Environment:
#   IMAGE_SIZE        disk size in MiB (default: worked out from the image)
#   PRECOMPILE        0 to leave Python's bytecode out (default: 1)
#   KERNEL            the guest's kernel for it (default: target/linux/Image)
#   ROOT_DISK         the guest's root disk for it (default: target/linux/rootfs.ext4)
#   RVPOD             an rvpod binary to use (default: build target/release/rvpod)
#   RVPOD_OCI_CACHE   the blob cache (default: target/oci-cache)

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

ref=${1:?usage: build-image.sh REF|lock:NAME [OUT]}
named=$ref
case $ref in
    lock:*)
        named=$(bash "$root/scripts/image-lock.sh" "${ref#lock:}" tag)
        ref=$(bash "$root/scripts/image-lock.sh" "${ref#lock:}" ref)
        ;;
esac
name=$(printf '%s' "$named" | tr -c 'A-Za-z0-9' '-' | sed 's/-*$//')
out=${2:-target/images/$name.ext4}
cache=${RVPOD_OCI_CACHE:-target/oci-cache}

if [ -z "${RVPOD:-}" ]; then
    cargo build --release -q -p rvpod-cli
    RVPOD=$root/target/release/rvpod
fi

precompile=()
if [ "${PRECOMPILE:-1}" != 0 ]; then
    kernel=${KERNEL:-target/linux/Image}
    root_disk=${ROOT_DISK:-target/linux/rootfs.ext4}
    for file in "$kernel" "$root_disk"; do
        if [ ! -f "$file" ]; then
            echo "$file is missing: run build-linux.sh and build-rootfs.sh first, or set PRECOMPILE=0" >&2
            exit 1
        fi
    done
    precompile=(--precompile --kernel "$kernel" --root-disk "$root_disk")
fi

mkdir -p "$(dirname "$out")"
digest=$("$RVPOD" image build "$ref" --out "$out" --cache "$cache" ${IMAGE_SIZE:+--size "$IMAGE_SIZE"} ${precompile[@]+"${precompile[@]}"})
echo "built $out ($(du -h --apparent-size "$out" | cut -f1)) from $ref, manifest $digest"
