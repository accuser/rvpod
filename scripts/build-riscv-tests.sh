#!/usr/bin/env bash
# Builds the riscv-tests ISA suites used by the conformance harness
# (crates/rvpod-machine/tests/riscv_tests.rs) into target/riscv-tests/.
#
# Requires a bare-metal RISC-V GCC and a C library's headers for the
# virtual-memory (-v) tests. On Debian or Ubuntu:
#
#   sudo apt-get install gcc-riscv64-unknown-elf picolibc-riscv64-unknown-elf
#
# Environment:
#   RISCV_PREFIX      toolchain prefix (default: riscv64-unknown-elf-)
#   RISCV_LIBC_SPECS  extra GCC flags for libc headers
#                     (default: --specs=picolibc.specs; set empty for newlib)
#   SUITES            suites to build (default: the RV64GC user, supervisor
#                     and machine suites)

set -euo pipefail

REPO=https://github.com/riscv-software-src/riscv-tests
REV=3df703cd52d5f0d8224e3c50bf03c6cb70efff98 # 2026-10-19

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SRC=$ROOT/target/riscv-tests-src
BUILD=$ROOT/target/riscv-tests-build
OUT=$ROOT/target/riscv-tests

PREFIX=${RISCV_PREFIX:-riscv64-unknown-elf-}
LIBC_SPECS=${RISCV_LIBC_SPECS---specs=picolibc.specs}
SUITES=${SUITES:-rv64ui rv64um rv64ua rv64uc rv64uf rv64ud rv64si rv64mi}
JOBS=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)

if ! command -v "${PREFIX}gcc" >/dev/null; then
  echo "error: ${PREFIX}gcc not found (see the comment at the top of this script)" >&2
  exit 1
fi

if [ ! -d "$SRC/.git" ]; then
  git clone --quiet "$REPO" "$SRC"
fi
if [ "$(git -C "$SRC" rev-parse HEAD)" != "$REV" ]; then
  git -C "$SRC" fetch --quiet origin
  git -C "$SRC" checkout --quiet "$REV"
fi
git -C "$SRC" submodule update --quiet --init --recursive

rm -rf "$BUILD" "$OUT"
mkdir -p "$BUILD" "$OUT"

# shellcheck disable=SC2086 # SUITES is a word list
make -s --no-print-directory -C "$BUILD" -f "$SRC/isa/Makefile" -j"$JOBS" \
  src_dir="$SRC/isa" XLEN=64 RISCV_PREFIX="$PREFIX" \
  RISCV_GCC_OPTS="-static -mcmodel=medany -fvisibility=hidden -nostdlib -nostartfiles $LIBC_SPECS" \
  $SUITES 2>&1 | { grep -v 'LOAD segment with RWX permissions' || true; }

find "$BUILD" -maxdepth 1 -type f -name 'rv64*-[pv]-*' ! -name '*.dump' -exec cp {} "$OUT"/ \;

count=$(find "$OUT" -type f | wc -l | tr -d ' ')
if [ "$count" -eq 0 ]; then
  echo "error: no tests were built" >&2
  exit 1
fi
echo "built $count riscv-tests binaries in ${OUT#"$ROOT"/}"
