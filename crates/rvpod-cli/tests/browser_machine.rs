//! The browser's machine (`rvpod-web`'s `Vm`) against the snapshot builder.
//!
//! A snapshot is only valid for the machine it was taken from, so the
//! browser must attach the same devices in the same slots as the builder
//! does. The first test compares the two layouts and needs no guest. The
//! second builds a snapshot with the builder, restores it into the browser's
//! machine over in-memory stores, reseeds it, and types into its shell: what
//! the page does, without a browser. It needs the guest in `target/linux/`
//! (see `snapshot.rs`) and skips without it unless `RVPOD_REQUIRE_LINUX` is
//! set. Run with `--release`.
//!
//! Not built for WASI. The tests cut a disk image into chunk files under
//! `std::env::temp_dir()`, and a WASI sandbox has no temporary directory (the
//! CI job runs the workspace's tests under Wasmtime with none preopened), so
//! the first test panicked there. What the tests check is the layout of the
//! native builder against the browser's machine, which is the same code under
//! either target; the native test run keeps all of it, and the wasm32 build of
//! `rvpod-web` is checked by clippy and by the browser tests.

#![cfg(not(target_os = "wasi"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rvpod_cli::host::OsEntropy;
use rvpod_cli::snapshot::{self, Board, Build, DiskSource, DiskSpec};
use rvpod_devices::virtio::Entropy;
use rvpod_snapshot::{Phase, RamCheck};
use rvpod_storage::manifest::to_hex;
use rvpod_storage::{
    ChunkedDisk, DiskFiles, Manifest, MemoryStore, OverlayDisk, Start, chunk_image,
};
use rvpod_web::overlay_state::OverlayState;
use rvpod_web::{AgentEvent, Status, Vm, WhichDisk};

const CMDLINE: &str = "console=ttyS0 earlycon=sbi root=/dev/vda rw init=/sbin/rvpod-init";
const RAM_MIB: u32 = 256;

/// Cuts `image` into chunks under a fresh directory, as `rvpod chunk-image`.
fn chunk_dir(image: &[u8], tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rvpod-browser-{tag}-{}", std::process::id()));
    let chunks = dir.join("chunks");
    fs::create_dir_all(&chunks).unwrap();
    let made = chunk_image(image, image.len() as u64, 256, |digest, bytes| {
        fs::write(chunks.join(to_hex(digest)), bytes)
    })
    .unwrap();
    fs::write(dir.join("manifest.json"), made.manifest.to_json()).unwrap();
    dir
}

/// The browser's image disk: a chunk cache over memory, and no overlay worth keeping.
fn browser_image_disk(dir: &Path) -> ChunkedDisk {
    let manifest = Manifest::parse(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    ChunkedDisk::open(
        manifest,
        DiskFiles {
            cache_data: Box::new(MemoryStore::new()),
            cache_map: Box::new(MemoryStore::new()),
            overlay_data: Box::new(MemoryStore::new()),
            overlay_map: Box::new(MemoryStore::new()),
        },
    )
    .unwrap()
    .0
}

/// The browser's disk, over memory instead of OPFS.
fn browser_disk(dir: &Path) -> (ChunkedDisk, MemoryStore) {
    let manifest = Manifest::parse(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let (disk, opened) = ChunkedDisk::open(
        manifest,
        DiskFiles {
            cache_data: Box::new(MemoryStore::new()),
            cache_map: Box::new(MemoryStore::new()),
            overlay_data: Box::new(MemoryStore::new()),
            overlay_map: Box::new(MemoryStore::new()),
        },
    )
    .unwrap();
    assert_eq!(opened.overlay, Start::Created);
    (disk, MemoryStore::new())
}

struct Entropy64;
impl Entropy for Entropy64 {
    fn fill(&mut self, buf: &mut [u8]) -> bool {
        buf.fill(7);
        true
    }
}

#[test]
fn the_browsers_machine_has_the_builders_layout() {
    // A small image is enough: the layout holds the disk's size, read-only
    // flag and serial, and the slots, not its contents.
    let image = vec![0x5au8; 1 << 20];
    let dir = chunk_dir(&image, "layout");
    let spec = DiskSpec {
        source: DiskSource::Chunked(dir.to_string_lossy().into_owned()),
        read_only: false,
    };
    let board = Board::new(RAM_MIB as usize, &[spec]).unwrap();
    let builder = board.machine.save_state().unwrap().layout;

    let mut vm = Vm::new(RAM_MIB, Some(Box::new(Entropy64))).unwrap();
    let (disk, marker) = browser_disk(&dir);
    vm.attach_disk(disk, Box::new(marker)).unwrap();
    let browser = vm.layout().unwrap();
    assert_eq!(
        browser, builder,
        "the browser's machine is not the builder's"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// The same with an image disk: the second virtio-blk, read-only, before the
/// rng and the agent's channel.
#[test]
fn the_browsers_machine_with_an_image_disk_has_the_builders_layout() {
    let root = chunk_dir(&vec![0x5au8; 1 << 20], "layout-root");
    let image = chunk_dir(&vec![0x3cu8; 2 << 20], "layout-image");
    let spec = |dir: &Path, read_only| DiskSpec {
        source: DiskSource::Chunked(dir.to_string_lossy().into_owned()),
        read_only,
    };
    let board = Board::new(RAM_MIB as usize, &[spec(&root, false), spec(&image, true)]).unwrap();
    let builder = board.machine.save_state().unwrap().layout;

    let mut vm = Vm::new(RAM_MIB, Some(Box::new(Entropy64))).unwrap();
    let (disk, marker) = browser_disk(&root);
    vm.attach_disk(disk, Box::new(marker)).unwrap();
    vm.attach_image_disk(browser_image_disk(&image)).unwrap();
    assert_eq!(
        vm.layout().unwrap(),
        builder,
        "the browser's machine with an image disk is not the builder's"
    );
    // It cannot be attached late, twice, or without a root disk.
    assert!(vm.attach_image_disk(browser_image_disk(&image)).is_err());
    let mut bare = Vm::new(RAM_MIB, Some(Box::new(Entropy64))).unwrap();
    assert!(bare.attach_image_disk(browser_image_disk(&image)).is_err());
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&image);
}

fn guest_dir() -> PathBuf {
    std::env::var_os("RVPOD_LINUX_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/linux"),
        PathBuf::from,
    )
}

/// Runs the machine as the worker does: slices, serving chunks from `dir`,
/// moving the clock through waits, until `done` says so (or `budget` slices).
fn run_until(vm: &mut Vm, dir: &Path, budget: u32, done: impl FnMut(&mut Vm) -> bool) {
    run_until_with(vm, &[dir], budget, done);
}

/// [`run_until`] with the root disk's chunks in `dirs[0]` and the image
/// disk's, if it has one, in `dirs[1]`.
fn run_until_with(vm: &mut Vm, dirs: &[&Path], budget: u32, mut done: impl FnMut(&mut Vm) -> bool) {
    for _ in 0..budget {
        let status = vm.run(500_000);
        for (dir, which) in dirs.iter().zip([WhichDisk::Root, WhichDisk::Image]) {
            for index in vm.take_wanted_chunks(which) {
                let name = vm.chunk_name(which, index).expect("a data chunk");
                vm.supply_chunk(
                    which,
                    index,
                    &fs::read(dir.join("chunks").join(name)).unwrap(),
                )
                .unwrap();
            }
        }
        match status {
            Status::Waiting => vm.advance_time(vm.wait_ticks()),
            Status::Slice | Status::Idle => {}
            other => panic!("the guest stopped: {other:?} {}", vm.error()),
        }
        if done(vm) {
            return;
        }
    }
    panic!("the condition was not met in {budget} slices");
}

#[test]
fn a_snapshot_from_the_builder_restores_in_the_browsers_machine() {
    let (kernel, rootfs) = (guest_dir().join("Image"), guest_dir().join("rootfs.ext4"));
    if !(kernel.exists() && rootfs.exists()) {
        assert!(
            std::env::var_os("RVPOD_REQUIRE_LINUX").is_none(),
            "RVPOD_REQUIRE_LINUX is set but the guest is not in {}",
            guest_dir().display()
        );
        eprintln!("skipping: the guest is not in {}", guest_dir().display());
        return;
    }
    let dir = chunk_dir(&fs::read(&rootfs).unwrap(), "restore");
    let spec = DiskSpec {
        source: DiskSource::Chunked(dir.to_string_lossy().into_owned()),
        read_only: false,
    };
    // As `scripts/build-snapshot.sh` builds it, down to waiting for the prompt.
    let mut console = Vec::new();
    let built = snapshot::build(
        &Build {
            kernel: &fs::read(&kernel).unwrap(),
            initrd: None,
            cmdline: CMDLINE,
            ram_mib: RAM_MIB as usize,
            disks: &[spec],
            sync: true,
            wait_for: Some("rvpod# "),
            container: None,
            limits_wall: Duration::from_mins(5),
            max_steps: 2_000_000_000,
        },
        &*snapshot::compressor(3),
        &mut |bytes| console.extend_from_slice(bytes),
    )
    .expect("the snapshot builds");
    assert!(
        String::from_utf8_lossy(&console).contains("rvpod# "),
        "the snapshot was taken before the prompt: {:?}",
        String::from_utf8_lossy(&console[console.len().saturating_sub(80)..])
    );

    // The descriptor the page reads.
    let json = snapshot::descriptor("snapshot.bin", &built.bytes).unwrap();
    let identity = rvpod_snapshot::STATE_IDENTITY;
    assert!(
        json.contains(&format!("\"identity\": \"{identity}\"")),
        "{json}"
    );
    assert!(json.contains(&format!("\"bytes\": {}", built.bytes.len())));
    assert!(json.contains(&to_hex(&rvpod_storage::manifest::sha256(&built.bytes))));
    assert!(json.contains(&format!("\"ramMiB\": {RAM_MIB}")));

    let mut vm = Vm::new(RAM_MIB, Some(Box::new(OsEntropy::open().unwrap()))).unwrap();
    let (disk, marker) = browser_disk(&dir);
    let manifest_id = to_hex(&disk.base_id());
    vm.attach_disk(disk, Box::new(marker)).unwrap();
    assert_eq!(vm.overlay_state(), Some(OverlayState::Empty));
    assert!(
        json.contains(&format!("\"id\": \"{manifest_id}\"")),
        "{json}"
    );

    // Every way of checking RAM restores, in the order the page reports.
    let mut phases = Vec::new();
    vm.restore(&built.bytes, RamCheck::Retain(32 << 20), false, &mut |p| {
        phases.push(p);
    })
    .expect("the browser's machine restores the builder's snapshot");
    assert_eq!(phases.len(), 5);
    assert_eq!(phases[4], Phase::RamWritten);
    assert_eq!(vm.overlay_state(), Some(OverlayState::Imported));

    // The reseed, then what the page does after it: a nudge for the prompt,
    // and a command whose answer shows the guest is alive and is riscv64.
    vm.begin_reseed(&[0x42; 64]).unwrap();
    let mut reseeded = None;
    run_until(&mut vm, &dir, 400, |vm| {
        if let AgentEvent::Reseeded {
            credited,
            reseeded: r,
        } = vm.poll_agent()
        {
            reseeded = Some((credited, r));
        }
        reseeded.is_some()
    });
    assert_eq!(reseeded, Some((true, true)));
    vm.console_input(b"\r");
    let mut shown = Vec::new();
    run_until(&mut vm, &dir, 400, |vm| {
        shown.extend(vm.take_output());
        String::from_utf8_lossy(&shown).contains("\r\nrvpod# ")
    });
    vm.console_input(b"uname -m; echo r-$((6*7))\r");
    run_until(&mut vm, &dir, 400, |vm| {
        shown.extend(vm.take_output());
        String::from_utf8_lossy(&shown).contains("\nr-42\r\n")
    });
    assert!(String::from_utf8_lossy(&shown).contains("riscv64"));
    // The guest's clock has run on from where the snapshot's stopped.
    assert!(vm.time() > built.guest_ticks);
    let _ = fs::remove_dir_all(&dir);
}

/// What the page does for a Python snapshot, without a browser: the builder
/// makes the image's bundle and starts `python3` (the image's own command) on
/// a terminal, runs on to its `>>> ` and snapshots that; the browser's machine
/// (the root disk and the image disk, both chunked) restores it, is reseeded,
/// and the container is adopted: resized, typed into, and answers `42`.
/// Needs the guest and the precompiled image disk (`scripts/build-image.sh`).
#[test]
fn a_running_repl_in_a_snapshot_is_adopted_in_the_browsers_machine() {
    use rvpod_agent_protocol::Request;
    let (kernel, rootfs) = (guest_dir().join("Image"), guest_dir().join("rootfs.ext4"));
    let image_file =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/images/python-3-alpine.ext4");
    if !(kernel.exists() && rootfs.exists() && image_file.exists()) {
        assert!(
            std::env::var_os("RVPOD_REQUIRE_LINUX").is_none(),
            "RVPOD_REQUIRE_LINUX is set but the guest or the image disk is missing"
        );
        eprintln!("skipping: the guest or target/images/python-3-alpine.ext4 is missing");
        return;
    }
    let root = chunk_dir(&fs::read(&rootfs).unwrap(), "repl-root");
    let image = chunk_dir(&fs::read(&image_file).unwrap(), "repl-image");
    let spec = |dir: &Path, read_only| DiskSpec {
        source: DiskSource::Chunked(dir.to_string_lossy().into_owned()),
        read_only,
    };
    let built = snapshot::build(
        &Build {
            kernel: &fs::read(&kernel).unwrap(),
            initrd: None,
            cmdline: CMDLINE,
            ram_mib: RAM_MIB as usize,
            disks: &[spec(&root, false), spec(&image, true)],
            sync: true,
            wait_for: Some("rvpod# "),
            container: Some(snapshot::ContainerBuild { wait_for: ">>> " }),
            limits_wall: Duration::from_mins(15),
            max_steps: 4_000_000_000,
        },
        &*snapshot::compressor(3),
        &mut |_| {},
    )
    .expect("the snapshot builds");
    let container = built.container.as_ref().expect("a container was running");
    let screen = String::from_utf8_lossy(&container.screen).into_owned();
    assert!(
        screen.contains("Python 3.") && screen.contains(">>> "),
        "{screen:?}"
    );
    let json = snapshot::descriptor_with("snapshot.bin", &built.bytes, Some(container)).unwrap();
    assert!(json.contains("\"container\""), "{json}");
    assert!(json.contains(&format!("\"session\": {}", container.session)));
    println!(
        "snapshot: {} bytes after {} instructions",
        built.bytes.len(),
        built.instret
    );

    let mut vm = Vm::new(RAM_MIB, Some(Box::new(OsEntropy::open().unwrap()))).unwrap();
    let (disk, marker) = browser_disk(&root);
    vm.attach_disk(disk, Box::new(marker)).unwrap();
    vm.attach_image_disk(browser_image_disk(&image)).unwrap();
    vm.restore(&built.bytes, RamCheck::Skip, false, &mut |_| {})
        .expect("the browser's machine restores a snapshot of the image's machine");
    vm.begin_reseed(&[0x42; 64]).unwrap();
    let mut reseeded = false;
    let dirs = [root.as_path(), image.as_path()];
    run_until_with(&mut vm, &dirs, 400, |vm| {
        reseeded |= matches!(vm.poll_agent(), AgentEvent::Reseeded { .. });
        reseeded
    });

    // The page adopts the session: the terminal's real size, then a line.
    let session = container.session;
    vm.agent_send(&Request::Resize {
        id: 100,
        session,
        rows: 30,
        cols: 100,
    })
    .unwrap();
    vm.agent_send(&Request::Input {
        id: 101,
        session,
        data: b"6*7\n".to_vec(),
    })
    .unwrap();
    let began = vm.instret();
    let mut shown = Vec::new();
    run_until_with(&mut vm, &dirs, 4000, |vm| {
        loop {
            match vm.poll_agent() {
                AgentEvent::None => break,
                AgentEvent::Output { data, .. } => shown.extend(data),
                _ => {}
            }
        }
        // The REPL has the terminal in raw mode, so its lines end in a bare `\n`.
        String::from_utf8_lossy(&shown).contains("42\n")
    });
    println!(
        "adopted REPL: 6*7 = 42 after {} instructions from the restore",
        vm.instret() - began
    );
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&image);
}
