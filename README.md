# rvpod

A riscv64 system emulator in Rust that compiles to WebAssembly, boots a
minimal Linux kernel in a browser tab, and runs unmodified riscv64 OCI
containers with `crun` — entirely client-side.

> **Status: phase 5 (browser) under way; 5b boots Alpine from its root disk
> in a tab, with changes that survive a reload. Phase 4 (storage) is
> complete.** The hart runs RV64IMAFDC in M,
> S and U mode with interrupts and Sv39, on a board with a CLINT, PLIC,
> 16550 UART and virtio-mmio block and entropy devices; the SBI is served
> from Rust. F and D are computed in software and pass Berkeley TestFloat. A
> Linux 6.18 kernel boots Alpine 3.24 natively from an ext4 root disk, with
> `python3` and a working `apk` database, and the host can run commands in
> the guest through the guest agent. The browser build runs the same machine in a Web Worker behind an xterm.js
> terminal, with its root disk fetched in verified chunks and cached in the
> browser's private file system; cross-browser tests (5c) come next.

## Roadmap

| Phase | Scope | Exit criterion |
| --- | --- | --- |
| 0 | Foundations | CI runs the conformance harness on every commit |
| 1 | User-level ISA (RV64IMAC) | `rv64ui`, `rv64um`, `rv64ua`, `rv64uc` `-p` suites pass |
| 2 | Privileged architecture and platform | `-v` suites pass; Linux boots to a busybox shell natively |
| 3 | Floating point (F, D) | `rv64uf`, `rv64ud` pass; TestFloat clean |
| 4 | Storage (virtio-blk) | Alpine boots from disk natively |
| 5 | Browser | Alpine shell in Chrome, Firefox and Safari |
| 6 | Snapshots | Interactive shell within 2 s of page load |
| 7 | Containers | An Alpine Python container runs in the browser (v1) |
| 8 | Networking | `pip install` and `git clone` through a relay |
| 9 | JIT | At least 3× the interpreter on CoreMark |

## Layout

| Crate | Responsibility |
| --- | --- |
| `rvpod-core` | Hart state, decoder, interpreter, CSRs, traps, interrupts, the Sv39 MMU and soft-float (`fpu`). `no_std`. |
| `rvpod-devices` | CLINT, PLIC, 16550 UART, and the virtio-mmio transport with block, entropy and console devices. |
| `rvpod-sbi` | The SBI 2.0 calls a Linux guest needs, served in Rust instead of M-mode firmware. |
| `rvpod-machine` | The board: RAM, memory map, timer and interrupt wiring, ELF loading, Linux boot and the device tree. |
| `rvpod-storage` | Chunked, hash-verified base images with a copy-on-write overlay, behind virtio-blk's `Disk` trait. Plain Rust over a small `Store` trait; the browser supplies OPFS. |
| `rvpod-cli` | The native `rvpod` runner: bare-metal programs with tracing, Linux with a console, and `chunk-image` for the browser's disk. |
| `rvpod-web` | The wasm-bindgen interface the browser's worker calls: build, boot and run the machine in slices. Plain Rust on native targets. |
| `rvpod-agent` | The guest agent: a static riscv64 musl binary that runs commands for the host. |
| `rvpod-agent-protocol` | The framed request/response protocol the host and the agent share. `no_std`. |

The core reaches the rest of the machine only through the `Bus` trait, so the
same code runs natively and as WebAssembly.

## Building and testing

The toolchain is pinned in `rust-toolchain.toml`; `rustup` installs it on
first use.

```sh
cargo test --workspace
```

### Conformance tests (riscv-tests)

The harness in `crates/rvpod-machine/tests/riscv_tests.rs` runs every
`riscv-tests` binary in `target/riscv-tests/`. Build them once with a
bare-metal RISC-V GCC:

```sh
# Debian or Ubuntu
sudo apt-get install gcc-riscv64-unknown-elf picolibc-riscv64-unknown-elf

bash scripts/build-riscv-tests.sh
cargo test -p rvpod-machine --test riscv_tests -- --nocapture
```

Tests listed in `crates/rvpod-machine/tests/riscv-tests.pass` must pass; the
harness prints any others that start passing so they can be added. It also
tallies the first unimplemented instruction by opcode, which is a handy guide
to what to implement next.

### Floating point (TestFloat)

Every F and D operation is computed by the soft-float layer in
`crates/rvpod-core/src/fpu.rs`. `crates/rvpod-core/tests/testfloat.rs`
checks it against Berkeley TestFloat, built with SoftFloat's RISC-V
specialisation by a host C compiler:

```sh
bash scripts/build-testfloat.sh   # testfloat_gen in target/testfloat/
cargo test --release -p rvpod-core --test testfloat -- --nocapture
```

Level 1 is about 250 million cases across every operation and rounding
mode, run in parallel on every core. The test is skipped in debug builds. The
generator builds on any 64-bit little-endian host with a GCC-compatible `gcc`
(on macOS, the `gcc` that Xcode's command-line tools provide is clang and
works).

The nightly workflow (`.github/workflows/nightly.yml`) goes further, with
about 3 billion cases a night. It uses these variables, which work locally
too (the test file's documentation has the details):

| Variable | Effect |
| --- | --- |
| `TESTFLOAT_LEVEL=2` | Level 2 for every operation except the fused multiply-adds. Their level 2 is out of reach (1.8 × 10¹¹ cases for one `f64_mulAdd` mode), so they stay at level 1. |
| `TESTFLOAT_SEED=N` | Seeds the random operands. The nightly run uses the date. A failure prints its level and seed, so it can be reproduced. |
| `TESTFLOAT_FMA_SEEDS=K` | Runs the fused multiply-adds with K seeds in a row, for more random cases. |
| `TESTFLOAT_SHARD=K/N` | Checks every Nth job, starting from the Kth, so N runners can share the work. |

The same workflow also builds the guest from scratch, without CI's cache, and
boots it. CI's cache key leaves out the emulator, so this catches an emulator
change that breaks provisioning inside rvpod. It also catches a pinned Alpine
download disappearing from the mirrors.

### WebAssembly

```sh
cargo install wasmtime-cli   # or see https://wasmtime.dev
CARGO_TARGET_WASM32_WASIP1_RUNNER="wasmtime run --dir=$PWD::$PWD" \
  cargo test --workspace --target wasm32-wasip1
```

### Booting Linux

```sh
# Debian or Ubuntu
sudo apt-get install gcc-riscv64-linux-gnu bc flex bison libelf-dev cpio e2fsprogs fakeroot

bash scripts/build-linux.sh     # kernel Image, initramfs and a test disk in target/linux/
cargo run --release -p rvpod-cli -- linux target/linux/Image \
  --initrd target/linux/initramfs.cpio --disk target/linux/test-disk.ext4
```

To boot Alpine from a root disk instead of the initramfs, build the disk
after the kernel (the script builds rvpod and the guest agent itself) and
pass it as `/dev/vda`:

```sh
bash scripts/build-rootfs.sh    # target/linux/rootfs.ext4, about a minute
cargo run --release -p rvpod-cli -- linux target/linux/Image \
  --disk target/linux/rootfs.ext4 \
  --append "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init"
```

`build-rootfs.sh` lays out the verified minirootfs on the host, stages the
pinned packages, and then boots the image once in rvpod so that Alpine's own
`apk` installs them: their install scripts run and `apk info` knows about
them. The guest has no network yet, so the image's apk repositories are
commented out until phase 8.

The root disk also carries the guest agent, `/sbin/rvpod-agent`, which init
starts on the virtio-console port (`/dev/hvc1`) the host adds with
`Machine::add_agent_channel`. The agent announces itself with a
`Ready` message; the host then sends framed requests
(`rvpod-agent-protocol`) to ping it, run a command (with an optional
timeout) and collect its status and output (up to 1 MiB per stream), or
power the guest off. Frames start with a magic marker, so stray bytes are
skipped rather than ending the session, and init restarts the agent if it
exits. The agent is built for the guest
with `cargo build --release -p rvpod-agent --target
riscv64gc-unknown-linux-musl`; `rust-lld` links it statically, so no RISC-V
C toolchain is needed.

The guest console is connected to the terminal, and the guest gets 512 MiB
of RAM unless `--ram-mib` says otherwise. Each `--disk FILE` attaches a
virtio-blk disk (`/dev/vda`, `/dev/vdb`, ...; add `,ro` for read-only), and
a virtio-rng device feeds the guest entropy from the host's `/dev/urandom`; try
`mount /dev/vda /mnt`. The initramfs is Alpine's
riscv64 minirootfs plus `python3` and its dependencies, and `/init`
(`guest/init`) starts a busybox shell; try `cat /proc/cpuinfo`, `python3`,
and `poweroff -f` to finish. The Alpine files are pinned by SHA-256 in
`guest/alpine.lock`; to change the package set, edit `guest/packages` and
run `scripts/alpine-lock.py`, which verifies every file against Alpine's
signatures (its release GPG key, then the repository's RSA keys) before
pinning it. The boot test drives the same guest:

```sh
cargo test --release -p rvpod-machine --test linux_boot -- --nocapture --test-threads 1
```

### Running in the browser

The machine runs in a dedicated Web Worker that owns guest RAM; the page
only draws an [xterm.js](https://xtermjs.org) terminal and relays keystrokes.
`web/` is the TypeScript package, `crates/rvpod-web` the Rust side.

```sh
# Once: the kernel, initramfs and root disk (see "Booting Linux"), Node 22,
# and the wasm target, which rust-toolchain.toml installs.
bash scripts/build-linux.sh
bash scripts/build-rootfs.sh

bash scripts/chunk-rootfs.sh     # the root disk as chunks: target/web/rootfs/
bash scripts/build-web.sh        # release wasm + wasm-bindgen into web/pkg/
cd web
npm ci
npm run build                    # esbuild: web/dist/
npm run serve                    # http://127.0.0.1:4173/
```

`build-web.sh` needs `wasm-bindgen-cli` at exactly the version `rvpod-web`
pins (a mismatch fails when the module loads); it installs that version if
yours differs. The dev server serves the page, the bundles, `Image` and
`initramfs.cpio` from `target/linux/`, and the chunked disk from
`target/web/rootfs/` under `/disk/`. It sends
`Cross-Origin-Opener-Policy: same-origin` and
`Cross-Origin-Embedder-Policy: require-corp`, which make the page
cross-origin isolated, as `SharedArrayBuffer` needs. `--no-isolation` leaves
them off; `--port N`, `--assets DIR` and `--disk DIR` change the port and
the directories.

The page boots Alpine from the root disk, with 256 MiB of RAM, when the
manifest is there. `?boot=initramfs` boots the initramfs instead (512 MiB,
unpacked into RAM), as does a missing manifest. `?ram=N` sets the RAM in MiB,
`?machine=NAME` picks another machine's overlay. A cold boot to a prompt takes
about 5 s in Chromium and fetches 13 chunks, 3.4 MB; the page's header shows
the speed in MIPS (about 17 in Chromium on the development machine), the
chunks fetched and cached, and the size of the overlay.

How it works:

- **Slices.** The worker runs the interpreter in slices of about 4 ms of wall
  time. The instruction count is adjusted to the measured speed. Between
  slices it yields to its event loop, so `stop` and input are always heard.
- **Waiting.** With `pace_idle` on, a guest in `WFI` returns `Waiting` or
  `Idle`. The worker sleeps to the timer deadline or until input arrives
  (`Atomics.waitAsync` on the input ring, or `setTimeout` plus a wake-up
  message where that is missing, as in Firefox), then advances the guest
  clock by the time really waited. It never blocks with `Atomics.wait`.
- **Console.** On a cross-origin isolated page, keystrokes and output travel
  through two single-producer, single-consumer ring buffers over
  `SharedArrayBuffer` (layout in `web/src/ring.ts`), with no `postMessage`
  per key. Otherwise the page logs a warning and the console uses
  `postMessage`; the page header says which is in use. `?transport=messages`
  forces the fallback.
- **Entropy.** virtio-rng is fed from `crypto.getRandomValues`.

#### The root disk

`rvpod chunk-image <image> <out-dir> [--chunk-kib N]` (what
`scripts/chunk-rootfs.sh` runs) cuts a disk image into fixed-size chunks and
a manifest, so that a browser fetches only what the guest reads:

```json
{"version":1,"image_size":268435456,"chunk_size":262144,"chunks":["53962d10…","zero","zero","9eea29a5…"]}
```

Each chunk is `"zero"` (all zeros: never stored, fetched or cached) or the
SHA-256 of its bytes. The chunk is a file named by that hash in `chunks/`, so
a CDN can cache it for ever, and identical chunks are one file. The default
chunk size is 256 KiB: the Alpine image is 71 MiB of data in 284 of its 1024
chunks, and a boot fetches 13 of them (larger chunks fetch fewer, but more
bytes that nothing reads; `crates/rvpod-storage/src/manifest.rs` has the
measurements).

*Fetching is asynchronous, but virtio-blk's `Disk` is synchronous.* The
machine never blocks. Before each read or write, the block device asks
`Disk::ensure(offset, len, write)`. If any chunk the request touches is
missing, the disk notes which and answers `Pending`, and the device leaves the
request queued in the virtqueue (as virtio-console does for buffers it cannot
use yet). After each slice the worker takes the list of missing chunks from
Rust and fetches them, six at a time. Each goes back to Rust, which checks its
length and **SHA-256 against the manifest before using or caching it**; a
mismatch stops the machine with a message and caches nothing. Each attempt
has a 15 s timeout (`FETCH_TIMEOUT_MS`), so a server that stalls falls into the
same retry (four attempts), then stop, path instead of hanging the machine.
A cached chunk is verified once, when it arrives, and not again on each read
(that would hash 256 KiB per 4 KiB read): the cache is trusted as far as the
browser's private storage is. Then Rust kicks
the queue, the request is tried again, and the guest sees it complete only once
every chunk it touches is present. A chunk already wanted or in flight is never
requested twice. Requests wait in order, so a pending one holds back those
behind it. A native `Disk` such as the CLI's file never answers `Pending`, so
it is unaffected.

*The cache.* Verified chunks are written to an OPFS file (chunk `i` at byte
`i` × chunk size, a sparse file) with a bitmap of which are present, so a reload
fetches nothing it already has. The cache is made durable (data, then bitmap)
each time the fetches catch up, and at least every 8 chunks (2 MiB) or 2 s while
they go on, so a tab closed mid-fetch loses at most that much, which is
fetched again. A flush writes only the bitmap bytes that changed. The header
shows "N chunks cached (fetched on demand)": most of the image is never read, and
a write of whole blocks needs nothing from the base, so the cache stays well
below the image's chunk count.

*The overlay.* Guest writes never touch the base. They go to a per-machine
overlay file in 4 KiB blocks, the size of ext4's blocks and of a guest page, so
the guest's own writes are almost always whole blocks and need no read of the
base; the bitmap for a 256 MiB disk is 8 KiB. A write that covers only part
of a block merges with the block as it is now. Reads take an overlay block if
there is one, else the base.

*Consistency.* A block is marked present only after its data is written, and the
bitmap reaches storage only after the data has been flushed (the sync handle's
`flush()`), on every virtio-blk `FLUSH` the guest sends. Bits only ever turn
on, so a half-written bitmap is as good as either whole one, and no persisted
bit can name a block whose data never reached storage. Everything the guest
flushed (what `sync`, `fsync` and ext4's journal commits ask for) survives a
reload or a crash. Writes it never flushed may be lost when the tab closes,
exactly as a real disk's volatile write cache loses them. The page also asks
the worker to flush when it is hidden, as a best effort that nothing depends on.
The cache and the overlay are keyed to the manifest's hash (the SHA-256 of its
bytes): given a different base image, they are discarded, the page says so, and
the machine starts fresh. A map that is merely unreadable (wrong size, bad
magic, impossible bits) is told apart from that: it is also discarded for now,
but the page says the overlay was damaged, not that the image is new. A flush
makes the overlay's data durable whenever anything was written, even over
blocks it already held (a rewritten journal block, say), and rewrites the
bitmap only when a block was added.

*Reset* stops the machine, deletes the overlay (not the cache: that holds the
base image, not the guest's changes) and boots again from the clean image.

*One tab at a time.* OPFS sync access handles are exclusive. A second tab finds
the files locked, waits a few seconds in case a closing tab is still releasing
them, and then reports "the disk of machine ... is open in another tab". The
cache is shared by every machine, so this holds whichever machine a tab asks
for.

The tests boot from the initramfs (against two dev servers, one isolated and
one not, and once more with `Atomics.waitAsync` removed) and from the root disk
(a cold boot; a file that survives a reload; a warm boot with no chunk
requests; Reset; a corrupted chunk; a second tab). They need the chunked disk
(`scripts/chunk-rootfs.sh`). Each test gets a fresh browser context, so its
OPFS is its own. Playwright's Chromium is installed with
`npx playwright install chromium`:

```sh
cd web
npx tsc --noEmit                 # type-check
npx playwright install chromium  # once
npx playwright test
```

### Comparing against Spike

`scripts/lockstep.sh <elf>` runs a bare-metal program on Spike and on rvpod
and reports the first instruction where their commit logs differ. Every
`-p` test matches Spike exactly; the script's header lists the known, legal
differences in the others.

### Running a program

```sh
cargo run -p rvpod-cli -- run target/riscv-tests/rv64ui-p-addi --trace
```

`--trace` prints each retired instruction in the format of Spike's
`--log-commits` output, and each trap as Spike's `-l` log prints it. Spike
also logs memory addresses and CSR writes, which rvpod does not trace yet.

## Licence

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT licence](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in this work, as defined in the Apache-2.0 licence,
shall be dual licensed as above, without any additional terms or conditions.
