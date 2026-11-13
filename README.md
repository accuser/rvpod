# rvpod

A riscv64 system emulator in Rust that compiles to WebAssembly, boots a
minimal Linux kernel in a browser tab, and runs unmodified riscv64 OCI
containers with `crun` — entirely client-side.

> **Status: phase 4 (storage) complete.** The hart runs RV64IMAFDC in M,
> S and U mode with interrupts and Sv39, on a board with a CLINT, PLIC,
> 16550 UART and virtio-mmio block and entropy devices; the SBI is served
> from Rust. F and D are computed in software and pass Berkeley TestFloat. A
> Linux 6.18 kernel boots Alpine 3.24 natively from an ext4 root disk, with
> `python3` and a working `apk` database, and the host can run commands in
> the guest through the guest agent. Next is phase 5: the browser.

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
| `rvpod-cli` | The native `rvpod` runner: bare-metal programs with tracing, and Linux with a console. |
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
