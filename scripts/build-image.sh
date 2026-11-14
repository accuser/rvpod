#!/usr/bin/env bash
# Builds the disk for an OCI image: scripts/build-image.sh REF [OUT]
#
#   bash scripts/build-image.sh python:3-alpine
#   bash scripts/build-image.sh docker.io/library/alpine:3.20 target/images/alpine.ext4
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
# Attach the disk as the second disk, after the root disk from
# build-rootfs.sh; see "Images" in the README. Cut it for the browser with
#
#   bash scripts/chunk-rootfs.sh target/images/NAME.ext4 target/web/images/NAME
#
# It needs e2fsprogs and, unless it runs as root, fakeroot. Environment:
#   IMAGE_SIZE        disk size in MiB (default: worked out from the image)
#   RVPOD             an rvpod binary to use (default: build target/release/rvpod)
#   RVPOD_OCI_CACHE   the blob cache (default: target/oci-cache)

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

ref=${1:?usage: build-image.sh REF [OUT]}
name=$(printf '%s' "$ref" | tr -c 'A-Za-z0-9' '-' | sed 's/-*$//')
out=${2:-target/images/$name.ext4}
cache=${RVPOD_OCI_CACHE:-target/oci-cache}

if [ -z "${RVPOD:-}" ]; then
    cargo build --release -q -p rvpod-cli
    RVPOD=$root/target/release/rvpod
fi

mkdir -p "$(dirname "$out")"
digest=$("$RVPOD" image build "$ref" --out "$out" --cache "$cache" ${IMAGE_SIZE:+--size "$IMAGE_SIZE"})
echo "built $out ($(du -h --apparent-size "$out" | cut -f1)) from $ref, manifest $digest"
