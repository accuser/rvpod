//! Snapshots end to end: the builder's code path, then a restore into a fresh
//! machine, and the `rvpod` binary itself in two separate processes.
//!
//! A snapshot of Alpine booted from its root disk is built (the guest boots
//! to its agent's `Ready`, runs `sync`, and the machine is saved with the
//! blocks it wrote to its disk). A fresh machine is then built, with fresh
//! disk stores, and the snapshot restored into it. The host `Ping`s the
//! agent (a restored guest does not say `Ready` again), runs commands, and
//! writes a file and reads it back.
//!
//! Needs the guest in `target/linux/` (`Image` and `rootfs.ext4`, from
//! `scripts/build-linux.sh` and `scripts/build-rootfs.sh`); skips without
//! it unless `RVPOD_REQUIRE_LINUX` is set. Run with `--release`.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rvpod_agent_protocol::{Request, Response, VERSION};
use rvpod_cli::snapshot::{
    self, Agent, Board, Build, Built, DiskSource, DiskSpec, Limits, Reseeded, RestoreFailure,
    wait_for_agent,
};
use rvpod_snapshot::{Error, Snapshot};
use rvpod_storage::chunk_image;

const CMDLINE: &str = "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init";
const RAM_MIB: usize = 256;

fn guest_dir() -> PathBuf {
    std::env::var_os("RVPOD_LINUX_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/linux"),
        PathBuf::from,
    )
}

/// The guest's kernel and root disk paths, or `None` (and the caller skips)
/// if they are missing and CI has not required them.
fn guest() -> Option<(PathBuf, PathBuf)> {
    let (kernel, rootfs) = (guest_dir().join("Image"), guest_dir().join("rootfs.ext4"));
    if kernel.exists() && rootfs.exists() {
        return Some((kernel, rootfs));
    }
    assert!(
        std::env::var_os("RVPOD_REQUIRE_LINUX").is_none(),
        "RVPOD_REQUIRE_LINUX is set but Image and rootfs.ext4 are not in {}",
        guest_dir().display()
    );
    eprintln!(
        "skipping: Image and rootfs.ext4 are not in {}",
        guest_dir().display()
    );
    None
}

fn image_spec(rootfs: &std::path::Path) -> DiskSpec {
    DiskSpec {
        source: DiskSource::Image(rootfs.to_string_lossy().into_owned()),
        read_only: false,
    }
}

fn limits() -> Limits {
    Limits::new(2_000_000_000, Duration::from_mins(5))
}

/// A snapshot built once and shared by the tests that need one.
fn built() -> Option<&'static (Built, PathBuf, PathBuf)> {
    static BUILT: OnceLock<Option<(Built, PathBuf, PathBuf)>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let (kernel, rootfs) = guest()?;
            let before = snapshot::image_identity(rootfs.to_str().unwrap()).unwrap();
            let compressor = snapshot::compressor(3);
            let built = snapshot::build(
                &Build {
                    kernel: &fs::read(&kernel).unwrap(),
                    initrd: None,
                    cmdline: CMDLINE,
                    ram_mib: RAM_MIB,
                    disks: &[image_spec(&rootfs)],
                    sync: true,
                    wait_for: None,
                    container: None,
                    limits_wall: Duration::from_mins(5),
                    max_steps: 2_000_000_000,
                },
                &*compressor,
                &mut |_| {},
            )
            .expect("the snapshot builds");
            println!(
                "snapshot: {} bytes after {} instructions; booted in {:.2} s, saved in {:.2} s",
                built.bytes.len(),
                built.instret,
                built.boot.as_secs_f64(),
                built.save.as_secs_f64()
            );
            // The builder never writes the image: its identity is unchanged.
            assert_eq!(
                snapshot::image_identity(rootfs.to_str().unwrap()).unwrap(),
                before,
                "the base image was modified"
            );
            Some((built, kernel, rootfs))
        })
        .as_ref()
}

fn run_command(board: &mut Board, agent: &mut Agent, id: u32, argv: &[&str]) -> (i32, String) {
    Agent::send(
        &mut board.machine,
        &Request::Run {
            id,
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            timeout_ms: 0,
        },
    );
    match wait_for_agent(board, agent, limits(), &format!("{argv:?}"), &mut |_| {}).unwrap() {
        Response::Exited {
            id: got,
            status,
            stdout,
            ..
        } => {
            assert_eq!(got, id);
            (status, String::from_utf8_lossy(&stdout).into_owned())
        }
        other => panic!("{argv:?} gave {other:?}"),
    }
}

/// Pings the agent of a freshly restored board, as a host must (the agent
/// does not repeat `Ready`).
fn ping(board: &mut Board, agent: &mut Agent) {
    // The Ready the agent sent before the snapshot was consumed by the
    // builder and is not sent again, so the first message the host sees is
    // the answer to its Ping: if a Ready came first this would fail.
    Agent::send(&mut board.machine, &Request::Ping { id: 7 });
    assert_eq!(
        wait_for_agent(board, agent, limits(), "Pong", &mut |_| {}).unwrap(),
        Response::Pong {
            id: 7,
            version: VERSION
        }
    );
}

#[test]
fn a_restored_alpine_answers_the_agent_and_keeps_what_it_writes() {
    let Some((built, _, rootfs)) = built() else {
        return;
    };
    let specs = [image_spec(rootfs)];

    // Restore into a fresh machine with fresh stores, and time it to the
    // agent's Pong.
    let started = Instant::now();
    let mut board =
        snapshot::restore_unseeded(&built.bytes, None, &specs).expect("the snapshot restores");
    let restored = started.elapsed();
    // Saving the restored machine again gives the same bytes.
    let again = board.save(&*snapshot::compressor(3)).unwrap();
    assert!(
        again == built.bytes,
        "save, restore, save changed the snapshot"
    );

    let mut agent = Agent::default();
    ping(&mut board, &mut agent);
    println!(
        "restore to a live agent: {:.0} ms (restore {:.0} ms)",
        started.elapsed().as_secs_f64() * 1e3,
        restored.as_secs_f64() * 1e3
    );

    assert_eq!(
        run_command(&mut board, &mut agent, 8, &["uname", "-m"]),
        (0, "riscv64\n".to_owned())
    );
    // Write a file and read it back, through the page cache and the disk.
    assert_eq!(
        run_command(
            &mut board,
            &mut agent,
            9,
            &[
                "sh",
                "-c",
                "echo persisted > /root/note && sync && cat /root/note"
            ]
        ),
        (0, "persisted\n".to_owned())
    );
    // The guest sees its disk as the snapshot had it: apk's database is
    // intact (a disk out of step with the page cache would not be).
    let (status, out) = run_command(
        &mut board,
        &mut agent,
        10,
        &["apk", "info", "-e", "python3"],
    );
    assert_eq!((status, out.trim()), (0, "python3"));
    let (status, out) = run_command(
        &mut board,
        &mut agent,
        11,
        &["python3", "-c", "print(6 * 7)"],
    );
    assert_eq!((status, out.trim()), (0, "42"));
}

/// 32 bytes from the guest's `/dev/urandom`, as hex.
fn urandom(board: &mut Board, agent: &mut Agent, id: u32) -> String {
    let (status, out) = run_command(
        board,
        agent,
        id,
        &["sh", "-c", "head -c 32 /dev/urandom | od -An -tx1"],
    );
    assert_eq!(status, 0);
    let hex: String = out.split_whitespace().collect();
    assert_eq!(hex.len(), 64, "{out:?}");
    hex
}

#[test]
fn restored_guests_do_not_share_random_numbers() {
    let Some((built, _, rootfs)) = built() else {
        return;
    };
    let specs = [image_spec(rootfs)];

    // Control: restored with no reseed (nothing but the state saved), two
    // guests draw the very same bytes from /dev/urandom. This is the
    // cloning problem, and it is what makes the next half mean something.
    let drawn = |seed: bool| {
        let started = Instant::now();
        let mut board = if seed {
            snapshot::restore(&built.bytes, None, &specs).unwrap()
        } else {
            snapshot::restore_unseeded(&built.bytes, None, &specs).unwrap()
        };
        println!(
            "restore {} the reseed: {:.0} ms",
            if seed { "with" } else { "without" },
            started.elapsed().as_secs_f64() * 1e3
        );
        let mut agent = Agent::default();
        if seed {
            // The reseed is the first thing said to the guest, and the real
            // kernel took it: credited, and the generator reseeded.
            assert_eq!(
                board.reseeded,
                Some(Reseeded {
                    credited: true,
                    reseeded: true
                })
            );
        }
        ping(&mut board, &mut agent);
        urandom(&mut board, &mut agent, 20)
    };
    let (a, b) = (drawn(false), drawn(false));
    assert_eq!(a, b, "without a reseed, two restores drew different bytes");

    // With the reseed restore does, they differ, from each other and from
    // what an unseeded restore draws.
    let (c, d) = (drawn(true), drawn(true));
    assert_ne!(c, d, "two reseeded restores drew the same bytes");
    assert!(
        c != a && d != a,
        "a reseeded restore drew the unseeded bytes"
    );
}

#[test]
fn a_snapshot_restores_over_a_chunked_copy_of_the_same_image() {
    let Some((built, _, rootfs)) = built() else {
        return;
    };
    // Cut the image into chunks, as `rvpod chunk-image` does.
    let dir = std::env::temp_dir().join(format!("rvpod-snapshot-test-{}", std::process::id()));
    let chunks = dir.join("chunks");
    fs::create_dir_all(&chunks).unwrap();
    let file = fs::File::open(rootfs).unwrap();
    let size = file.metadata().unwrap().len();
    let made = chunk_image(std::io::BufReader::new(file), size, 256, |digest, bytes| {
        fs::write(chunks.join(rvpod_storage::manifest::to_hex(digest)), bytes)
    })
    .unwrap();
    fs::write(dir.join("manifest.json"), made.manifest.to_json()).unwrap();
    let specs = [DiskSpec {
        source: DiskSource::Chunked(dir.to_string_lossy().into_owned()),
        read_only: false,
    }];

    // The same image has the same identity whether it is a file or chunks, so
    // this snapshot (built over the file) restores here. The disk's chunks
    // are fetched on demand from a cold cache.
    let started = Instant::now();
    let snapshot = Snapshot::parse(&built.bytes).expect("a whole, checked snapshot");
    let checksums = started.elapsed();
    let mut board = Board::new(RAM_MIB, &specs).unwrap();
    let restoring = Instant::now();
    board.restore(&snapshot).expect("the snapshot restores");
    let restored = restoring.elapsed();
    let mut agent = Agent::default();
    let pinging = Instant::now();
    ping(&mut board, &mut agent);
    println!(
        "chunked restore to a live agent: {:.0} ms (checksums {:.0} ms, state and RAM restored \
         {:.0} ms, then Ping to Pong {:.0} ms)",
        started.elapsed().as_secs_f64() * 1e3,
        checksums.as_secs_f64() * 1e3,
        restored.as_secs_f64() * 1e3,
        pinging.elapsed().as_secs_f64() * 1e3,
    );
    let (status, out) = run_command(&mut board, &mut agent, 2, &["cat", "/etc/alpine-release"]);
    assert_eq!(status, 0);
    assert!(out.starts_with("3.24."), "{out}");
    // And the same snapshot again over the chunked disk is byte-identical.
    let fresh = snapshot::restore_unseeded(&built.bytes, None, &specs).unwrap();
    assert!(
        fresh.save(&*snapshot::compressor(3)).unwrap() == built.bytes,
        "a restore over the chunked disk saves differently"
    );

    // A chunked disk is also something the builder can snapshot: a request
    // for a chunk that has not arrived is in flight, and is served first.
    let rebuilt = snapshot::build(
        &Build {
            kernel: &fs::read(guest_dir().join("Image")).unwrap(),
            initrd: None,
            cmdline: CMDLINE,
            ram_mib: RAM_MIB,
            disks: &specs,
            sync: true,
            wait_for: None,
            container: None,
            limits_wall: Duration::from_mins(5),
            max_steps: 2_000_000_000,
        },
        &*snapshot::compressor(3),
        &mut |_| {},
    )
    .expect("a chunked disk snapshots");
    let a = Snapshot::parse(&built.bytes).unwrap().info().unwrap();
    let b = Snapshot::parse(&rebuilt.bytes).unwrap().info().unwrap();
    assert_eq!(a.disks[0].base_id, b.disks[0].base_id);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_different_disk_is_refused_and_a_stale_snapshot_is_told_apart() {
    let Some((built, _, rootfs)) = built() else {
        return;
    };
    // The same size, one byte different: another image.
    let other = std::env::temp_dir().join(format!("rvpod-other-{}.ext4", std::process::id()));
    fs::copy(rootfs, &other).unwrap();
    {
        use std::io::{Seek, SeekFrom};
        let mut f = fs::OpenOptions::new().write(true).open(&other).unwrap();
        f.seek(SeekFrom::Start(200 << 20)).unwrap();
        f.write_all(b"x").unwrap();
    }
    let result = snapshot::restore(&built.bytes, None, &[image_spec(&other)]);
    let _ = fs::remove_file(&other);
    match result {
        Err(RestoreFailure::Failed(why)) => {
            assert!(
                why.contains("not the image the snapshot was taken against"),
                "{why}"
            );
        }
        other => panic!(
            "expected the disk to be refused, got {:?}",
            other.map(|_| ())
        ),
    }

    // A snapshot from another build is "stale" (cold boot instead), not a
    // failure of the host's setup.
    let mut stale = built.bytes.clone();
    stale[16] ^= 1; // a byte of the emulator version
    assert!(matches!(
        snapshot::restore(&stale, None, &[image_spec(rootfs)]),
        Err(RestoreFailure::Stale(_))
    ));
    assert!(matches!(
        Snapshot::parse(&stale),
        Err(Error::EmulatorMismatch { .. })
    ));
}

/// Runs `rvpod` with `args`, feeding `input` to its stdin after a pause, and
/// returns its stdout and stderr.
fn rvpod(args: &[&str], input: &str) -> (String, String, bool) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rvpod"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_owned();
    // Keep stdin open (a closed one ends the guest's idle wait) until the
    // process exits on its own.
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let _ = stdin.write_all(input.as_bytes());
        std::thread::sleep(Duration::from_mins(2));
    });
    let out = child.wait_with_output().unwrap();
    drop(writer);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

#[test]
fn the_rvpod_binary_builds_a_snapshot_and_a_second_process_resumes_it() {
    let Some((kernel, rootfs)) = guest() else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("rvpod-bin-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("alpine.snap");
    let (kernel, rootfs, file) = (
        kernel.to_str().unwrap(),
        rootfs.to_str().unwrap(),
        file.to_str().unwrap(),
    );

    let (_, stderr, ok) = rvpod(
        &[
            "snapshot",
            kernel,
            "--disk",
            rootfs,
            "--append",
            CMDLINE,
            "--zstd-level",
            "3",
            "--out",
            file,
        ],
        "",
    );
    assert!(ok, "{stderr}");
    assert!(stderr.contains("wrote"), "{stderr}");

    // The headers of what it wrote.
    let (info, _, ok) = rvpod(&["snapshot-info", file], "");
    assert!(ok);
    assert!(
        info.contains("RAM: 256 MiB") && info.contains("overlay"),
        "{info}"
    );

    // A second process resumes it and runs commands typed to its console.
    let (stdout, stderr, ok) = rvpod(
        &[
            "linux",
            "--restore",
            file,
            "--disk",
            rootfs,
            "--exit-on",
            "resumed-42",
        ],
        "\necho resumed-$((6*7))\n",
    );
    assert!(ok, "{stderr}");
    assert!(stderr.contains("restored"), "{stderr}");
    assert!(stdout.contains("\nresumed-42"), "{stdout}");
    // It did not boot: no kernel messages.
    assert!(!stdout.contains("Linux version"), "{stdout}");

    // A snapshot from another build, with a kernel to fall back on, boots.
    let mut stale = fs::read(file).unwrap();
    stale[16] ^= 1;
    let stale_file = format!("{file}.stale");
    fs::write(&stale_file, &stale).unwrap();
    let (stdout, stderr, ok) = rvpod(
        &[
            "linux",
            kernel,
            "--restore",
            &stale_file,
            "--disk",
            rootfs,
            "--exit-on",
            "Linux version",
        ],
        "",
    );
    assert!(ok, "{stderr}");
    assert!(stderr.contains("booting from scratch"), "{stderr}");
    assert!(stdout.contains("Linux version"), "{stdout}");
    // Without a kernel it is an error.
    let (_, stderr, ok) = rvpod(&["linux", "--restore", &stale_file, "--disk", rootfs], "");
    assert!(!ok);
    assert!(stderr.contains("emulator"), "{stderr}");
    let _ = fs::remove_dir_all(&dir);
}
