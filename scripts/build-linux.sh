#!/usr/bin/env bash
# Builds the guest into target/linux/: a Linux kernel Image, an initramfs
# holding an Alpine riscv64 userland (busybox, musl and python3) with
# guest/init as PID 1, and a small ext4 disk for the boot test.
#
# Requires a RISC-V Linux cross-compiler for the kernel and its build
# dependencies. On Debian or Ubuntu:
#
#   sudo apt-get install gcc-riscv64-linux-gnu bc flex bison libelf-dev cpio e2fsprogs
#
# The userland comes from guest/alpine.lock (see scripts/alpine-lock.py):
# each file is downloaded, checked against its pinned SHA-256 and unpacked.
# Nothing downloaded is ever run on the host.
#
# Sources, downloads and build trees live in .guest-build/ (git-ignored),
# outside target/ so CI's Rust cache does not pick them up. Only the
# outputs go in target/linux/.
#
# Environment:
#   CROSS_COMPILE   toolchain prefix (default: riscv64-linux-gnu-)
#   ALPINE_MIRROR   Alpine mirror (default: https://dl-cdn.alpinelinux.org/alpine)

set -euo pipefail

# Pinned from https://cdn.kernel.org/pub/linux/kernel/v6.x/sha256sums.asc
LINUX_VERSION=6.18.63
LINUX_SHA256=81764a545072d160748beff4d9de2e7d95aa9f16e8261110288f067a2cc61d71
LINUX_URL=https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$LINUX_VERSION.tar.xz
ALPINE_MIRROR=${ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SRC=$ROOT/.guest-build/src
KERNEL_SRC=$SRC/linux-$LINUX_VERSION
KERNEL_BUILD=$ROOT/.guest-build/linux
DOWNLOADS=$ROOT/.guest-build/alpine
ROOTFS=$ROOT/.guest-build/rootfs
OUT=$ROOT/target/linux
CROSS_COMPILE=${CROSS_COMPILE:-riscv64-linux-gnu-}
JOBS=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)

mkdir -p "$SRC" "$KERNEL_BUILD" "$DOWNLOADS" "$OUT"

# Downloads a URL to a path unless a copy with the right SHA-256 is already
# there, then checks it.
fetch() { # url path sha256
  if ! echo "$3  $2" | sha256sum -c --quiet > /dev/null 2>&1; then
    curl -sSL --fail -o "$2.part" "$1"
    mv "$2.part" "$2"
    echo "$3  $2" | sha256sum -c --quiet
  fi
}

if [ ! -d "$KERNEL_SRC" ]; then
  tarball=$SRC/linux-$LINUX_VERSION.tar.xz
  echo "fetching Linux $LINUX_VERSION"
  fetch "$LINUX_URL" "$tarball" "$LINUX_SHA256"
  # Extract beside the final location and rename, so an interrupted
  # extraction never leaves a tree that looks complete.
  rm -rf "$KERNEL_SRC.part"
  mkdir "$KERNEL_SRC.part"
  tar xJf "$tarball" -C "$KERNEL_SRC.part" --strip-components=1
  mv "$KERNEL_SRC.part" "$KERNEL_SRC"
fi

kmake() {
  make -s -C "$KERNEL_SRC" O="$KERNEL_BUILD" ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" "$@"
}

echo "configuring the kernel"
kmake tinyconfig
"$KERNEL_SRC/scripts/kconfig/merge_config.sh" -m -O "$KERNEL_BUILD" \
  "$KERNEL_BUILD/.config" "$ROOT/guest/linux.config" >/dev/null
kmake olddefconfig

# Fail loudly if a fragment option did not stick (usually a missing dependency).
missing=0
while IFS= read -r line; do
  case "$line" in
    CONFIG_*=*)
      if ! grep -qx "$line" "$KERNEL_BUILD/.config"; then
        echo "warning: $line did not apply" >&2
        missing=1
      fi ;;
    "# CONFIG_"*" is not set")
      option=${line#\# }; option=${option%% *}
      if grep -q "^$option=" "$KERNEL_BUILD/.config"; then
        echo "warning: $option is still enabled" >&2
        missing=1
      fi ;;
  esac
done < "$ROOT/guest/linux.config"

echo "building the kernel (this takes a while)"
kmake -j"$JOBS" Image
cp "$KERNEL_BUILD/arch/riscv/boot/Image" "$OUT/Image"
cc -O2 -o "$KERNEL_BUILD/gen_init_cpio" "$KERNEL_SRC/usr/gen_init_cpio.c"

echo "assembling the Alpine userland"
# A package may ship read-only directories; make the old tree removable.
if [ -d "$ROOTFS" ]; then
  chmod -R u+rwX "$ROOTFS"
  rm -rf "$ROOTFS"
fi
mkdir -p "$ROOTFS"
while read -r kind path sha256; do
  case "$kind" in
    rootfs | apk) ;;
    *) continue ;; # comments
  esac
  file=$DOWNLOADS/${path##*/}
  fetch "$ALPINE_MIRROR/$path" "$file" "$sha256"
  # A package is gzipped tar segments: signature, control data, files.
  # Keep only the files; install scripts are not run. Modes come from the
  # archive whatever the builder's umask, so every host builds the same
  # tree (including /tmp's sticky bit).
  #
  # The packages are not recorded in lib/apk/db/installed, so apk in the
  # guest does not know about them. That matters once the guest boots from
  # a disk it can upgrade (phase 4), which will install packages with apk
  # proper instead.
  (umask 022 && tar -xzf "$file" -C "$ROOTFS" --same-permissions \
    --ignore-zeros --warning=no-unknown-keyword \
    --exclude='.SIGN.*' --exclude='.PKGINFO' \
    --exclude='.pre-*' --exclude='.post-*' --exclude='.trigger')
done < "$ROOT/guest/alpine.lock"
install -m 755 "$ROOT/guest/init" "$ROOTFS/init"

# The kernel needs /dev/console before /init runs, and making a device node
# needs privileges, so the node comes from a small archive of its own built
# by gen_init_cpio. The kernel unpacks concatenated archives in order.
printf 'dir /dev 755 0 0\nnod /dev/console 600 0 0 c 5 1\n' > "$KERNEL_BUILD/console.list"
{
  "$KERNEL_BUILD/gen_init_cpio" "$KERNEL_BUILD/console.list"
  (cd "$ROOTFS" && find . -mindepth 1 | LC_ALL=C sort | cpio -o -H newc -R 0:0 --quiet)
} > "$OUT/initramfs.cpio"

# A small ext4 disk for the boot test to mount, read and write.
test_disk_dir=$KERNEL_BUILD/test-disk
rm -rf "$test_disk_dir"
mkdir -p "$test_disk_dir"
echo "hello from the disk" > "$test_disk_dir/hello.txt"
rm -f "$OUT/test-disk.ext4"
mkfs.ext4 -q -F -L rvpod-test -d "$test_disk_dir" "$OUT/test-disk.ext4" 8M

echo "built $(du -h "$OUT/Image" | cut -f1) Image and $(du -h "$OUT/initramfs.cpio" | cut -f1) initramfs in ${OUT#"$ROOT"/}"
exit $missing
