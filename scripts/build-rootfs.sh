#!/usr/bin/env bash
# Builds target/linux/rootfs.ext4: an Alpine riscv64 root filesystem with
# the packages in guest/packages installed by Alpine's own apk, guest/init
# as /sbin/rvpod-init, the guest agent as /sbin/rvpod-agent, guest/bundle as
# /usr/local/bin/rvpod-bundle, guest/image-bundle as
# /usr/local/bin/rvpod-image-bundle and guest/apk as /usr/local/bin/apk.
#
# Run scripts/build-linux.sh first: this script uses its kernel and the
# Alpine files it downloaded and verified. It builds the guest agent (a
# static riscv64 musl binary) and, unless RVPOD names one, rvpod itself,
# with cargo. It needs e2fsprogs and, unless it runs as root, fakeroot.
#
# The image is built in two steps. The host lays out the minirootfs, stages
# the package files in /var/cache/rvpod and makes an ext4 image of it with
# mkfs.ext4 -d. Then rvpod boots that image with guest/provision as init,
# which runs `apk add` on the staged files inside the guest, so install
# scripts run and apk's database is real: `apk info` works in the finished
# guest. Nothing downloaded runs on the host.
#
# The first step runs under fakeroot when the builder is not root, so files
# keep the owners the minirootfs gives them (root, and group shadow for
# /etc/shadow) instead of the builder's uid, and every machine builds the
# same tree.
#
# Environment:
#   ROOTFS_SIZE   image size (default: 256M)
#   RVPOD         an rvpod binary to use (default: build target/release/rvpod)

set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=$ROOT/target/linux
DOWNLOADS=$ROOT/.guest-build/alpine
STAGE=$ROOT/.guest-build/rootfs-disk
ROOTFS_SIZE=${ROOTFS_SIZE:-256M}
IMAGE=$OUT/rootfs.ext4.part
AGENT=$ROOT/target/riscv64gc-unknown-linux-musl/release/rvpod-agent

# Step one, as (fake) root: lay out the tree and make the image.
if [ "${1:-}" = --stage ]; then
  packages=()
  while read -r kind path sha256; do
    case "$kind" in
      rootfs | apk) ;;
      *) continue ;; # comments
    esac
    file=$DOWNLOADS/${path##*/}
    # build-linux.sh downloaded these; check them again before use.
    echo "$sha256  $file" | sha256sum -c --quiet
    if [ "$kind" = rootfs ]; then
      # As root, tar keeps the archive's owners as well as its modes.
      (umask 022 && tar -xzf "$file" -C "$STAGE" --same-permissions --same-owner)
    else
      packages+=("$file")
    fi
  done < "$ROOT/guest/alpine.lock"
  # The guest reaches Alpine's mirror through the relay (phase 8), over https,
  # which is what the minirootfs lists already; the allow-list has the name,
  # and the guest's resolver is the host's stack (guest/init sets the rest up).
  # Check the repositories are https, so a release that changed that is noticed.
  if grep -qv '^https://dl-cdn.alpinelinux.org/alpine/' "$STAGE/etc/apk/repositories"; then
    echo "error: the minirootfs's apk repositories are not https://dl-cdn.alpinelinux.org/alpine/..." >&2
    exit 1
  fi
  # The resolver is baked in: init must not write to the disk at boot.
  echo "nameserver 10.0.2.2" > "$STAGE/etc/resolv.conf"
  chmod 644 "$STAGE/etc/resolv.conf"
  install -d -m 755 -o 0 -g 0 "$STAGE/var/cache/rvpod"
  install -m 644 -o 0 -g 0 "${packages[@]}" "$STAGE/var/cache/rvpod/"
  install -m 755 -o 0 -g 0 "$ROOT/guest/init" "$STAGE/sbin/rvpod-init"
  install -m 755 -o 0 -g 0 "$AGENT" "$STAGE/sbin/rvpod-agent"
  install -d -m 755 -o 0 -g 0 "$STAGE/usr/local/bin"
  install -m 755 -o 0 -g 0 "$ROOT/guest/bundle" "$STAGE/usr/local/bin/rvpod-bundle"
  install -m 755 -o 0 -g 0 "$ROOT/guest/image-bundle" "$STAGE/usr/local/bin/rvpod-image-bundle"
  # apk, but `apk info` does not open the https repositories (see the script).
  install -m 755 -o 0 -g 0 "$ROOT/guest/apk" "$STAGE/usr/local/bin/apk"
  install -m 755 -o 0 -g 0 "$ROOT/guest/provision" "$STAGE/sbin/rvpod-provision"
  mkfs.ext4 -q -F -L rvpod-root -d "$STAGE" "$IMAGE" "$ROOTFS_SIZE"
  exit 0
fi

echo "building the guest agent"
# RUSTFLAGS, if set (CI sets it), replaces .cargo/config.toml's per-target
# rustflags instead of adding to them, so the static-linking flags are
# added here too. With --target, RUSTFLAGS does not reach host build scripts.
RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static -C strip=symbols" \
  cargo build --quiet --release --manifest-path "$ROOT/Cargo.toml" -p rvpod-agent \
  --target riscv64gc-unknown-linux-musl
if [ -z "${RVPOD:-}" ]; then
  echo "building rvpod"
  cargo build --quiet --release --manifest-path "$ROOT/Cargo.toml" -p rvpod-cli
  RVPOD=$ROOT/target/release/rvpod
fi

for needed in "$OUT/Image" "$RVPOD" "$AGENT"; do
  if [ ! -e "$needed" ]; then
    echo "error: $needed is missing (see the comment at the top of this script)" >&2
    exit 1
  fi
done

echo "staging the root filesystem"
if [ -d "$STAGE" ]; then
  chmod -R u+rwX "$STAGE"
  rm -rf "$STAGE"
fi
mkdir -p "$STAGE"
rm -f "$IMAGE"
if [ "$(id -u)" = 0 ]; then
  bash "$0" --stage
elif command -v fakeroot > /dev/null; then
  fakeroot -- bash "$0" --stage
else
  echo "error: fakeroot is needed to build as a non-root user" >&2
  exit 1
fi

packages=$(grep -c '^apk ' "$ROOT/guest/alpine.lock")
echo "installing $packages packages with apk inside rvpod"
"$RVPOD" linux "$OUT/Image" --disk "$IMAGE" \
  --append "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-provision" \
  --exit-on "rvpod: provisioning complete" < /dev/null > "$OUT/rootfs-provision.log" 2>&1 || {
  echo "error: provisioning failed; the guest's console:" >&2
  tail -n 30 "$OUT/rootfs-provision.log" >&2
  exit 1
}

# debugfs reports success even when its command fails, so check the result.
debugfs -w -R "rm /sbin/rvpod-provision" "$IMAGE" 2> /dev/null
if debugfs -R "stat /sbin/rvpod-provision" "$IMAGE" 2> /dev/null | grep -q Inode:; then
  echo "error: could not remove /sbin/rvpod-provision from the image" >&2
  exit 1
fi
e2fsck -fn "$IMAGE" > /dev/null
mv "$IMAGE" "$OUT/rootfs.ext4"
echo "built $OUT/rootfs.ext4 ($(du -h --apparent-size "$OUT/rootfs.ext4" | cut -f1), $(du -h "$OUT/rootfs.ext4" | cut -f1) used)"
