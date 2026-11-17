# rvpod

A riscv64 system emulator in Rust that compiles to WebAssembly, boots a
minimal Linux kernel in a browser tab, and runs unmodified riscv64 OCI
containers with `crun` — entirely client-side.

> **Status: phase 7a (containers in the guest) and 7b (pre-built OCI images)
> are in; 7c, running them in the browser, is in two parts: Python that starts
> in reasonable time natively ("Images"), and the browser running it ("Containers
> in the browser"). Phase 6a (snapshots: the format, save and restore of the whole
> machine, and the native builder) and 6b (restoring in the browser) are in;
> 6c, publishing to Cloudflare from CI and measuring the 2 s target there
> ("Deploying"), is next to be checked on the real site. Phase 5 (browser) is complete bar one manual check: Alpine boots
> from its root disk in Chromium, Firefox and WebKit (in CI), with changes that
> survive a reload, and the first MIPS figures are recorded below. Real
> Safari is a one-off check by hand ("Checking in Safari"). Phase 4 (storage)
> is complete.** The hart runs RV64IMAFDC in M,
> S and U mode with interrupts and Sv39, on a board with a CLINT, PLIC,
> 16550 UART and virtio-mmio block and entropy devices; the SBI is served
> from Rust. F and D are computed in software and pass Berkeley TestFloat. A
> Linux 6.18 kernel boots Alpine 3.24 natively from an ext4 root disk, with
> `python3` and a working `apk` database, and the host can run commands in
> the guest through the guest agent. The browser build runs the same machine in a Web Worker behind an xterm.js
> terminal, with its root disk fetched in verified chunks and cached in the
> browser's private file system.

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
| `rvpod-devices` | CLINT, PLIC, 16550 UART, and the virtio-mmio transport with block, entropy, console and network devices. |
| `rvpod-sbi` | The SBI 2.0 calls a Linux guest needs, served in Rust instead of M-mode firmware. |
| `rvpod-machine` | The board: RAM, memory map, timer and interrupt wiring, ELF loading, Linux boot and the device tree. |
| `rvpod-storage` | Chunked, hash-verified base images with a copy-on-write overlay, behind virtio-blk's `Disk` trait. Plain Rust over a small `Store` trait; the browser supplies OPFS. |
| `rvpod-state` | The small hand-written binary encoding components save their state with. `no_std`. |
| `rvpod-snapshot` | The snapshot file: a versioned container with the machine's state, RAM (zero pages left out, the rest in zstd) and each disk's overlay. Pure Rust, so the browser can decode it. |
| `rvpod-cli` | The native `rvpod` runner: bare-metal programs with tracing, Linux with a console, `snapshot` and `--restore`, `chunk-image` for the browser's disk, and `image build`. |
| `rvpod-web` | The wasm-bindgen interface the browser's worker calls: build, boot and run the machine in slices. Plain Rust on native targets. |
| `rvpod-oci` | The image pipeline: pulls an OCI image from a registry, unpacks its layers, writes crun's `config.json` and builds the ext4 disk a guest runs it from. Native only. |
| `rvpod-agent` | The guest agent: a static riscv64 musl binary that runs commands, terminal sessions and containers for the host. |
| `rvpod-agent-protocol` | The framed request/response protocol the host and the agent share. `no_std`. |
| `rvpod-net` | The host's network stack for the guest: smoltcp ends its TCP, DNS is answered locally, each connection is a stream on a relay. `no_std`. |
| `rvpod-relay-protocol` | The relay's wire protocol, with flow control, and the allow-list, by hostname. `no_std`. |
| `rvpod-relay` | The native relay: opens the connections the stack asks for, under the same allow-list. Native only. |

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
them. The image's apk repositories are Alpine's own, over https; the guest
reaches them through the relay ("Networking"), and `provision` installs from the
staged files with `--no-network`, so building the image needs no network. apk-tools 3 opens every repository even
for `apk info`, and offline that is a failed fetch and a warning per repository
for a question the installed database answers; `guest/apk`, installed as
`/usr/local/bin/apk` ahead of `/sbin/apk`, runs an `apk info` that asks only about
what is installed without repositories and leaves every other command, `apk
update` and `apk add` included, to apk.

The root disk also carries the guest agent, `/sbin/rvpod-agent`, which init
starts on the virtio-console port (`/dev/hvc1`) the host adds with
`Machine::add_agent_channel`. The agent announces itself with a
`Ready` message; the host then sends framed requests
(`rvpod-agent-protocol`) to ping it, run a command (with an optional
timeout) and collect its status and output (up to 1 MiB per stream), mix
fresh random bytes into the kernel's generator (`Reseed`, see "After a
restore"), power the guest off, or open interactive sessions and run
containers (see "Containers"). Frames start with a magic marker, so stray
bytes are skipped rather than ending the session, and init restarts the agent if it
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

### Containers

Phase 7a puts a container runtime in the guest and teaches the agent to drive
it. Phase 7b makes images for it ("Images", below). Running containers in the
browser comes in 7c.

#### What is in the guest

[crun](https://github.com/containers/crun) (Alpine's `crun` package and its
three libraries, pinned and verified like the rest in `guest/alpine.lock`)
runs OCI bundles. `guest/init` prepares what it needs at boot: `/dev/pts`
(devpts), `/dev/shm` and the unified cgroup v2 hierarchy on `/sys/fs/cgroup`.
`rvpod-bundle DIR [HOSTNAME]` (`guest/bundle`) makes a bundle for trying it
without an image: the guest's own busybox and C library as the root
filesystem, and the config `crun spec` writes, set to run `/bin/sh` on a
terminal with 64 MiB of memory, 64 processes and half a CPU.

The kernel gained exactly what crun uses, all in `guest/linux.config`:

| Options | Why |
| --- | --- |
| `NAMESPACES`, `UTS_NS`, `IPC_NS`, `USER_NS`, `PID_NS`, `NET_NS` | The container's namespaces. (The mount namespace is always there, and the cgroup namespace comes with `CGROUPS`.) |
| `NET`, `UNIX` | `NET_NS` depends on the networking core, and crun talks to its own helper processes over unix sockets and brings up `lo` through netlink. The protocol family (`INET`) and the network device are phase 8's, below. |
| `POSIX_MQUEUE` | `crun spec`'s default config mounts `/dev/mqueue`, and a failed mount fails the container. It also satisfies `IPC_NS`'s need for an IPC mechanism, so System V IPC stays off. |
| `CGROUPS`, `MEMCG`, `CGROUP_PIDS`, `CGROUP_SCHED`, `FAIR_GROUP_SCHED`, `CFS_BANDWIDTH` | cgroup v2 with the `memory`, `pids` and `cpu` controllers (`cpu.max` is the scheduler's bandwidth limit). |
| `BPF_SYSCALL`, `CGROUP_BPF` | cgroup v2's device controller is a BPF program. crun loads one for any config with `linux.resources.devices`, which `crun spec`'s default and images' configs have, and stops with `bpf create: Function not implemented` without it. Nothing else of BPF: no JIT, no networking hooks. |
| `SECCOMP`, `SECCOMP_FILTER` | The config's `linux.seccomp` profile. |
| `OVERLAY_FS` | The layered root filesystem an image is mounted as (7b). |

`KEYS` is not needed (crun ignores a kernel without keyrings), and the
`LEGACY_PTYS` that tinyconfig leaves on is now off: only `/dev/ptmx` makes
terminals. That is not a size saving but a time one, because the kernel
registered 256 legacy terminal pairs at boot (see below).

| | Before | After |
| --- | --- | --- |
| Kernel `Image` | 2.80 MiB (2,929,844 bytes) | 3.95 MiB (4,136,536 bytes), against the 8 MiB target |
| Cold boot to the agent's `Ready`, 256 MiB | 68.5 million instructions, 2.5 to 2.8 s | 53.0 million instructions, 1.6 to 1.9 s |
| Snapshot of the booted guest, zstd level 3 | 3.18 MB | 3.81 MB |
| The same at level 19, as the browser downloads it | 2.84 MB | 3.43 MB |

A container's shell, started over the agent in 256 MiB of RAM, leaves 232 MiB
available of 247 MiB (`MemAvailable` 237,728 kB of 253,480 kB), and takes
about 12 million instructions from the request to its prompt.

#### Sessions and the agent's requests

Agent protocol version 2 (`Ready` and `Pong` carry the version) serves many
requests at once, from one event loop: a `Run` no longer holds up the requests
behind it, so a host matches each response to its request by ID. It added:

| Request | Answer |
| --- | --- |
| `Spawn { argv, env, rows, cols }` | `Started { session }`: the program runs as the leader of its own session on a new pseudo-terminal, which is its controlling terminal, so `^C` and job control work |
| `Container { name, bundle, rows, cols }` | `Started { session }`: `crun run --bundle BUNDLE NAME` as a session; the bundle's config needs `"terminal": true` |
| `Input { session, data }` | none; `InputTaken` when written |
| `OutputTaken { session, bytes }` | none |
| `Resize { session, rows, cols }` | `Done`; the foreground process group gets `SIGWINCH` |
| `CloseInput { session }` | `Done`; types the terminal's end-of-file character (`^D`) after the input already sent; with a partial line pending, the first one only delivers the line, so send it again |
| `Signal { session, signal }` | `Done` |
| `Hangup { session }` | `Done`; closes the terminal, so the kernel sends `SIGHUP`. A program that ignores it keeps the session open, so follow up with `Signal` (or `ContainerKill`) if it has not ended |
| `ContainerState`, `ContainerKill`, `ContainerDelete` | `Exited` with the output of `crun state`, `crun kill NAME SIGNAL` and `crun delete [--force] NAME` |

A session's output comes as `Output { session, data }` frames (at most 8 KiB
each) and its end as `SessionExited { session, status }`, which is always its
last message and comes after the last byte of output. Status is the exit
code, or 128 plus the signal number. A container's status is its `crun run`'s,
which is the container's own, and the container is deleted when it ends (the
agent also deletes one whose `crun run` a signal killed, on a thread of its
own outside the command limit, and sends `SessionExited` only once that is
done, so the host can start a container of the same name at once).

A container's terminal starts at the size the request gave. crun copies the
outer terminal's size to the container's only on `SIGWINCH`, and the size set
before it started raises none, so the agent sends `crun` one when the
container's first output arrives. That output has passed through crun's
terminal relay, so crun is running the container and handling the signal; no
fixed delay is involved.

Nothing in the agent grows without bound:

- Each direction has a 64 KiB window per session. The agent stops reading a
  session's terminal while 64 KiB of its output are unacknowledged, so a
  chatty program blocks in `write` as it would on a slow terminal, and the
  host grants more with `OutputTaken`. A host sends at most 64 KiB of input
  not yet acknowledged by `InputTaken`; more is refused with an `Error`.
- Each pass of the agent's loop reads one chunk from each session in
  rotation, and reads none while its own queue to the host holds 256 KiB, so
  one session cannot crowd out the others or the control channel.
- At most 16 sessions and 8 commands (`Run` and the `crun` requests) at once.
- Closing the channel kills the sessions and deletes their containers, in parallel and each within 5 s.
- A worker that panics gives its slot back, and its request gets an `Error`.
- When the loop has nothing to do but wait for the host (a session with unacknowledged output, or a backed-up link), it sleeps with no timer.

Try a container natively, from the guest's console:

```sh
cargo run --release -p rvpod-cli -- linux target/linux/Image \
  --disk target/linux/rootfs.ext4 --ram-mib 256 \
  --append "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init"
# at the guest's prompt:
rvpod-bundle /root/bundle
crun run --bundle /root/bundle box     # PID 1, hostname rvpod-box, 0::/ in /proc/self/cgroup
```

The exit test does the same through the agent
(`runs_a_container_with_crun_as_an_interactive_session` in
`crates/rvpod-machine/tests/linux_boot.rs`), with the test host as the
terminal: it makes the bundle with `Run`, starts the container with
`Container`, types `echo pid=$$ host=$(hostname)`, reads the cgroup path and
limits, resizes the terminal and reads it back with `stty size`, exits with a
status, and checks the status and that the container is gone; then it kills a
second container from the host. A second test does the same for a shell on a
plain terminal, with two sessions at once and Python's REPL.

Known limits:

- A container has a loopback interface and nothing else (its own network
  namespace); only the guest's own shell is on the network ("Networking").
- User namespaces are in the kernel, but the guest runs containers as its
  root user, so they are not rootless.

### Images

Phase 7b turns an image from a registry into a disk the guest runs with crun.
`rvpod image build` does it on the host, without root and without running
anything from the image:

```sh
cargo run --release -p rvpod-cli -- image build python:3-alpine --out python.ext4
# or: bash scripts/build-image.sh lock:python   (the digest guest/images.lock pins; target/images/python-3-alpine.ext4,
#     with Python's bytecode compiled in: see "Precompiled bytecode")
```

The disk is attached as a second disk beside the Alpine root disk, and the
guest's `rvpod-image-bundle` makes a bundle from it:

```sh
cargo run --release -p rvpod-cli -- linux target/linux/Image --ram-mib 256 \
  --disk target/linux/rootfs.ext4 --disk target/images/python-3-alpine.ext4,ro \
  --append "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init"
# at the guest's prompt:
crun run --bundle "$(rvpod-image-bundle /dev/vdb /run/image -- python3 -c 'print(6*7)')" py   # 42
crun run --bundle "$(rvpod-image-bundle)" py                                                 # the image's own command
```

`rvpod image build <ref> --out FILE [--size MIB] [--platform OS/ARCH] [--cache DIR]
[--max-layer-mib N] [--max-image-mib N] [--precompile [--kernel FILE] [--root-disk FILE]]` needs `e2fsprogs` and, unless it runs as root, `fakeroot` (it runs itself again
under it). `rvpod image resolve <ref>` prints the digest of the `linux/riscv64`
manifest a reference resolves to, and `rvpod image digest <ref> [--primary-only]` the digest of
whatever the reference names now, by a HEAD request (which Docker Hub does not
count against its pull limits): CI keys its cache on that. The build logs every
digest it resolves, and prints the manifest's last, alone. To pin an image,
build it as `name@sha256:...`.

#### The pipeline

`crates/rvpod-oci` is plain Rust, in steps that do not need the network to be
tested (a registry in a `HashMap`, and synthetic tarballs):

1. **Resolve.** A reference is read as `docker pull` reads it (`python:3-alpine`
   is `docker.io/library/python:3-alpine`). The registry client (`ureq` with
   rustls and the platform's trust store) answers the `WWW-Authenticate:
   Bearer` challenge anonymously. An OCI image index or a Docker manifest list
   gives the `linux/riscv64` manifest; if there is none, the error lists the
   platforms there are. Attestation entries (`unknown/unknown`) are ignored.
   Docker's schema 1 manifests are refused. Private images are not supported.
   Plain HTTP is used only for a registry that is exactly `localhost`,
   `127.0.0.1` or `[::1]` (with or without a port), and a token service the
   registry names must be HTTPS unless it is one of those too.
2. **Fetch and verify.** The config and every layer are hashed with SHA-256 as
   they stream to a temporary file, and are renamed into the cache
   (`blobs/sha256/<hex>`, in `--cache`, `$RVPOD_OCI_CACHE` or `~/.cache/rvpod/oci`;
   `scripts/build-image.sh` uses `target/oci-cache`) only if the hash and the size
   are right. A cached blob is hashed again each time it is opened, and one that
   fails is deleted and fetched afresh, so a build never uses unverified bytes
   (a manifest fetched by tag cannot be checked, but its digest is computed and
   logged). Before anything is downloaded the manifest's sizes are checked
   against caps (2 GiB for a compressed layer and 4 GiB for the image, as
   `--max-layer-mib` and `--max-image-mib` set them), and each stream is cut
   off at its declared size, so nothing is written past them. Manifests are cached by digest too, so a build of a reference that
   pins a digest, with its layers cached, makes no request at all. A tag needs one
   request, for its manifest.
3. **Unpack into a tree.** Layers are applied in order to a root filesystem
   held in memory (`tree.rs`), never to the host's: gzip and zstd layers, in
   OCI or Docker media types. `.wh.<name>` deletes and `.wh..wh..opq` makes a
   directory opaque, in both cases only for what lower layers put there, as the
   specification says. Hard links share a node, and are hard links on the disk.
   Absolute paths and `..` are errors. A write through a symlink is resolved
   inside the tree as a `chroot` would (an absolute link points at the tree's
   root), and a link to nowhere is an error. Modes, owners and times are the
   layer's. FIFOs are kept; device nodes are not written to the disk (they are
   counted in the log: the container runtime makes the container's own `/dev`);
   extended attributes (file capabilities) are dropped. The tree is in memory,
   so the image's uncompressed size is the builder's memory, capped at 2 GiB,
   and the tree is bounded in other ways, so that an image cannot exhaust the
   builder with a small download: paths of at most 4096 names, names of at most
   255 bytes, symlink targets of at most 4096 bytes and a million nodes.
4. **Write `config.json`** (`runtime.rs`), the one place where the policy for a
   container lives: `Entrypoint` and `Cmd` as the arguments, `Env` over Docker's
   defaults (`PATH`, `HOSTNAME`, `TERM=xterm`, `HOME`), `WorkingDir` (made if
   the image lacks it), `User` as a name or number (names are looked up in the
   image's `/etc/passwd` and `/etc/group`, with supplementary groups, as Docker
   does), the hostname from the image's name (`library/python` is `python`),
   a terminal, and the namespaces, mounts, masked paths and cgroup limits of
   `guest/bundle` (64 MiB of memory, 64 processes, half a CPU), with Docker's
   default capabilities (the fourteen images are written to run with, rather
   than the three `crun spec` grants). `noNewPrivileges` stays on, as in
   `crun spec`, which Docker does not set: a setuid binary in the image (`su`,
   `sudo`) does not gain privileges in the container, and file capabilities are
   dropped anyway, so processes that need either to work (rare in the images
   this is for) need `config.json` changed. The Entrypoint and the Cmd are also
   recorded apart, in `annotations` (see below). A test fails if `guest/bundle`'s
   limits drift from the Rust ones.
5. **Make the disk** (`disk.rs`). The tree is staged to a new directory, made
   with mode 0700 in the output's directory (so nothing in an image, a setuid
   file say, is reachable by other users while it is there, and nothing but
   what the build made is ever removed), as root, or
   under `fakeroot`, which keeps what `chown`, `chmod` and `mknod` were told, and
   `mke2fs -d` builds the filesystem from it, so owners and modes inside the image
   are the layers', not the builder's (a test reads them back with `debugfs`, and
   CI runs it under `fakeroot`). I chose `mke2fs -d` under `fakeroot` over
   writing ext4 from Rust (a great deal of code to get right) and over `debugfs`
   scripts (slow, with every file staged as well). The filesystem is ext4 with no
   journal (it is mounted read-only), no reserved blocks and a UUID taken from the
   manifest digest; it holds `config.json` and `rootfs/`. Its size is worked out
   from the tree, with headroom, unless `--size` is given (a size that cannot hold
   the files and inodes is refused before `mke2fs` runs, and an estimate that
   `mke2fs` still finds too small is grown, with its message logged). `python:3-alpine` is 63 MiB.
6. **Chunk it for the browser** with the chunker as it is:
   `bash scripts/chunk-rootfs.sh target/images/python-3-alpine.ext4
   target/web/images/python-3-alpine`. The browser does not use it yet (7c).

#### Precompiled bytecode

`rvpod image build --precompile` (the default in `scripts/build-image.sh`;
`PRECOMPILE=0` skips it) runs the image's own Python over its library, in the
guest, before the disk is written, so that the disk carries `.pyc` files and the
REPL starts without compiling anything:

1. The image is unpacked and written to a scratch disk as usual.
2. The guest the `linux` command boots (`target/linux/Image` and
   `rootfs.ext4`, or `--kernel` and `--root-disk`) is started with that disk
   read-only as `/dev/vdb` and an empty scratch disk as `/dev/vdc`. The agent runs
   `rvpod-image-bundle` with the compile as the container's command: the
   image's `python3` running `compileall.compile_dir` over
   `/usr/local/lib/python3.N` (one process, quiet, the library as
   `unchecked-hash` and its `site-packages` as `checked-hash`; see below).
3. The compile writes into the overlay's upper layer (memory), and `tar` copies
   its `.pyc` files to the scratch disk.
4. The host reads that archive, keeps only regular, non-empty
   `__pycache__/NAME.cpython-TAG.pyc` files whose `NAME.py` is in the image
   (anything else the guest wrote is ignored, and counted in the log), gives
   each its source's modification time, and adds them to the tree.
5. The disk is written from the tree, as it is for any image.

The alternative was to let the guest write the image disk itself (attach it
read-write, run the compile, and keep the disk). That is simpler, but then the
bytes of the disk are whatever the guest's kernel and `e2fsck` made of them, the
guest's clock goes into every inode, and the layout is no longer the one
`rvpod_oci::disk` guarantees. With the overlay the disk stays read-only to the
guest, the guest's output is a list of files that the host can check, and the
host still writes the one disk the one way. The cost is a second write of the
tree (the scratch disk).

The bytecode carries a hash of its source and no timestamp, which is what makes
it deterministic and independent of the build's clock. Two kinds are written
(`rvpod_oci::precompile::command`):

- The standard library is `unchecked-hash`: Python never compares the bytecode
  with its source, which saves reading the source on every import. The library is
  not something a container normally changes. **The consequence**: if anything in a
  running container rewrites a `.py` file of the standard library in place
  (a patch, say) without removing its `__pycache__` entry, the old bytecode is
  used and Python does not notice. Python's own tools do not do that to the
  library; if you do, delete the `.pyc` as well.
- `site-packages` is `checked-hash`: Python hashes the source when it imports
  a module and recompiles if the bytecode is not for it, so a reinstalled or
  patched package works. The cost is one read and hash of the source per import,
  and the REPL imports nothing from there: the prompt still comes after 753
  million instructions, as it did with every file `unchecked-hash`. The disk is
  as deterministic as before.

Marshal output is deterministic, so the same image and the same Python give the
same `.pyc` bytes.

A build that is killed part-way leaves its scratch disk, `.rvpod-precompile-*`,
beside `--out` (a normal exit or error removes it); it can be deleted.

The compile is the slow part of the build (it is the whole of Python's library
run through Python's compiler at emulator speed: for `python:3-alpine`, 1098 modules and 19 MiB of bytecode in 33 billion instructions, about 17 minutes of a release build), and is run once
per image digest: CI caches the finished disk keyed on the digest and on what
decides its contents (the pipeline, the guest and the build script).

#### Reproducibility

The disk's bytes are a function of the image alone: the UUID and hash seed come
from the image's digest, `mke2fs` is given `SOURCE_DATE_EPOCH` and
`E2FSPROGS_FAKE_TIME` set to the latest modification time in the tree (so no
file's time is cut short), and a `debugfs` pass sets every inode's change and
access time to the same instant, which nothing else can do (`mke2fs -d` copies
them from the staging directory, where they are the moment of the build).
`the_same_tree_builds_the_same_disk_bytes` builds one tree twice, a second
apart, and compares the bytes. So the chunks of the disk (`chunk-rootfs.sh`) are
the same ones for the same image digest, and an upload that has them already
sends nothing. What changes the disk is a change to the image, to `--precompile`'s
Python (it is the image's own), or to the tools: `mke2fs` of a different version
may lay a filesystem out differently, so the version is in CI's cache key through
the runner's image.

#### Rate limits

Docker Hub allows an anonymous address 100 manifest pulls per six hours. When
`registry-1.docker.io` answers `429`, the client logs it and retries the same
request on `mirror.gcr.io`, Google's public mirror of Docker Hub, and keeps using
the mirror for the rest of the run. Only a `429` moves to the mirror (a `404`
or a `401` from the registry is the answer), the registry's token is never sent
to the mirror, and every blob and manifest is still checked against the digest
asked for, so a mirror can only fail, not substitute. A `429` from the token
service (`auth.docker.io`, which has limits of its own) counts the same.
The mirror holds only what has been pulled through it, so a `404` from the mirror
is tried again on the registry (and the mirror stays first for the next
request). Errors name the host that sent them. Images from other registries are
not affected.

A mirror may hold a tag from before the registry moved it. A digest never
changes, but what a tag names does, so `rvpod image digest` (which names CI's
cache) says so on stderr when only the mirror answered, and `--primary-only`
(which CI passes) makes it an error: a cache is never keyed on a digest that may
be stale.

#### In the guest

The agent and its protocol (version 2) are unchanged. Preparing a disk is
`rvpod-image-bundle [DEV [DIR]] [--entrypoint] [-- ARG...]` (`guest/image-bundle`), a script in
the root disk beside `rvpod-bundle`: it mounts the disk read-only (default
`/dev/vdb`), puts an overlay over its `rootfs` whose upper layer is in a tmpfs,
copies `config.json` (with `ARG...` as the Cmd, if given: the image's Entrypoint
is kept, as for `docker run IMAGE ARG...`, and `--entrypoint` makes `ARG...` the
whole command, as `docker run --entrypoint` does), and prints the bundle's path, `/run/image/bundle`. A host runs
it with `Run` and then starts the container with `Container` on that bundle, both
of which version 2 has; nothing about a disk needed the agent. The container
always starts from the image as built, and what it writes is in memory and gone
with it. Running it again starts over.

The REPL test is `runs_the_python_repl_from_a_precompiled_image_disk`: it starts
the image's default command (`python3`) in a container on a terminal, reads the
banner and `>>> `, types `6*7` and reads `42`. It needs the precompiled disk. On
`python:3-alpine` the prompt comes 753 million instructions (25 s of a release
build) after the container starts, and the `42` 7 million later; without
`--precompile` it had not come after two billion. The test prints both counts
and fails above a billion.

The exit test of 7b is `runs_python_from_an_image_disk_with_crun`
(`crates/rvpod-machine/tests/linux_boot.rs`): it boots the Alpine root disk with
`python:3-alpine`'s disk as the second, runs
`python3 -c 'print(6*7)'` in a container through the agent and reads `42` from the
session (150 million instructions from the container's start), then runs the
image's shell to check that the image's hostname, user, working directory and
`PATH` are in effect and that writes land in the overlay and not on the disk. It
needs the disk from `scripts/build-image.sh lock:python`, and is gated by
`RVPOD_REQUIRE_LINUX` like the others. CI builds the disk with a cache keyed on
the digest the tag names, and the nightly build pulls it afresh.

Known limits:

- Slow first imports without `--precompile`. `python:3-alpine` ships no `.pyc`
  files, and the overlay is in memory, so each container compiles from source
  every module it imports that is not frozen into Python: `import re` or `typing`
  costs seconds of emulated time, and Python's own REPL (which imports a dozen
  such modules) had not reached its prompt after two billion instructions.
  `--precompile` (below) removes that.
- Anonymous pulls only, and Docker Hub limits them per address (see "Rate
  limits").
- A container has its own network namespace, with a loopback interface and
  nothing else: only the guest's shell is on the network (see "Networking").
- Image volumes (`VOLUME`), exposed ports, health checks and `STOPSIGNAL` are
  ignored.

### Networking

Phase 8 gives the guest the internet, by name, through a relay, with no
operating-system networking in the emulator: **the guest's TCP ends in the
host, in a user-space stack, and a relay opens the real connections.**

```
guest (Linux, eth0)  --virtio-net-->  rvpod-net (smoltcp)  --relay protocol-->  relay  -->  the internet
                                      DNS answered here       one WebSocket       Worker (browser)
                                      TCP ended here          (or in-process)     threads (native)
```

#### The guest's network

| | |
| --- | --- |
| Guest | `eth0`, 10.0.2.15/24, hardware address `02:72:76:70:6f:02`, set up by `guest/init` (static: DHCP would be more code on both sides for nothing) |
| Gateway and DNS server | 10.0.2.2 (the stack), `02:72:76:70:6f:01`; the root disk's `/etc/resolv.conf` says so |
| Names | an allow-listed name resolves to an address from 198.18.0.0/15 that stands for it |
| IPv6 | none |

The kernel gained `NETDEVICES`, `VIRTIO_NET` and `INET`, and nothing else of
networking (see `guest/linux.config`). The device (`rvpod-devices`,
`virtio/net.rs`) offers one feature, a MAC address: no checksum or segmentation
offload, so every frame is whole, and it keeps at most 256 frames each way, so a
guest that sends faster than the host takes is held back and a host that sends
faster than the guest takes is told to stop. The interface is **always** in the
machine, whether or not the host has a network to give it (the machine's layout,
and so a snapshot's, depends on it), and is the last device, after the agent's
console.

#### Names, not addresses

The guest never learns a real IP address. DNS is answered by the stack, and
nothing is asked of the network: an allow-listed name (`pypi.org`) gets an A
record in 198.18.0.0/15 (RFC 2544's benchmarking range, used by nothing real; the
address is a hash of the name, so it is the same in every session), and any other
name is NXDOMAIN. AAAA and other types get an empty answer. A TCP connection to
one of these addresses on an allowed port is a connection to *the name*: the
stack looks the name up from the address and asks the relay to open
`name:port`. So the allow-list is applied to the name in the guest's resolver,
again when it connects, and a third time, by name, by the relay, which resolves
it itself. There is no way for the guest to name an address: a connection to
anything else (an IP literal, a real address, an allowed name on another port)
is reset at once, and all other UDP, ICMP (apart from a ping of the gateway) and
non-IPv4 traffic is dropped. TLS runs from the guest to the far end, so the
relay sees ciphertext, the name, and how much.

The list, in `crates/rvpod-relay-protocol/allowlist.txt` (one rule per line: an
exact name or `.suffix`, and ports):

| Name | Why |
| --- | --- |
| `pypi.org`, `files.pythonhosted.org` | `pip install` |
| `github.com` | `git clone https://github.com/...` (smart HTTP: `info/refs` and `git-upload-pack` are on `github.com` itself, which was checked) |
| `codeload.github.com`, `objects.githubusercontent.com` | the archives and release assets that `pip install git+https://...` and archive downloads are sent to |
| `dl-cdn.alpinelinux.org` | `apk`, over https |

All on port 443 only. Container registries are not on it. A name's rules are
checked exactly: names are lower case, in one canonical spelling (no trailing
dot, no IP literal in any notation, no `0x7f.1`), and a `.suffix` rule matches
only names below it. `canonical_name` and `Policy` have the tests for every one
of those, in Rust and in the Worker.

#### The relay protocol

`crates/rvpod-relay-protocol`: one connection (a WebSocket in the browser)
carries all of a guest's TCP connections, called streams, as binary messages
(one protocol message per WebSocket message). The relay speaks first, with
`Hello` (the version, and how many streams it allows). The stack opens a stream
with `Open` (stream number, port, name); the relay answers `Opened` or
`Refused` (not allowed, unreachable, limit, invalid). Then `Data`, `Credit`,
`Shutdown` (half-close) and `Reset` in both directions. Stream numbers only grow
and are never reused.

Flow control is by credit, as the agent channel's windows are: each direction of
each stream starts with 64 KiB of credit; a sender spends it with `Data` (at most
16 KiB a message) and the receiver grants more once it has passed the bytes on,
so neither side holds more than a window per stream, and a slow guest slows the
far end through TCP, and the reverse. A relay that is sent more than it granted
resets the stream, and a stack does the same to a relay. The protocol, its wire
bytes (fixed by test vectors) and its refusal cases are specified and tested in
that crate, and the stack and the native relay are tested against each other
and against real sockets.

#### The stack

`crates/rvpod-net`, `no_std`, built on [smoltcp](https://github.com/smoltcp-rs/smoltcp).
Each connection is a smoltcp socket made for the guest's SYN, if the name and
port are allowed and the relay has room (16 streams). The SYN-ACK is *held back*
until the relay says `Opened`, so the guest's `connect()` succeeds only if the
connection does; a `Refused` is a reset, at once. A stream that the relay does
not open within 30 s is given up on. Frames from the guest pass a filter before
the stack sees them (`wire::admit`): the right hardware and IP source, no
fragments, and only the traffic above. The stack knows the guest's hardware
address from the start (it begins as if the guest had asked for the gateway's),
so a guest restored from a snapshot, which never asks, is answered at once.

With no relay (networking off, or the relay lost) every lookup is answered
SERVFAIL and every connection reset, so the guest finds out at once instead of
waiting for a timeout. Losing a relay resets every connection.

#### Natively

`rvpod linux --net` gives the guest the network through the native relay
(`crates/rvpod-relay`: threads and sockets, the same allow-list, names resolved
by the operating system with an answer that is not a public address refused, so
an allowed name cannot be a way to the developer's own network). A cold boot
passes the wall-clock time on the kernel's command line (`rvpod.time=`, read by
`guest/init`), and a restore sets it through the agent (`date -u -s`): a guest has no clock of its own,
and TLS refuses a certificate that is not yet valid. Without `--net` the
interface is still there and the guest fails fast.

`crates/rvpod-cli/tests/network.rs` boots the guest, restores it as the browser
does, and has it `wget` from an HTTP server on the test's own machine: no
internet, a test-only name (`fetch.test`, port 80) added to the allow-list and a
resolver that sends it to the local server. It checks a small file and a
3 MiB one by hash (which is several windows of flow control), that a name that
is not listed does not resolve and that an address, a loopback address and a port
that is not allowed are refused at once, a ping of the gateway, UDP going nowhere,
a guest with no relay failing fast, and **a snapshot taken with a connection
open**: restored into a new machine with a new stack and relay, the guest's
interface and address are as they were and a new connection works at once.
`RVPOD_E2E_INTERNET=1` adds a test against the real internet: `apk add git
py3-pip`, `git clone` and `pip install` over https, through the production
allow-list.

```sh
cargo test --release -p rvpod-cli --test network -- --nocapture --test-threads 1
cargo test -p rvpod-net -p rvpod-relay-protocol -p rvpod-relay
```

#### In the browser

On by default. The page's worker (`web/src/worker.ts`, with `web/src/net.ts`)
asks the site for a token (`POST /relay/token`), opens one WebSocket to
`/relay` (`wss:` on https), and, between slices of the guest, hands the relay's
messages to the stack in the wasm (`Vm::net_message`), runs it (`net_pump`) and
sends what it has for the relay (`net_take`). A message from the relay wakes a
sleeping worker; the stack's own timers (TCP retransmission) bound its sleeps.
Once the guest's agent is up, the worker sets the guest's clock with the agent
(`date -u -s`), for a restored machine as for a cold boot.

| | |
| --- | --- |
| Indicator | the header's "Network": `on` (the relay has said hello), `connecting`, `unreachable, retrying` (with the reason in its tooltip; the wait grows to a minute), `not available here` (the site has no relay or no key: not retried) or `off`. `data-network` on the body and on the indicator say the same for tests. |
| Turn it off | `RvpodVm`'s option `network: false`, or `?network=off` on the page's address (the one parameter besides `?snapshot=off` a deployed page reads, because it only takes something away). Off, the guest's interface is there and nothing answers: lookups fail at once and the page never contacts the relay. |
| A relay that goes | every connection is reset and lookups fail until the worker has reconnected (a new token, a new `Hello`). A machine never stops for it. |
| Tests | `web/serve.mjs --relay` serves `/relay` with the Worker's own `Session` (`web/relay-dev.mjs`), whose only reachable far end is the dev server itself as `fetch.test:80` (a development page adds that name to the guest's allow-list with `?netallow=fetch.test:80`; a deployed page ignores `netallow`). `web/tests/network.spec.ts` fetches a small file and 3 MiB (by hash) through the guest's own `wget`, checks the refusals, a cold boot, the clock and `?network=off`. `web/deploy-tests/network.spec.ts` (its own job after a deploy) does `apk add git py3-pip`, `git clone` and `pip install` on the live site. |

**Containers have no network.** `crun` gives a container its own network
namespace with a loopback interface and nothing else, so `pip install` *inside
the Python container* fails to resolve. Only the Alpine shell is on the
network. The live smoke test therefore uses the Alpine shell (with
`apk add git py3-pip`, which needs the relay too) rather than the container.
Giving containers the guest's network (sharing its network namespace, and a
`resolv.conf` in the bundle) is a change to the image pipeline and its pinned
disk, and is left for later.

#### After a restore

A stack is not part of a snapshot. A frame in transit is lost, as if the cable
had been pulled; a connection the guest had open is known to nobody in the new
host, which answers its segments with a reset, so the guest's end fails the way a
connection to a rebooted server does, and the program opens another. The
interface, its address and its routes are in the restored RAM, and the
gateway's hardware address is fixed, so the guest needs nothing done; names the
guest looked up before keep their meaning (the table is a function of the
name). The guest's calendar is the snapshot's until the host sets it.

### Snapshots

A snapshot is the whole machine at one instant, with the disk changes the guest
had made by then, in one file. Alpine boots to a prompt in about 2.3 s natively
and its snapshot restores, and the agent answers a `Ping`, in about 150 to 190 ms.

```sh
# Build one: boots to the guest agent's Ready, runs sync, writes the file.
cargo run --release -p rvpod-cli -- snapshot target/linux/Image \
  --disk target/linux/rootfs.ext4 \
  --append "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init" \
  --out alpine.snap                    # --chunked DIR for a chunked disk
cargo run --release -p rvpod-cli -- snapshot-info alpine.snap

# Resume it, with the same disks in the same order. Press Enter for a prompt.
cargo run --release -p rvpod-cli -- linux --restore alpine.snap \
  --disk target/linux/rootfs.ext4
```

`snapshot` defaults to 256 MiB of RAM (what the browser gives the guest) and
compresses at zstd level 19, which is worth a few seconds for a file that is
built once and downloaded many times (`--zstd-level N` changes it; `--no-sync`
skips the `sync`). `linux --restore` takes the RAM size from the snapshot, and
if the snapshot is from another build and an `Image` was given, it boots from
scratch instead. After a restore the guest's disk changes are discarded when
the process exits, so the image the snapshot is keyed to stays what it was.

#### The file

All integers are little-endian. The header is checked before anything is
decoded:

| Field | |
| --- | --- |
| magic `RVPODSNP` | 8 bytes |
| format version | `u32` (1) |
| emulator version | `u32` length, then UTF-8: `<identity> <crate version>+<build>`, e.g. `0123456789abcdef 0.0.1+ddd142829437`. Only the identity, the first word, is compared; see below |
| number of sections | `u32` |
| per section: tag, absolute offset, length, CRC-32 of its bytes | 4 bytes, `u64`, `u64`, `u32` |
| CRC-32 of everything above | `u32` |
| the sections, in order, with no gaps | |

| Section | Holds |
| --- | --- |
| `META` | the layout: RAM size, and each virtio slot's device kind and configuration (a disk's capacity, read-only flag and serial), and which slot is the agent's |
| `HART` | registers, `pc`, privilege, every CSR, the LR/SC reservation |
| `PLAT` | `mtime`, the SBI timer deadline, interrupt lines, CLINT, PLIC, UART |
| `VIRT` | each virtio slot's transport, queues and the device's own state |
| `RAM ` | RAM: a bitmap of which 4 KiB pages are present (all-zero pages are left out), then the present pages of each 1 MiB stretch of RAM as one independent zstd frame |
| `DISK` | per disk: the base image's identity (the chunk manifest's id), its size, and the overlay delta: the numbers of the 4 KiB blocks written, and their contents as one zstd frame |

The state sections are written by hand, field by field, in a fixed order, by
the component that owns the state (`rvpod-state` is the `Writer` and `Reader`),
not derived from the Rust types: a refactor cannot change the format by
accident, and changing what is saved is an edit that bumps the format version.
serde was not used for that reason. Decoding never panics: every count is
checked against the bytes left before it allocates, and a state no hart or
device could have been in is an error.

A reader stops at the first of: bad magic, a format version it does not read,
another emulator version (so a stale snapshot falls back to a cold boot), a file
shorter than its table says, a bad header checksum, an inconsistent table, a bad
section checksum. Only then is anything decoded. A restore checks the
machine and the disks the host attached against the snapshot, decodes the
overlays, and checks RAM; then applies them. If any step fails, the machine and
the disks are as they were (the machine's own state is read in full before any
of it is applied, and the disks' overlays are put back if a later step fails).

RAM is restored into the machine's own buffer, never into a second one, because
in WebAssembly linear memory does not shrink and a copy of a 256 MiB RAM would
stay for the life of the page. So RAM is decoded twice: once into a reusable
1 MiB scratch buffer, to prove every frame good before anything is touched, and
then in place, zeroing the pages the snapshot leaves out. The second pass cannot
fail on a frame the first accepted (decoding is deterministic); if the host runs
out of memory there, the machine is not usable and must be discarded.

The emulator version is what stops a snapshot from one build being restored by
another whose state layout differs. What is compared is its **identity**: a
hash of the sources of the crates that define saved state (`rvpod-core`,
`-devices`, `-machine`, `-state`, `-snapshot` and `-storage`: each one's `src/`
and `Cargo.toml`). The same rule applies to a clean tree, a tree with
uncommitted changes and a source tarball with no git, and to every target, so
the wasm build of the same sources has the same identity as the native build
that wrote a snapshot. The git commit (with `-dirty` for uncommitted changes to
the sources, or `unknown`) follows it for display and is never compared.

The hash is FNV-1a over each file in path order: the length and bytes of its
`/`-separated path relative to `crates/`, then the length and bytes of its
contents with CRLF read as LF (so a Windows checkout agrees with a Linux one).
Every piece is length-prefixed, so two different sets of files cannot feed it
the same bytes. It tells builds apart; it is not tamper-proofing, and it does
not cover the toolchain. `build.rs` reruns when any hashed file changes, and
when git's record of the checkout does (for the displayed commit).

**This is what drives 6c's deploy pipeline.** A snapshot stays valid across
every commit and merge that leaves those six crates alone: a README or `web/`
change, a CI tweak, a squash merge that rewrites the commit hash. A snapshot
built and tested on a branch is the one `main` loads after the merge, and the
snapshot and the wasm need not be built from the same commit, only from the
same state sources. It also means a change to those crates, even a comment or
a test in one, invalidates published snapshots until they are rebuilt. A host
that gets the mismatch falls back to a cold boot. `rvpod snapshot-info` prints
the full string.

zstd is decoded with `ruzstd`, which is pure Rust and builds for
`wasm32-unknown-unknown`, so the browser can read the same file. Encoding is the
caller's choice (`rvpod_snapshot::Compressor`): the `rvpod` binary uses the C
`zstd` library, kept out of every crate the browser builds; `PureRust`, which
is `ruzstd`'s encoder at its fastest level (the others are not implemented yet), is for hosts without a C
compiler and for tests, and gives a file about 1.6 times the size (measured on
the Alpine boot's RAM: 4.8 MiB against 3.1 MiB at zstd level 3).

#### What is saved

| | Saved | Not saved |
| --- | --- | --- |
| Hart | `x` and `f` registers, `pc`, privilege, `instret`; every CSR (`mstatus`, `satp`, `mtvec`/`stvec`, `mepc`/`sepc`, `mcause`/`scause`, `mtval`/`stval`, `mie`, both halves of `mip`, `medeleg`/`mideleg`, `fcsr` as `fflags` and `frm`, `mcycle`/`minstret`, `time`, `stimecmp`, `mcounteren`/`scounteren`, `menvcfg`/`senvcfg`, `mscratch`/`sscratch`); the LR/SC reservation; the `WFI` flag | The TLB and the decoded-instruction cache: pure optimisations, flushed on restore. `Hart::ebreak_halts` and `Hart::sbi_in_host`: the host's configuration of the machine, not guest state, so a restore keeps whatever the host set (a Linux host sets `sbi_in_host` when it builds the machine, as `Board::new` does). PMP is not implemented (it reads as zero), so there is nothing to save |
| Platform | `mtime`, the SBI timer deadline, the external interrupt lines and the recompute flag, `tohost`, CLINT `msip` and `mtimecmp`, PLIC priorities, levels, pending, in-service, enables and thresholds, UART registers and FIFOs including unread output | `Machine::pace_idle`: the host's choice |
| virtio slot | `Status`, feature selectors and the features the driver accepted, queue selector, interrupt status, every queue's size, `ready`, descriptor, available and used addresses, `next_avail` and `next_used`; the console's two buffers | The host backends: a disk's contents, the entropy source, the host end of the agent channel. The host attaches them again, and a restore checks the layout (kinds, order, a disk's capacity, read-only flag and serial) first |
| RAM | every page that is not all zero | all-zero pages (restored as zero) |
| Disks | the base image's identity, its size, and every block of the overlay | the base image itself, and the chunk cache (a cache of the base) |

The rng and block devices have no state beyond the transport's. A snapshot is
taken between instructions with no request in flight on the host side (a disk
read waiting for a chunk): `Machine::save_state` refuses with `Busy`, and the
builder runs on until the chunk is served.

#### The disk

The guest's RAM holds the kernel's page cache and the ext4 state of the disk *as
it was at snapshot time*, and booting Alpine read-write writes to it (the
superblock, the journal). The base image plus nothing is not that disk. So:

- The builder never lets the guest write the image. Each disk is a `CowDisk`
  over the image file (read-only underneath), or a `ChunkedDisk` over in-memory
  stores seeded from a chunk directory.
- The snapshot carries the overlay delta, keyed to the base's identity: the chunk
  manifest's id. A plain image's identity is the id of its chunking at the
  default chunk size, so the same image has the same identity as a file and as
  chunks, and a snapshot built over one restores over the other (tested).
- A restore replaces the overlay with exactly the delta, and refuses a disk
  whose identity or size differs (`Error::DiskIdentity`). Hashing a plain image
  takes about 0.2 s for 256 MiB; a chunked disk needs only its manifest.
- The builder asks the agent to run `sync` before it saves (`--no-sync` skips
  that), so the guest's dirty pages are written back and the journal is
  committed. The Alpine boot's delta is 17 blocks (68 KiB, 1.4 KB compressed).

#### Sizes and times

Alpine booted from its root disk to the agent's `Ready`, 256 MiB of RAM, 68.5
million instructions, measured natively in a release build on a 2-vCPU
container:

| | |
| --- | --- |
| Pages present | 3175 of 65536 (12 MiB) |
| Snapshot, zstd level 19 | 2.84 MB (2.7 MiB): RAM 2.84 MB, state 1.3 KB, overlay 1.4 KB |
| Snapshot, zstd level 3 | 3.18 MB |
| Cold boot to `Ready` | 2.3 s |
| Save (scan, compress, write the bytes) | 4.7 s at level 19, 0.1 s at level 3 |
| Restore (state, RAM in two passes, overlay; checksums take 1 ms) | about 110 to 140 ms (55 ms before RAM was restored in place) |
| The reseed after a restore (one agent round trip) | about 15 to 25 ms |
| Restore, reseed and `Pong`, chunked disk | about 150 to 190 ms |
| Restore, reseed and `Pong`, plain image | about 370 ms (0.2 s of it hashing the image) |

#### After a restore

- **The clock.** The guest's clock resumes from the snapshot's `mtime`: no wall
  time passes for it while the snapshot sat in a file, and nothing injects a
  jump. There is no RTC, so the guest's calendar date is whatever it was when the
  snapshot was taken, until something sets it. Timers set before the snapshot
  fire when `mtime` reaches them, as they would have.
- **The agent.** The agent sends `Ready` once, before the snapshot is taken. A
  host that restores a snapshot must not wait for a fresh `Ready`: it sends `Ping`
  and waits for `Pong`. The tests check that the first message after a restore is
  that `Pong`.
- **Random numbers.** Restoring the same snapshot twice starts every guest from
  identical kernel randomness: the CRNG state, hash seeds and any keys, nonces or
  identifiers the guest derived before the snapshot are all in the saved RAM, and
  the kernel does not reseed from virtio-rng at once on its own (there is no
  VM-generation-ID device). So a host must send `Reseed` right after a restore,
  before anything else: at least 64 bytes from its own CSPRNG, which the agent
  adds to the kernel's pool with `RNDADDENTROPY` (credited) and then forces a
  reseed with `RNDRESEEDCRNG`; if an ioctl is refused it writes the bytes to
  `/dev/urandom` instead (mixed in, not credited) and the `Reseeded` response
  says which happened. `rvpod linux --restore` and `snapshot::restore` do this;
  `snapshot::restore_unseeded` does not, for tests that need the state as saved,
  and the browser host does the same (see "Restoring in the browser"). The test restores one
  snapshot twice and shows `head -c 32 /dev/urandom` differs between the two,
  and that without the reseed it is identical. What this covers: everything the
  guest draws from the kernel after the reseed. What it does not: processes that
  were already running when the snapshot was taken keep any state they derived
  before it (a Python `random` seeded at start-up, a daemon's session keys, an
  already generated key), because they never ask the kernel again. The snapshot
  guest runs only the agent and init, so for the published one that is little,
  but a snapshot of a guest that ran something with secrets in memory would
  clone them.
- **The host's end.** The entropy source and the disks are the host's: a restore
  does not rewind them.

The tests (`cargo test --release -p rvpod-snapshot --test linux -- --test-threads 1`
and `-p rvpod-cli --test snapshot`) boot the guest. The first snapshots the
initramfs boot at several points (early, mid-boot, with `STIP` pending, with
console input waiting, after a disk write), restores each into a fresh machine,
checks the two are identical, that saving the restored machine gives the same
bytes, and that both stay identical (registers, CSRs, device state, every byte of
RAM, the disk, the console) over more steps. Time is the machine's own, one tick
per step, so the comparison is exact. The second builds Alpine's snapshot with the builder's
code path, restores it into a fresh machine over fresh stores, pings the agent,
runs commands and reads back a file it wrote, and does the same with two
`rvpod` processes. The container, rejection and rollback tests need no guest and
also run under Wasmtime.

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
`?machine=NAME` picks another machine's overlay. (These parameters, like the
other developer knobs, are read only on a development page: see "What the address
may say".) A cold boot to a prompt takes
about 4 to 5 s in each engine and fetches 13 chunks, 3.4 MB; the page's header
shows the speed in MIPS (see "Speed" below), the chunks fetched and cached, and
the size of the overlay.

How it works:

- **Slices.** The worker runs the interpreter in slices of about 4 ms of wall
  time. The instruction count is adjusted to the measured speed. Between
  slices it yields to its event loop, so `stop` and input are always heard.
- **Waiting.** With `pace_idle` on, a guest in `WFI` returns `Waiting` or
  `Idle`. The worker sleeps to the timer deadline or until input arrives
  (`Atomics.waitAsync` on the input ring, or `setTimeout` plus a wake-up
  message where that is missing or cannot be trusted: see "Engines"), then
  advances the guest clock by the time really waited. It never blocks with
  `Atomics.wait`.
- **Console.** On a cross-origin isolated page, keystrokes and output travel
  through two single-producer, single-consumer ring buffers over
  `SharedArrayBuffer` (layout in `web/src/ring.ts`), with no `postMessage`
  per key. Otherwise the page logs a warning and the console uses
  `postMessage`; the page header says which is in use. `?transport=messages`
  forces the fallback.
- **Entropy.** virtio-rng is fed from `crypto.getRandomValues`.

#### Restoring in the browser

`bash scripts/build-snapshot.sh` (after `chunk-rootfs.sh`) boots the guest
natively over the *chunked* disk, with the devices the browser attaches (the
disk in slot 0 with serial `rvpod-disk0`, virtio-rng, and the agent channel,
which the browser attaches on cold boots too), waits for the shell's prompt,
runs `sync`, and writes `target/web/snapshot/snapshot.bin` plus
`snapshot.json`, a descriptor (`rvpod snapshot --json`) with the emulator's
identity, the disk's manifest id, the RAM size, and the file's size and SHA-256.
The dev server serves them under `/snapshot/`. `?snapshot=off` skips them.
The base URL, `<meta name="rvpod-base" content="https://host/path/">` (set by
the deploy), takes every boot asset, including `snapshot/snapshot.json` and the
file beside it, from elsewhere, so a CDN can host them (which is what "Deploying" does).

**What the address may say.** A link is written by someone else, so a deployed
page is configured only by its own `<meta>` tags (`web/src/params.ts`). The only
public URL parameter is `?snapshot=off` (it turns an optimisation off for the
visitor who follows the link, names no asset and changes nothing they have
kept). Every other parameter (`base`, `kernel`, `disk`, `snapshot=URL`, `boot`,
`ram`, `machine`, `snapshotcheck`, `transport`, `waitasync`, and the test hooks
`crash`, `stopafterrestore`, `traprestore`, `reseedfail`, `fetchtimeout`) is read
only when the page is served from `localhost`, `127.0.0.1` or `[::1]`, or its
own `<meta name="rvpod-dev" content="1">` says it is a development page; and even
then an asset URL must be on the page's own origin or one listed in
`<meta name="rvpod-base-allow" content="https://a.example https://b.example">`.
Parameters that are ignored are logged, and listed in `data-params-ignored`. A native test
(`cargo test --release -p rvpod-cli --test browser_machine`) checks that the
browser's machine has the builder's layout, and that a builder snapshot restores
in it.

The worker's flow:

1. Make the machine and attach the disk; fetch the disk manifest and
   `snapshot.json` in parallel. The kernel is fetched only for a cold boot.
2. Compare the descriptor with the machine, in this order, and cold boot at the
   first mismatch with a note saying which: the emulator's identity, the root
   disk's identity, RAM size, then the overlay (below). A snapshot that cannot
   be used is not downloaded.
3. Fetch the snapshot (from the OPFS cache, keyed by its hash, else the network),
   check its SHA-256 against the descriptor's with `crypto.subtle`, and let the
   Rust decoder check its header, layout and disk record again. The descriptor
   is only a hint; the file is what is trusted.
4. Restore: check the sections, import the disk delta, apply the state, write
   RAM in place (`WebAssembly.Memory` does not grow by a second copy).
5. Reseed: 64 bytes from `crypto.getRandomValues` go to the agent before
   anything else talks to the guest, and the worker waits for `Reseeded`.
   The page exposes what the agent did in a `data-reseed` attribute (`credited,reseeded`).
6. Run. The worker sends one Enter, so the guest's own shell prints its own
   prompt over the restored screen, and the user sees a usable prompt without
   typing. This is the guest speaking, not the host drawing a prompt: the shell
   is at its prompt in the snapshot, and a newline asks it to print another.

Any failure after the restore began (a bad checksum found late, a failed reseed,
a storage error) discards the machine and its overlay changes, makes a fresh
machine, and cold boots, with a note. There is no half-restored machine.

**The overlay policy.** A snapshot holds the disk changes the guest had made by
then, so restoring it replaces the disk's. The page therefore restores only over
a *pristine* overlay: one just created, reset or empty. A one-byte marker in
OPFS says `P` (pristine, written durably before the snapshot's delta is
imported) or `U` (used, written durably before the guest's first write
reaches the disk). An empty overlay is always pristine; a non-empty overlay with
no marker, from before this existed, counts as used. A used overlay always cold
boots, keeping the user's changes, with the note "the disk holds changes from an
earlier session"; Reset deletes the overlay and the next load restores again.
Details that matter:

- Nothing about the marker is cached. Every guest write looks at the record as
  it is now (a cached "already marked" flag went stale when a restore wrote `P`
  over a leftover `U`, and the restored guest's writes then went unrecorded and
  were wiped by the next load). A leftover `U` on an overlay with no blocks (a
  new root disk emptied it, or the page died between the record and the first
  block) is cleared when the disk is attached.
- The *host phase*: between the restore and the answer to the reseed the guest
  is not yet the user's, and what it writes (a journal commit) is the host's.
  Writes then leave the record at `P`; the first write after `Reseeded` records
  `U`. A reseed that fails after the guest wrote therefore leaves an overlay the
  cold boot may empty (the page says how many bytes it threw away), and the next
  load can restore.
- If the page dies between the import and the first run, the overlay holds the
  delta marked `P`: the next load either restores the same snapshot again, or,
  if it cannot, empties the imported overlay before cold booting, so it is never
  mistaken for the user's work.
- If the worker traps in the wasm while restoring (a bug, or a forged snapshot),
  that wasm instance is never used again: the page starts a fresh worker with the
  snapshot disabled and says why.

**Return visits.** Once the guest has written to the disk in a session, later
loads cold boot (about 4 s) until Reset: the snapshot serves the first visit and
a clean start. To make an *idle* session stay pristine the guest does not write
on its own account: `guest/init` remounts the root `noatime` (the first exec of
a binary otherwise dirties its inode) and sets `HISTFILE=/dev/null` (busybox's
shell appends every command line to `~/.ash_history`, a disk write per command,
so merely typing made the overlay used). Nothing else runs in the guest (no
syslog, no cron), and the agent writes nothing. A load, 30 s idle, typing `ls`
and `echo`, and a reload still takes the snapshot path (the Playwright test
"an idle session stays pristine"). Anything the user saves is a write, and
makes the overlay theirs. The proper fix for return visits is *per-user
snapshots* (a snapshot taken from the user's own session, restored with their
own overlay): a later phase, and a known gap below.

**Measurements** (`web/bench/restore.spec.ts`; Playwright's engines on Linux;
median of 7 warm loads, the snapshot already cached in OPFS; ms):

| Engine | Cold boot to prompt | First visit (fetch) | Warm, prompt | of which worker | RAM check | RAM write | reseed |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Chromium | 3751 | 666 | 439 | 294 | 0 | 69 | 11 |
| Firefox | 4673 | 1365 | 610 | 361 | 0 | 90 | 7 |
| WebKit | 4159 | 1062 | 454 | 306 | 0 | 80 | 8 |

Those are with the default RAM check, `skip`. "Prompt" is from navigation to the
prompt on screen, so it includes loading the page and the wasm module; the
phase 6 criterion (a shell within 2 s of load with a warm cache) is met with a
large margin in all three, and is measured, not gated. "Deploying" below
measures it again, against the published site, after every deploy.

**Checking RAM, and the double decode.** RAM is compressed in 4 KiB-page runs
and decoding it takes time. Rather than a restore that fails half-way, the
decoder can decode twice: once to check the whole section, once to write it.
Three ways were measured (Chromium / Firefox / WebKit, warm prompt in ms, memory
growth of `WebAssembly.Memory` over the restore):

| Mode | Chromium | Firefox | WebKit | Memory growth |
| --- | --- | --- | --- | --- |
| `two-pass` (decode twice) | 530 | 689 | 512 | 7.9 MiB |
| `retain` (keep the first pass's pages, to 32 MiB) | 470 | 615 | 489 | 19.3 MiB |
| `skip` (default) | 439 | 610 | 454 | 7.4 MiB |

`skip` is chosen: the file's SHA-256 and every section's CRC32 are verified
before any byte is applied, and any failure while writing discards the machine
and cold boots (tested with bytes damaged behind an honest hash), so the extra
pass buys nothing the discard does not already give. It saves 50 to 90 ms and
no memory. `?snapshotcheck=two-pass|retain|skip` selects the others. Separately,
a fresh machine's RAM is known to be zero, so writing a snapshot skips scanning
256 MiB of zero pages (that scan alone was 216 ms of the write phase). Memory
is asserted, not assumed: the Playwright test checks that `WebAssembly.Memory`
grows by far less than the 256 MiB of RAM.

**Known gaps.**

- *Per-user snapshots* are the proper fix for return visits. Today the one
  published snapshot is only restored over a pristine overlay, so a user who has
  saved anything cold boots (about 4 s) on every later visit until Reset.
  Snapshotting the user's own session, with their overlay, would restore it
  whole. It needs somewhere to put it (the browser's OPFS is the obvious
  place) and a way to take it safely; it is not part of 6b.
- The reseed covers what the guest draws from the kernel afterwards; processes
  that derived randomness before the snapshot keep it. The snapshot guest runs
  almost nothing.
- There is no RTC, so the guest's calendar date is that of snapshot time.
- The guest keeps no shell history (`HISTFILE=/dev/null`; see "Return visits").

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

*The cache.* Verified chunks are written to an OPFS file, each in the next free
slot in the order they arrive, with a map that says which chunk is in which slot,
so a reload fetches nothing it already has. The layout is dense, not chunk `i` at
byte `i` × chunk size, because every engine counts a sparse file at its full
length against the origin's storage quota (see "Storage cost" below). The cache is
made durable (data, then map) each time the fetches catch up, and at least every
8 chunks (2 MiB) or 2 s while they go on, so a tab closed mid-fetch loses at most
that much, which is fetched again. A flush writes only the map entries that are
new. The header
shows "N chunks cached (fetched on demand)": most of the image is never read, and
a write of whole blocks needs nothing from the base, so the cache stays well
below the image's chunk count.

*The overlay.* Guest writes never touch the base. They go to a per-machine
overlay file in 4 KiB blocks, the size of ext4's blocks and of a guest page, so
the guest's own writes are almost always whole blocks and need no read of the
base. The overlay is dense too: blocks take slots in the order they are first
written, and the map holds 8 bytes per block written. A write that covers only
part of a block merges with the block as it is now. Reads take an overlay block if
there is one, else the base.

*Consistency.* A block is marked present only after its data is written, and its
map entry reaches storage only after the data has been flushed (the sync handle's
`flush()`), on every virtio-blk `FLUSH` the guest sends. The map is an append-only
log whose entries each carry a check value, and it is read until the first bad
entry, so a torn write just ends the log early (those blocks were never flushed
anyway), and no persisted entry can name a block whose data never reached storage. Everything the guest
flushed (what `sync`, `fsync` and ext4's journal commits ask for) survives a
reload or a crash. Writes it never flushed may be lost when the tab closes,
exactly as a real disk's volatile write cache loses them. The page also asks
the worker to flush when it is hidden, as a best effort that nothing depends on.
The cache and the overlay are keyed to the manifest's hash (the SHA-256 of its
bytes): given a different base image, they are discarded, the page says so, and
the machine starts fresh. A map that is merely unreadable (wrong size, bad
magic, an entry that cannot be ours) is told apart from that: it is also discarded for now,
but the page says the overlay was damaged, not that the image is new. A flush
makes the overlay's data durable whenever anything was written, even over
blocks it already held (a rewritten journal block, say), and appends to the
map only when a block was added.

*Reset* stops the machine, deletes the overlay (not the cache: that holds the
base image, not the guest's changes) and boots again from the clean image.

*One tab at a time.* OPFS sync access handles are exclusive. A second tab finds
the files locked, waits a few seconds in case a closing tab is still releasing
them, and then reports "the disk of machine ... is open in another tab". The
cache is shared by every machine, so this holds whichever machine a tab asks
for.

#### Engines

The suite runs in Playwright's Chromium, Firefox and WebKit, on Linux, on
every pull request (`browser` job, one per engine). Each engine runs against
both dev servers, one cross-origin isolated and one not. Playwright's WebKit is
the engine Safari uses, not Safari: see "Checking in Safari". What each engine
needed:

| | Chromium 153 | Firefox 155 | WebKit 26 (Playwright) |
| --- | --- | --- | --- |
| `Atomics.waitAsync` | works | works (older Firefox has none) | exists, but a timed wait sometimes never settles |
| OPFS sync handles in a worker | yes | yes | yes, in a persistent profile only |
| `getDirectory()` on the main thread | yes | yes | no |
| Second open of a locked file | `NoModificationAllowedError` | `NoModificationAllowedError` | `InvalidStateError` |
| Sparse file in `estimate()` | full length | full length | full length |
| SharedArrayBuffer with COOP/COEP, module workers, 512 MiB initramfs | yes | yes | yes |

- **WebKit's `waitAsync` timeout.** `Atomics.notify` always wakes a `waitAsync`
  waiter, but a wait with a finite timeout stayed pending for over a second
  (a 200 ms wait), and 3 of 20 timed 20 ms waits took 5 s between them. The
  worker sleeps to the guest's next timer with a timed wait, so the guest
  slept through its timers: the disk boot stalled before probing the disk, and
  keystrokes echoed late. The failure is intermittent, so the worker probes
  rather than sniffs the browser: at start-up, in a worker of its own beside the
  boot (the machine's worker is busy with long synchronous steps that would
  delay a healthy engine's timers too), the page starts 24
  waits of 10 ms together and 8 more in turn, and every one must settle within
  250 ms (the probe within 500 ms in all; `probeTimedWaits()` in
  `web/src/ring.ts`). Until the probe has passed, and for good if it fails,
  timed sleeps use `setTimeout` plus a wake-up message from the page when it
  writes input, as a browser with no `waitAsync` does. Untimed waits (the page
  waiting for output) are unaffected. The verdict is on the page as
  `data-timed-waits` on `<body>` (`waitasync` or `fallback`). The browser tests
  require a verdict and log it, but do not fix which one an engine gets (a probe
  can fail under load, or a flaky engine pass by luck, without a bug); the input
  latency checks guard the real symptom, and the probe's unit tests
  (`tests/ring.unit.ts`) check that a `waitAsync` that never settles, or is slow
  once among many waits, is detected.
  Every engine takes the fallback in the test that removes `waitAsync`.
- **Locked files.** A second tab, or a worker not yet dead, gets
  `NoModificationAllowedError` in Chromium and Firefox, which is taken as a
  lock. WebKit says `InvalidStateError`, which can mean other things, so it is
  retried within the same few seconds and, if it persists, reported as a disk in
  use with the browser's own error kept as the cause and quoted in the message
  (`web/src/opfs.ts`).
- **No OPFS in a private window.** WebKit's Private Browsing, which is also
  Playwright's default for WebKit, fails `getDirectory()` with
  "UnknownError: ... unknown transient reason". The page now says so in words
  and names the way out (`?boot=initramfs`, which needs no storage). The tests
  run WebKit in a persistent profile (`web/tests/fixtures.ts`), and one test
  checks the message in a private context. There is no storage-less fallback
  for a machine with a disk: holding the whole cache in RAM would cost memory
  and keep nothing, so it is an error with a way out instead.
- **Sparse files.** The first layout put chunk or block `i` at byte
  `i` × unit of its OPFS file. All three engines count a file at its full
  length against the origin's quota, so one boot, which writes a few MiB, cost
  539 MiB in Chromium and 275 MiB in Firefox (`navigator.storage.estimate()`,
  with the cache and the overlay each holding a unit near the end of a 256 MiB
  image). The layout is now dense (see "The cache" above): a boot costs about
  4 to 7 MiB in each engine, and a test holds it under 48 MiB. A map written by
  the old layout is read as damaged and discarded, so the page says "damaged"
  once and starts from the base image.
- **`goto` before the page's module has run.** WebKit fires `load` before
  `main.ts`, which awaits at its top level, has made the terminal. The tests
  wait for it.

The tests boot from the initramfs (against two dev servers, one isolated and
one not, and once more with `Atomics.waitAsync` removed) and from the root disk
(a cold boot; a file that survives a reload; a warm boot with no chunk
requests; Reset; a corrupted chunk; a second tab; a damaged overlay map; a
stalled fetch; what storage costs). They need the chunked disk
(`scripts/chunk-rootfs.sh`). Each test gets a fresh browser context, so its
OPFS is its own. Playwright's browsers are installed with
`npx playwright install` (add `--with-deps` on a fresh Linux machine):

```sh
cd web
npx tsc --noEmit                                  # type-check
npx playwright install chromium firefox webkit    # once
npx playwright test                               # all six projects
npx playwright test --project=firefox-isolated    # one
```

#### Speed

`npm run bench` (in `web/`, after `npm run build`) boots Alpine from the root
disk in each engine, runs a fixed shell workload, `scripts/bench-workload.sh`
(a counting loop and a SHA-256 of 512 KiB, about 277 million instructions,
which prints a checksum so a run that did not do the work is not recorded),
three times, and records:

- the boot time to the prompt, cold (an empty OPFS: every chunk fetched) and
  warm (after a clean shutdown and a reload: nothing fetched);
- "running" MIPS: instructions retired per second spent inside the
  interpreter, which leaves out the time the guest sleeps, over the boot and
  over the workload (the median of three runs).

The same boot and workload run natively with
`RVPOD_BENCH=1 RVPOD_BENCH_OUT=web/bench-results cargo test --release -p rvpod-machine --test bench -- --nocapture`.
`node bench/report.mjs` joins the results into `bench.json` and a table. In CI,
`bench.yml` does all of this on a hosted runner and writes the table to the job
summary and `bench.json` to an artefact. It runs nightly, by hand, and on a
pull request labelled `bench`, not on every push: it is minutes of runner time,
and a hosted runner's speed varies too much for one run to say anything about
a change. It is a record, not a gate: nothing fails for being slow. A
regression threshold, which needs a baseline of several runs, is future work.

First recorded figures (`bench.json` of the run named under the table):

| Engine | Version | Boot cold (s) | Boot warm (s) | Boot MIPS | Workload MIPS |
| --- | --- | ---: | ---: | ---: | ---: |
| chromium | 153.0.8010.12 | 4.6 | 4.4 | 15.7 | 17.2 |
| firefox | 155.0 | 6.1 | 5.3 | 12.9 | 14.6 |
| webkit | 26.6 | 5.2 | 4.7 | 15.2 | 18.3 |
| native | rvpod-machine 0.0.1 | n/a | 2.8 | 22.1 | 23.4 |

2026-11-13, commit `c5869c1` (the `bench` workflow's run on pull request 12), GitHub-hosted `ubuntu-24.04` runner (AMD EPYC 7763, 2 cores, 8 GiB). Native has no network or cache, so its boot is warm. Figures on a hosted runner vary by tens of per cent from run to run.

#### Checking in Safari

Playwright's WebKit is the same engine as Safari's but a different build and
a different platform, so the phase's "Safari" exit criterion needs one
manual check in real Safari on a Mac. It takes about five minutes.

Safari treats `http://127.0.0.1` as a secure context, which OPFS and
`SharedArrayBuffer` need, but not a Linux machine's address. So either run the
dev server on the Mac, or keep it where the guest is built and forward its
port:

```sh
# On the machine with the build (see "Running in the browser" above):
cd web && npm run serve          # http://127.0.0.1:4173/

# On the Mac, if that is another machine (leave this running):
ssh -L 4173:127.0.0.1:4173 USER@BUILD-HOST
```

To serve from the Mac itself, copy `target/linux/Image`, `target/web/rootfs/`,
`web/dist/`, `web/index.html` and `web/serve.mjs` there, keeping the layout of
`web/`, and run `node serve.mjs --assets DIR --disk DIR` with Node 22. Then, in
a normal Safari window (not a Private one, which refuses OPFS: the page says so):

1. Open `http://127.0.0.1:4173/`. The header should show `State: running` and
   `Console: shared-memory rings`; an `rvpod# ` prompt should appear in about
   5 s. If it says `postMessage (not cross-origin isolated)`, the headers did
   not arrive (check that nothing sits between Safari and the server).
2. Type `cat /etc/alpine-release` (3.24.x) and `uname -m` (`riscv64`).
3. Persistence: `echo kept > /root/persist.txt; sync`, wait a second, reload
   (Cmd-R). The prompt returns, with no chunks fetched
   (`0 fetched this session`), and `cat /root/persist.txt` prints `kept`.
4. Reset: click "Reset (deletes changes)". The notice says the disk started
   from the clean base image, and `cat /root/persist.txt` reports that the file
   does not exist.
5. Open the page in a second tab: it should say the disk is open in another
   tab, and the first tab should carry on.
6. In Safari's Develop menu, Show Web Inspector, the Console should show no
   errors, and Storage should show the page's file system use of a few MiB
   (not 256 MiB).

7. Note what the start-up probe chose: in the Web Inspector console run
   `document.body.dataset.timedWaits`. Playwright's WebKit gives `fallback`; if
   Safari gives `waitasync`, say so, since it means Safari's timed waits keep
   time and the fallback is not needed there.

Note the Safari version, the macOS version and anything that differs from the
above. The tests in CI cover the same things in WebKit on Linux, so a
difference points at Safari or macOS, and is worth a note in the issue tracker.

### Containers in the browser

Phase 7c-2 runs the Python image in the page. The image's disk (see "Images")
is cut into chunks like the root disk (`scripts/build-image-web.sh`, into
`target/web/images/python/`) and attached as a second, read-only, chunked disk,
`/dev/vdb`, with its own manifest, fetched and verified the same way. It has no
OPFS overlay: nothing writes to it, and the container's own writes go to an
overlay in the guest's RAM. The machine's layout, which a snapshot must match,
includes that disk: its size, its read-only flag and its manifest id.

The page offers "Alpine shell" or "Python 3 (container)", remembered in
`localStorage`. The terminal is wired to the agent's pty session (input, output,
resize, with the protocol's 64 KiB credit windows honoured); the serial console
is a second pane behind a toggle. When the container exits, "Run again" starts
it again.

The same thing from TypeScript:

```ts
const vm = new RvpodVm({ ..., images: { python: { manifestUrl: "/image/manifest.json",
  snapshot: { descriptorUrl: "/image/snapshot/snapshot.json" } } } });
await vm.start({ image: "python" });
const session = await vm.runContainer({ image: "python", args: ["python3", "-c", "print(6*7)"],
  env: { PYTHONUNBUFFERED: "1" } });          // entrypoint?, rows? and cols? too
session.attach(terminal);                      // or: onData(cb), write(text), resize(rows, cols)
const code = await session.exited;             // session.kill() asks the container to stop
```

`runContainer` takes `{ image, args?, entrypoint?, env?, rows?, cols? }` and
returns a `ContainerSession` (`write`, `resize`, `onData`, `onExit`, `attach`,
`kill`, and the promises `started` and `exited`). One container runs at a time;
an image the machine was not started with, or a second container, is refused
with the reason.

**Snapshots.** `build-image-web.sh` also takes a snapshot of the machine with
the image disk attached, the container started and Python waiting at `>>> `;
its descriptor carries the container's name, bundle, session and screen. The
page restores it, adopts the session and replays the screen, so the REPL is
there without the kernel's boot, the image's start or any chunk of the image
disk (the interpreter's pages are in the snapshot). A command or environment
other than the image's own stops the adopted container and starts the one asked
for. When no snapshot matches the layout, the page boots cold.

| Time to `>>> ` (CI-class host, chromium) | |
|---|---|
| from the snapshot | about 0.8 s |
| cold (boot, bundle the image, start Python) | about 110 to 120 s |

**Which Python.** The images the browser runs are pinned in `guest/images.lock`
(name, tag, the tag's index digest and the `linux/riscv64` manifest digest), as
the Alpine packages are in `guest/alpine.lock`. CI, the deploy and the nightly
run all build from the pinned manifest (`scripts/build-image.sh lock:python`, which
is `python@sha256:...`), so a tag that moves between CI and the deploy cannot
ship an image that nothing tested. `bash scripts/image-lock.sh --update python`
pins what the tag names now (two commits of the lock are two images, and CI builds
and tests the new one); `--check` says whether the tag has moved, which is what
the nightly run asks, and answers with an `image-drift` issue, not a failure.
The disk's cache key includes the lock.

**Starting a container on a restored machine.** The first `runContainer` on a
machine restored from the snapshot, with a command or environment of its own,
replaces the REPL the snapshot holds: it kills that container, and makes the
bundle again (`rvpod-image-bundle` deletes what is left of the old container
with `crun delete -f`, and waits for the old mounts to be free instead of
failing on the first busy `umount`). `tests/container.spec.ts` does this first,
with no `exit()` typed, and then runs the image's own command on the same
machine again. A `kill()` while the old container is still being cleared away
ends the run (status 137) instead of starting the new one.

**The agent's channel.** A request that finds the agent's channel full is not a
failure of the container: the guest is only slow to read. The worker keeps the
input, the acknowledgements, the terminal's size and the kill that did not fit
and sends them after the next slice of the guest. The Rust side sends a request
whole or not at all (`Vm::agent_send` checks the room first), so sending it
again cannot corrupt the stream. What the agent says while no container has been
asked for yet (a restored machine's REPL, before the page's `runContainer`) is
kept for it, so its output is acknowledged and not lost. `runContainer` refuses
what the guest could not take: a NUL in an argument, `entrypoint` with no
`args`, a size outside 1 to 65535.

The cold start is about 750 million guest instructions of Python's start-up on
top of the Alpine boot, which is why the snapshot is the way in. `web/tests/
container.spec.ts` checks both in all three engines, and
`web/deploy-tests/deployed.spec.ts` against the live site, with both times in
its table. Deploys build the image disk (cached by the image's digest) and its
snapshot, and publish them as content-addressed blobs under `images/python/`
in the release, so an unchanged image is not uploaded again.

### Deploying

The page is published at <https://rvpod.agilearn.co.uk>: a Cloudflare Worker
(`deploy/worker/`) in front of a private R2 bucket, `rvpod`. CI builds and
publishes it after every successful CI run on `main` (`.github/workflows/deploy.yml`) and then
measures it. The target is **an interactive shell within 2 s of page load with
a warm cache**; the smoke test records the figure in the job summary of every
deploy, against the real site, and does not gate on it (a hosted runner's speed
varies too much; it fails only if a warm restore takes over 15 s, which is a
hang or a fall back to a cold boot).

**Why a Worker.** The page runs the machine on shared memory, which needs it to
be cross-origin isolated: `Cross-Origin-Opener-Policy: same-origin` and
`Cross-Origin-Embedder-Policy: require-corp` on the page, and
`Cross-Origin-Resource-Policy` on everything it loads. R2's public access
cannot add headers. So one Worker serves the page and every file under it,
from one origin, with those headers (and `nosniff`) on every response, errors
and 304s included, `same-origin` being enough for the resource policy.

Every response also carries a `Content-Security-Policy` that allows what the
page needs and nothing more: `default-src 'self'; script-src 'self'
'wasm-unsafe-eval'; worker-src 'self'; connect-src 'self'; style-src 'self'
'unsafe-inline'; img-src 'self' data:; object-src 'none'; base-uri 'none';
form-action 'none'; frame-ancestors 'none'`. That is the bundle and its module
worker (a worker takes the policy of its own script's response, hence on every
response), the wasm module (`'wasm-unsafe-eval'`, not `'unsafe-eval'`), `fetch`
from the same origin only, and inline styles (the page's own, and xterm.js's).
`frame-ancestors 'none'` stops another site embedding the page, which the
opener policy does not. Both the local boot and the post-deploy smoke test
fail on any `securitypolicyviolation` event or "Refused to ..." console message,
so a directive that is missing shows up as a failed build, not a blank page.

**Layout.** Nothing in R2 is ever overwritten with different content.

```
blobs/<sha-256>        every file, named by the SHA-256 of its bytes: the
                       disk's chunks, the kernel, the snapshot, the wasm
                       module, the bundle, the page
releases/<id>.json     one small file per release: path -> blob, type, size
```

A release is everything one build publishes. Its id is the first 16 hex digits
of a hash of its files' names and hashes (and the page's template), so the same
inputs are the same release and a different kernel, snapshot, bundle or disk is
a different one. The page is rendered at build time with its release's paths
baked in (`<meta name="rvpod-base" content="/r/<id>/">`, which is how a
deployed page learns where its assets are: see "What the address may say"), so
the page needs no mutable pointer in R2 to find them.

| Request | Answer | Cache-Control |
| --- | --- | --- |
| `/` | the current release's page | `no-cache, no-transform`, with an ETag: a visit revalidates it (a 304) and sees a new release at once; `no-transform` keeps Cloudflare's edge from rewriting the HTML (its Web Analytics beacon would otherwise be injected, which the CSP blocks and which drops the ETag) |
| `/r/<id>/dist/*`, `Image`, `rootfs/manifest.json`, `snapshot/*` | the blob that release's file names | `public, max-age=31536000, immutable` |
| `/r/<id>/rootfs/chunks/<sha-256>` | blob `<sha-256>`, under any release that exists | the same |
| a missing file or release under `/r/` | 404 | `public, max-age=10` |
| anything else | 404 (405 for anything but `GET` and `HEAD`) | `no-store` |

Every blob's ETag is its hash, so `If-None-Match` is answered without reading
it. `HEAD` and single `Range` requests work (the page uses `HEAD` for the disk's
manifest and no ranges, but they cost little and a CDN or a curl may want them).
Every path under `/r/` first needs its release to exist. A release is read from
R2 once per isolate and then remembered; a release that is not there is
remembered for ten seconds, and so is a blob that is not there (a bounded map
of 1000), so a client asking for invented ids or hashes costs an isolate a read
every ten seconds each, not a read a request. This is a per-isolate bound and
not `caches.default`: it needs no second code path that cannot be tested here,
and a client that spreads its requests across many isolates is the case for the
rate-limiting rule below.
The "current release" is the Worker's `RELEASE_ID` variable, set by `wrangler
deploy --var`: switching it is the last, atomic step of a deploy, and
`wrangler rollback` (or deploying an older build's id) undoes it. Old releases
and blobs stay in R2, so a visitor whose page predates a deploy still finds
every chunk and file it asks for. Chunks are the same for every release that
shares them, so a deploy that changes only the page or the bundle uploads those files (a few hundred kilobytes) and nothing else.
The initramfs is not published: a deployed page ignores `?boot=initramfs`.

**What CI does** (`deploy.yml`):

1. `build` (no secrets; also on a pull request that touches what is deployed;
   after the `gate` job described below): the guest from the same cache key as `ci.yml`, then `chunk-rootfs.sh`,
   `build-web.sh`, `build-snapshot.sh`, the minified bundle, and `node
   deploy/stage.mjs`, which hashes everything, checks that each chunk is what
   its name says and that the snapshot is what its descriptor says, and writes
   the plan (`target/deploy/plan.json`). It then type-checks and tests the Worker
   and the upload script, and runs `wrangler deploy --dry-run` with the new
   release id. Then it **boots the staged release**: `deploy/check-local.sh`
   seeds a local R2 from the plan, serves the Worker with `wrangler dev` and runs
   the same smoke test (below) against it in Chromium, so a snapshot the wasm
   cannot restore, a wrong content type, a missing object or a policy violation
   fails the build and not the live site. `publish` needs this job, so a release
   that does not boot is never uploaded. On a pull request that is the end:
   nothing is published.
2. `publish` (`main` only; the only job with the `production` environment, so
   the only one that sees the token; one at a time, never cancelled, a newer run
   queues behind it): it first checks that the commit is still the tip of `main`;
then `node deploy/upload.mjs` checks the plan (below), lists the bucket's `blobs/` prefix
   with the Cloudflare API (one request per page of 1000 keys, so one or two for
   the whole disk) and `PUT`s only the objects that are missing, the release's
   file last, then `wrangler deploy --var RELEASE_ID:<id>` switches the Worker
   over. Nothing is downloaded. If listing fails or is not understood, the script
   says so and checks the objects one at a time (a `HEAD` each, or a `GET` whose
   body is dropped). If an upload fails the Worker is not deployed; what did
   arrive is harmless and is skipped next time. It asks again whether the commit
   is still the tip of `main` immediately before `wrangler deploy`.
   If `main` has moved on, the remaining steps are skipped, with a line in the job
   summary, and the run does not fail. `upload.mjs` does not trust the plan: it comes
   from the build job, which has no secrets. It refuses a file that resolves
   outside the staging directory (by name or through a link), hashes every file
   and requires it to be what its `blobs/<sha-256>` key says (and again as it is
   read to be sent), and checks the release file against the plan: every path maps
   to a blob in the plan with the same type and size, the files a release needs are
   there, the page names this release, and every chunk the disk's manifest names is
   in the plan. Any mismatch stops the run before a `PUT`.
3. `smoke` (no secrets; only if `publish` switched the release): waits until the site serves the new release, then runs
   `npm run test:deployed` in Chromium: the headers, `crossOriginIsolated`, a
   first visit in a fresh browser context that reaches a prompt and runs
   `uname -m`, and a second load in another context after a first one, which must
   restore from the snapshot in OPFS. The warm load's time to prompt, and what it
   was made of, go to the job summary. It also fails on any Content-Security-Policy
   violation, and requires the first visit to restore from the snapshot too (a
   snapshot the wasm could not restore would otherwise only show as a slower
   start).
4. `rollback` (the `production` environment, because it needs the token; only if
   `smoke` failed): rolls the Worker back with `wrangler rollback <version>` to
   the deployment before this run's, which is the previous release (a version
   carries its `RELEASE_ID`), but only if the newest deployment is still the
   version this run made: it never undoes a newer deploy. The first deployment
   ever has nothing to go back to, and the job says so. The workflow stays red,
   because the smoke test failed. `rollback.mjs` reads the deployments with
   `wrangler deployments list --json` (oldest first).

**Why deploys wait for CI.** The workflow runs on `workflow_run` of "CI"
completing on `main`, not on the push, so a commit that fails its tests is never
published. It builds the commit CI ran on (`head_sha`, so the guest cache key and
every build step see the same tree CI saw), and a first `gate` job skips the run
if CI failed or if `main` has moved on since: the newer commit's own CI run will
deploy it. The tip is checked again at the start of `publish` and immediately
before the Worker is switched, because the build can take tens of minutes and
`publish` jobs queue in arrival order, not commit order; what is left is the
few seconds between the last check and the switch taking effect. The cost is that a
deploy starts only after CI finishes (a few minutes later than a push would),
and that the guest cache is nearly always warm from CI's own `linux` job. A
second merge while a deploy is running queues behind it. "Run workflow" on
`main` deploys by hand without waiting for CI. The workflow only starts from
`workflow_run` once it exists on `main`, so the first deploy after it is merged
is the one after the next CI run on `main`, or a manual run. Its smoke test is
expected to fail until the custom domain is attached (below).

**One-off Cloudflare setup.**

1. The R2 bucket `rvpod` (private; no public access, no custom domain on the bucket).
2. The GitHub environment `production`, limited to `main`, with the secret
   `CLOUDFLARE_API_TOKEN` (Workers R2 Storage Edit, Workers Scripts Edit,
   Workers Routes Edit on the zone) and `CLOUDFLARE_ACCOUNT_ID`, as a
   variable or a secret (the workflow reads either; a variable keeps it
   readable in the logs).
3. After the first deploy has created the Worker: **attach the domain by hand**.
   Cloudflare dashboard, Workers & Pages, `rvpod`, Settings, Domains & Routes,
   Add, Custom domain, `rvpod.agilearn.co.uk`. This is manual because a Custom
   Domain also creates a DNS record and a certificate, which the deploy token has
   no right to do, so `wrangler.jsonc` has no `routes`, and a deploy leaves a domain
   attached in the dashboard alone: in wrangler 4.155.0, `triggersDeploy` calls the
   Custom Domains API only when the config lists a `custom_domain` route
   (`customDomainsOnly.length > 0`), and publishes routes only when there are some. Until it is attached, the Worker has no address
   (`workers_dev` is off), so the first run's smoke test fails; run the workflow
   again after attaching it (Actions, Deploy, Run workflow).
4. Optionally, the variable `RVPOD_URL`, to smoke-test another address.

**Deploying by hand.** With `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID` set:

```sh
bash scripts/chunk-rootfs.sh && bash scripts/build-web.sh && bash scripts/build-snapshot.sh
(cd web && npm ci && npm run build -- --minify)
node deploy/stage.mjs                       # target/deploy/: the plan, the page, the release file
node deploy/upload.mjs --dry-run            # what R2 lacks
node deploy/upload.mjs                      # upload it
cd deploy/worker && npm ci
npx wrangler deploy --var "RELEASE_ID:$(node -p "require('../../target/deploy/plan.json').releaseId")"
cd ../../web && RVPOD_URL=https://rvpod.agilearn.co.uk npm run test:deployed
```

**Trying the Worker on this machine.** `wrangler dev` runs it with a local R2:

```sh
node deploy/stage.mjs
cd deploy/worker && npm ci
node scripts/seed-local.mjs                 # the plan's objects into .wrangler/state/
npx wrangler dev --port 8787 --persist-to .wrangler/state \
  --var "RELEASE_ID:$(node -p "require('../../target/deploy/plan.json').releaseId")"
cd ../../web && RVPOD_URL=http://127.0.0.1:8787 npm run test:deployed
```

`bash deploy/check-local.sh` does all of that and tears it down (it is what CI runs
before publishing; it needs Chromium for Playwright in `web/`).

`npm test` in `deploy/worker` runs the Worker's request handling against a fake
bucket, and the stage and upload scripts against a fake checkout and a fake R2
API (no Cloudflare needed).

**Caching, in short.** A visitor's browser keeps the bundle, kernel, chunks and
snapshot for a year, by URL, and revalidates only the page. Because a URL names
a release and a release names its bytes, nothing can be stale, and a deploy
reaches a returning visitor with one conditional request for the page. The
snapshot and chunks are also kept in OPFS (see "Restoring in the browser"),
keyed by their hashes, so a new release that changes only the page or the
bundle fetches no disk or snapshot at all. The snapshot is rebuilt, and so
fetched again, when the state-defining crates change (`STATE_IDENTITY`: see
"Snapshots").

**Known limits.** Old releases and blobs are never deleted: a clean-up job that
lists `releases/`, keeps the last few and deletes blobs that none of them name
(after a grace period longer than a visit) is future work. Responses are not
cached at Cloudflare's edge (`caches.default`): each first fetch is a Worker
invocation and an R2 read. An edge cache would save R2 operations and some
latency on first visits and is a small addition if it is wanted (see "Layout"
above for what bounds the cost of invented ids and hashes meanwhile).

**Optional hardening: a rate-limiting rule.** Nothing here is secret, but every
request to `/r/*` is a Worker invocation and may be an R2 read. In the dashboard
(the `agilearn.co.uk` zone, Security, WAF, Rate limiting rules) a rule on URI
path starting `/r/` (for example, 300 requests per 10 seconds per IP, action
Block or Managed Challenge) caps what one client can spend, including over many
isolates, which the Worker's own bounds cannot. A page load makes a dozen
requests and a cold boot about 20 more, so a limit of that order does not touch
a visitor.

**The relay (`/relay`).** The same Worker carries the guest's network (see
"Networking"): `POST /relay/token` gives a same-origin page a token, and
`GET /relay` upgrades to a WebSocket that is one `Session` (`src/relay.ts`) per
guest, opening each TCP connection with Cloudflare's `connect()` (plain TCP:
TLS runs in the guest).

- **One-off:** create a secret `RELAY_TOKEN_KEY` on the GitHub `production`
  environment (any long random string, for example `openssl rand -base64 48`).
  `deploy.yml` passes it to `wrangler secret put` on every deploy, on standard
  input. By hand: `npx wrangler secret put RELAY_TOKEN_KEY`. Until it is set,
  both routes answer 503 and the page runs without networking. Changing it
  invalidates tokens already issued (they last an hour).
- **Tokens:** `{v, exp, ip}` signed with HMAC-SHA256, the address held only as
  a keyed hash; presented in `Sec-WebSocket-Protocol` next to `rvpod.relay.1`.
  The upgrade also needs `Origin` to be the site's own, and the token to have
  been issued to the same address. A token is not a login (the page is
  public): it ties a connection to an address and an hour. The allow-list and
  the limits are what stop the relay being an open proxy.
- **Allow-list:** `src/allowlist.ts`, a copy of
  `crates/rvpod-relay-protocol/allowlist.txt` that a test compares rule for
  rule. By name and port; no address in any notation.
- **Limits (per session):** 16 streams at once, 512 in all, 1 GiB both ways,
  120 s of silence, one hour, 10 s to connect, and credit flow control
  (64 KiB a stream a direction). Stream numbers must increase.
- **CSP:** `connect-src` names the site's own `wss://` origin as well as
  `'self'`, for Safari.
- **Per-address rate limit:** not configured. The Worker uses a rate-limiting
  binding named `RELAY_LIMITER` on the token and upgrade routes if there is
  one; add `"ratelimits": [{"name": "RELAY_LIMITER", "namespace_id": "<a number
  unique in the account>", "simple": {"limit": 10, "period": 60}}]` to
  `wrangler.jsonc` to turn it on. Without it, one address can open as many
  sessions as it likes, each within the limits above (the "rate-limiting rule"
  above, on `/relay*`, does the same job in the dashboard).
- `connect()` cannot reach private or Cloudflare-proxied addresses, which is
  a second guard under the name check, not one this code relies on.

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
