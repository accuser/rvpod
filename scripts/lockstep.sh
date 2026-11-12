#!/usr/bin/env bash
# Runs a bare-metal RISC-V ELF on Spike and on rvpod and compares their
# commit logs instruction by instruction, stopping at the first divergence.
#
#   scripts/lockstep.sh target/riscv-tests/rv64ui-v-add
#
# Both logs are reduced to privilege, pc, instruction and register write.
# Spike's boot ROM (below 0x80000000) and its memory and CSR annotations are
# dropped, as are rvpod's trap lines, which Spike's commit log does not have.
#
# Known, legal differences:
#   -v tests   Spike implements Svade: the first access to a page whose PTE
#              has A (or D) clear raises a page fault, and the test's handler
#              sets the bit. rvpod updates A and D in hardware, so it skips
#              that fault and its handler. The logs agree up to that point.
#   lrsc       Spike interleaves harts every 5,000 instructions and drops the
#              reservation at each boundary, so an SC can fail on Spike alone.
#
# Environment:
#   SPIKE      the Spike binary (default: spike on PATH)
#   SPIKE_ISA  the ISA string for Spike (default: what rvpod implements)
#   MAX_STEPS  rvpod's step budget (default: 5000000)
#   SPIKE_TIMEOUT  seconds before Spike is stopped (default: 60); a test
#              that never writes tohost would otherwise run forever

set -euo pipefail

if [ $# -ne 1 ]; then
  echo "usage: $0 <elf>" >&2
  exit 64
fi
ELF=$1
SPIKE=${SPIKE:-spike}
SPIKE_ISA=${SPIKE_ISA:-rv64imafdc_zicsr_zifencei_zicntr}
MAX_STEPS=${MAX_STEPS:-5000000}
SPIKE_TIMEOUT=${SPIKE_TIMEOUT:-60}
if ! command -v "$SPIKE" > /dev/null; then
  echo "$0: Spike not found (\`$SPIKE\`); install it or set SPIKE" >&2
  exit 69
fi
ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# Keep "P PC (RAW)" and, if present, the register write "xN VALUE" or
# "fN VALUE".
normalise() {
  awk '$1 == "core" && $3 ~ /^[0-3]$/ && $4 >= "0x0000000080000000" {
         line = $3 " " $4 " " $5
         # Spike may list CSR writes (c1_fflags ...) and memory accesses
         # around the register write; keep only the register write.
         for (i = 6; i < NF; i++)
           if ($i ~ /^[xf][0-9]+$/) { line = line " " $i " " $(i + 1); break }
         print line
       }'
}

# Spike's exit status is ignored: a failing test is exactly what we are
# here to compare. Only a missing binary (checked above) or a timeout matters.
spike_status=0
timeout "$SPIKE_TIMEOUT" "$SPIKE" --isa="$SPIKE_ISA" --log-commits "$ELF" \
  2> "$WORK/spike.raw" || spike_status=$?
if [ "$spike_status" -eq 124 ]; then
  echo "$0: Spike ran for more than ${SPIKE_TIMEOUT}s; comparing what it logged" >&2
fi
cargo run -q --release -p rvpod-cli --manifest-path "$ROOT/Cargo.toml" -- \
  run "$ELF" --trace --max-steps "$MAX_STEPS" > "$WORK/rvpod.raw" 2> "$WORK/rvpod.err" || true

normalise < "$WORK/spike.raw" > "$WORK/spike.log"
normalise < "$WORK/rvpod.raw" > "$WORK/rvpod.log"

# rvpod stops at the first tohost write; Spike keeps running until its host
# notices. So rvpod's log must be a prefix of Spike's.
count=$(wc -l < "$WORK/rvpod.log" | tr -d ' ')
head -n "$count" "$WORK/spike.log" > "$WORK/spike.prefix"
if cmp -s "$WORK/spike.prefix" "$WORK/rvpod.log"; then
  echo "match: $count instructions ($(tail -n1 "$WORK/rvpod.err"))"
  exit 0
fi

line=$(diff "$WORK/spike.prefix" "$WORK/rvpod.log" | head -n1 | grep -oE '^[0-9]+' || true)
echo "first divergence at instruction ${line:-?} (< spike, > rvpod):"
diff "$WORK/spike.prefix" "$WORK/rvpod.log" | head -n4
exit 1
