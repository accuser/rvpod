# rvpod

A riscv64 system emulator in Rust that compiles to WebAssembly, boots a
minimal Linux kernel in a browser tab, and runs unmodified riscv64 OCI
containers with `crun` — entirely client-side.

> **Status: phase 2a (S-mode and Sv39) complete.** The hart runs RV64IMAC
> in machine, supervisor and user mode, with trap delegation, interrupts and
> Sv39 virtual memory. Every integer, atomic and compressed riscv-tests suite
> passes in both the physical and virtual-memory environments, as do all
> `rv64si` tests. Next is phase 2b: the CLINT, PLIC, UART, device tree and SBI,
> then booting Linux.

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
| `rvpod-core` | Hart state, decoder and interpreter; later CSRs, traps and the Sv39 MMU. `no_std`. |
| `rvpod-devices` | CLINT, PLIC, UART and virtio devices (from phase 2). |
| `rvpod-sbi` | The SBI, served in Rust when the guest traps to M-mode (from phase 2). |
| `rvpod-machine` | The board: RAM, memory map, ELF loading, HTIF `tohost`, and later boot and snapshots. |
| `rvpod-cli` | The native `rvpod` runner: tracing, conformance tests, snapshot building. |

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

### WebAssembly

```sh
cargo install wasmtime-cli   # or see https://wasmtime.dev
CARGO_TARGET_WASM32_WASIP1_RUNNER="wasmtime run --dir=$PWD::$PWD" \
  cargo test --workspace --target wasm32-wasip1
```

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
