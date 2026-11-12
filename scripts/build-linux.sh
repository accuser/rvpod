#!/usr/bin/env bash
# Builds the phase 2 guest: a Linux kernel Image without FPU support and an
# initramfs holding guest/init.c, into target/linux/.
#
# Requires a RISC-V Linux cross-compiler and the kernel's build
# dependencies. On Debian or Ubuntu:
#
#   sudo apt-get install gcc-riscv64-linux-gnu bc flex bison libelf-dev cpio rsync
#
# Environment:
#   CROSS_COMPILE   toolchain prefix (default: riscv64-linux-gnu-)
#   LINUX_VERSION   kernel release to build (default below)

set -euo pipefail

LINUX_VERSION=${LINUX_VERSION:-6.18.63}
LINUX_URL=https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$LINUX_VERSION.tar.xz

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SRC=$ROOT/target/guest-src
KERNEL_SRC=$SRC/linux-$LINUX_VERSION
KERNEL_BUILD=$ROOT/target/linux-build
OUT=$ROOT/target/linux
CROSS_COMPILE=${CROSS_COMPILE:-riscv64-linux-gnu-}
JOBS=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)

mkdir -p "$SRC" "$KERNEL_BUILD" "$OUT"

if [ ! -d "$KERNEL_SRC" ]; then
  echo "fetching Linux $LINUX_VERSION"
  curl -sSL "$LINUX_URL" | tar xJ -C "$SRC"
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
kmake headers_install INSTALL_HDR_PATH="$KERNEL_BUILD/headers"
cc -O2 -o "$KERNEL_BUILD/gen_init_cpio" "$KERNEL_SRC/usr/gen_init_cpio.c"

echo "building /init"
# Soft-float ABI and no libc or libgcc: nothing in it may use the FPU.
"${CROSS_COMPILE}gcc" -Os -static -nostdlib -fno-builtin -fno-stack-protector \
  -march=rv64imac_zicsr_zifencei -mabi=lp64 \
  -include "$KERNEL_SRC/tools/include/nolibc/nolibc.h" \
  -I "$KERNEL_BUILD/headers/include" \
  -o "$OUT/init" "$ROOT/guest/init.c"

cat > "$OUT/initramfs.list" <<EOF
dir /dev 755 0 0
nod /dev/console 600 0 0 c 5 1
dir /proc 755 0 0
dir /sys 755 0 0
file /init $OUT/init 755 0 0
EOF
"$KERNEL_BUILD/gen_init_cpio" "$OUT/initramfs.list" > "$OUT/initramfs.cpio"

echo "built $(du -h "$OUT/Image" | cut -f1) Image and $(du -h "$OUT/initramfs.cpio" | cut -f1) initramfs in ${OUT#"$ROOT"/}"
exit $missing
