#!/usr/bin/env bash
# Reads, checks and updates guest/images.lock, the images the browser runs,
# pinned by digest.
#
#   bash scripts/image-lock.sh NAME tag|ref|index|manifest   print one field
#   bash scripts/image-lock.sh --update NAME                 pin what the tag names now
#   bash scripts/image-lock.sh --check NAME                  exit 1, saying so, if the tag has moved
#
# `ref` is what to build from: the repository and the manifest digest
# (`python@sha256:...`, which scripts/build-image.sh takes as `lock:NAME`).
# `--update` and `--check` ask the registry for the tag's digest by a HEAD
# request, which Docker Hub does not count against its pull limits, and fail
# if only the mirror answered (a mirror may hold a tag from before it moved);
# `--update` then resolves the riscv64 manifest, which is two manifest pulls.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
lock=$root/guest/images.lock

field() { # NAME FIELD
    local name=$1 want=$2 line
    line=$(awk -v n="$name" '!/^#/ && NF && $1 == n { print; exit }' "$lock")
    [ -n "$line" ] || { echo "image-lock: no image called '$name' in guest/images.lock" >&2; exit 1; }
    set -- $line
    case $want in
        tag) echo "$2" ;;
        index) echo "$3" ;;
        manifest) echo "$4" ;;
        ref) echo "${2%%[:@]*}@$4" ;;
        *) echo "image-lock: unknown field '$want' (tag, ref, index or manifest)" >&2; exit 64 ;;
    esac
}

rvpod() {
    if [ -z "${RVPOD:-}" ]; then
        (cd "$root" && cargo build --release -q -p rvpod-cli)
        RVPOD=$root/target/release/rvpod
    fi
    "$RVPOD" "$@"
}

case ${1:-} in
    --update)
        name=${2:?usage: image-lock.sh --update NAME}
        tag=$(field "$name" tag)
        index=$(rvpod image digest "$tag" --primary-only)
        manifest=$(rvpod image resolve "$tag")
        tmp=$(mktemp "$lock.XXXXXX")
        awk -v n="$name" -v t="$tag" -v i="$index" -v m="$manifest" \
            '!/^#/ && NF && $1 == n { print n, t, i, m; next } { print }' "$lock" > "$tmp"
        mv "$tmp" "$lock"
        echo "$name: $tag is $manifest for linux/riscv64 (index $index)"
        ;;
    --check)
        name=${2:?usage: image-lock.sh --check NAME}
        tag=$(field "$name" tag)
        pinned=$(field "$name" index)
        now=$(rvpod image digest "$tag" --primary-only)
        if [ "$now" != "$pinned" ]; then
            echo "$tag has moved: guest/images.lock pins $pinned, the registry says $now" >&2
            exit 1
        fi
        echo "$tag is still $pinned"
        ;;
    "")
        echo "usage: image-lock.sh NAME tag|ref|index|manifest | --update NAME | --check NAME" >&2
        exit 64
        ;;
    *) field "$1" "${2:?usage: image-lock.sh NAME tag|ref|index|manifest}" ;;
esac
