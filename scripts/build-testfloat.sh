#!/usr/bin/env bash
# Builds Berkeley TestFloat's test-vector generator, `testfloat_gen`, into
# target/testfloat/. The floating-point conformance test
# (crates/rvpod-core/tests/testfloat.rs) runs it to produce test cases with
# their expected results and exception flags, then checks rvpod's soft-float
# layer against every one.
#
# SoftFloat is built with its RISC-V specialisation, so expected NaN results
# are RISC-V's canonical NaN, and tininess is detected after rounding.
#
# Requires make and a GCC-compatible `gcc` (on macOS, the clang that Xcode's
# command-line tools install as `gcc` works). SoftFloat and TestFloat ship
# per-platform build directories; this script always uses Linux-x86_64-GCC,
# which is portable C for any 64-bit little-endian host despite its name
# (its platform.h only declares little-endian byte order and GCC builtins).

set -euo pipefail

SOFTFLOAT_REPO=https://github.com/ucb-bar/berkeley-softfloat-3
SOFTFLOAT_REV=07ebd29db0cfb55723a79fbbffe99103ef38e305 # 2026-11-02
TESTFLOAT_REPO=https://github.com/ucb-bar/berkeley-testfloat-3
TESTFLOAT_REV=a9c849f1b0eb0264b626d9686ffae167d996e3be # 2025-03-07

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SRC=$ROOT/target/testfloat-src
OUT=$ROOT/target/testfloat
JOBS=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)

case "$(uname -m)" in
  x86_64 | amd64 | aarch64 | arm64 | riscv64 | ppc64le | loongarch64) ;;
  *)
    echo "error: $(uname -m) is not a 64-bit little-endian host this build supports" >&2
    exit 1 ;;
esac
if ! command -v gcc > /dev/null; then
  echo "error: gcc not found (a GCC-compatible compiler named gcc is needed)" >&2
  exit 1
fi

checkout() { # repo rev dir
  if [ ! -d "$3/.git" ]; then
    git clone --quiet "$1" "$3"
  fi
  if [ "$(git -C "$3" rev-parse HEAD)" != "$2" ]; then
    git -C "$3" fetch --quiet origin
    git -C "$3" checkout --quiet "$2"
  fi
}

mkdir -p "$SRC"
checkout "$SOFTFLOAT_REPO" "$SOFTFLOAT_REV" "$SRC/softfloat"
checkout "$TESTFLOAT_REPO" "$TESTFLOAT_REV" "$SRC/testfloat"

SOFTFLOAT_BUILD=$SRC/softfloat/build/Linux-x86_64-GCC
TESTFLOAT_BUILD=$SRC/testfloat/build/Linux-x86_64-GCC

make -s -C "$SOFTFLOAT_BUILD" -j"$JOBS" SPECIALIZE_TYPE=RISCV clean > /dev/null
make -s -C "$SOFTFLOAT_BUILD" -j"$JOBS" SPECIALIZE_TYPE=RISCV
make -s -C "$TESTFLOAT_BUILD" -j"$JOBS" clean > /dev/null
make -s -C "$TESTFLOAT_BUILD" -j"$JOBS" \
  SPECIALIZE_TYPE=RISCV SOFTFLOAT_DIR="$SRC/softfloat" testfloat_gen

rm -rf "$OUT"
mkdir -p "$OUT"
cp "$TESTFLOAT_BUILD/testfloat_gen" "$OUT/"
echo "built $OUT/testfloat_gen"
