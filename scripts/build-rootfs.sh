#!/usr/bin/env bash
# Builds target/linux/rootfs.ext4: an Alpine riscv64 root filesystem with
# the packages in guest/packages installed by Alpine's own apk, guest/init
# as /sbin/rvpod-init, and the guest agent as /sbin/rvpod-agent.
#
# Run scripts/build-linux.sh first: this script uses its kernel and the
# Alpine files it downloaded and verified. It builds rvpod and the agent
# (a static riscv64 musl binary) with cargo, and needs e2fsprogs.
#
# The image is built in two steps. The host lays out the minirootfs, stages
# the package files in /var/cache/rvpod and makes an ext4 image of it with
# mkfs.ext4 -d (no privileges needed). Then rvpod boots that image with
# guest/provision as init, which runs `apk add` on the staged files inside
# the guest, so install scripts run and apk's database is real: `apk info`
# works in the finished guest. Nothing downloaded runs on the host.
#
# Environment:
#   ROOTFS_SIZE   image size (default: 256M)
#   RVPOD         the rvpod binary (default: target/release/rvpod, built
#                 by this script)

set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=$ROOT/target/linux
DOWNLOADS=$ROOT/.guest-build/alpine
STAGE=$ROOT/.guest-build/rootfs-disk
ROOTFS_SIZE=${ROOTFS_SIZE:-256M}
RVPOD=${RVPOD:-$ROOT/target/release/rvpod}

AGENT=$ROOT/target/riscv64gc-unknown-linux-musl/release/rvpod-agent

echo "building rvpod and the guest agent"
cargo build --quiet --release --manifest-path "$ROOT/Cargo.toml" -p rvpod-cli
# RUSTFLAGS, if set (CI sets it), replaces .cargo/config.toml's per-target
# rustflags instead of adding to them, so the static-linking flags are
# added here too. With --target, RUSTFLAGS does not reach host build scripts.
RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static -C strip=symbols" \
  cargo build --quiet --release --manifest-path "$ROOT/Cargo.toml" -p rvpod-agent \
  --target riscv64gc-unknown-linux-musl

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
    (umask 022 && tar -xzf "$file" -C "$STAGE" --same-permissions)
  else
    packages+=("$file")
  fi
done < "$ROOT/guest/alpine.lock"
# The guest has no network until phase 8, so apk gets no repositories to
# try (and warn about) until then; the release's are kept, commented out.
{
  echo "# rvpod: the guest has no network yet, so these are disabled."
  sed 's/^/# /' "$STAGE/etc/apk/repositories"
} > "$STAGE/etc/apk/repositories.new"
mv "$STAGE/etc/apk/repositories.new" "$STAGE/etc/apk/repositories"
install -d -m 755 "$STAGE/var/cache/rvpod"
install -m 644 "${packages[@]}" "$STAGE/var/cache/rvpod/"
install -m 755 "$ROOT/guest/init" "$STAGE/sbin/rvpod-init"
install -m 755 "$AGENT" "$STAGE/sbin/rvpod-agent"
install -m 755 "$ROOT/guest/provision" "$STAGE/sbin/rvpod-provision"

image=$OUT/rootfs.ext4.part
rm -f "$image"
mkfs.ext4 -q -F -L rvpod-root -d "$STAGE" "$image" "$ROOTFS_SIZE"

echo "installing ${#packages[@]} packages with apk inside rvpod"
"$RVPOD" linux "$OUT/Image" --disk "$image" \
  --append "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-provision" \
  --exit-on "rvpod: provisioning complete" < /dev/null > "$OUT/rootfs-provision.log" 2>&1 || {
  echo "error: provisioning failed; the guest's console:" >&2
  tail -n 30 "$OUT/rootfs-provision.log" >&2
  exit 1
}

debugfs -w -R "rm /sbin/rvpod-provision" "$image" 2> /dev/null
e2fsck -fn "$image" > /dev/null
mv "$image" "$OUT/rootfs.ext4"
echo "built $OUT/rootfs.ext4 ($(du -h --apparent-size "$OUT/rootfs.ext4" | cut -f1), $(du -h "$OUT/rootfs.ext4" | cut -f1) used)"
