//! `rvpod` — the native runner.
//!
//! ```text
//! rvpod run <elf> [--trace] [--halt-on-ebreak] [--max-steps N] [--ram-mib N]
//! rvpod linux <Image> [--initrd FILE] [--disk FILE[,ro]]... [--append CMDLINE]
//!                     [--exit-on TEXT] [--max-steps N] [--ram-mib N]
//! rvpod linux [<Image>] --restore FILE [--disk FILE[,ro]]... [--chunked DIR[,ro]]...
//! rvpod snapshot <Image> --out FILE [--json FILE] [--wait-for TEXT] [--initrd FILE] [--disk FILE[,ro]]... [--chunked DIR[,ro]]...
//!                        [--append CMDLINE] [--ram-mib N] [--no-sync] [--zstd-level N]
//! rvpod snapshot-info <file>
//! rvpod chunk-image <image> <out-dir> [--chunk-kib N]
//! rvpod image build <ref> --out FILE [--size MIB] [--platform OS/ARCH] [--cache DIR]
//!                    [--max-layer-mib N] [--max-image-mib N]
//!                    [--precompile [--kernel FILE] [--root-disk FILE]]
//! rvpod image resolve <ref> [--platform OS/ARCH] [--cache DIR]
//! rvpod image digest <ref> [--primary-only]
//! ```
//!
//! `chunk-image` cuts a disk image into content-addressed chunks and a
//! manifest, for the browser to fetch on demand (see `rvpod-storage`).
//!
//! `image build` turns an OCI image from a registry into an ext4 disk that
//! holds a crun bundle (see `rvpod-oci`), which `chunk-image` can then cut for
//! the browser; `image resolve` prints the manifest digest a reference
//! resolves to, which pins the build; `image digest` asks the registry what a
//! tag names now with a request Docker Hub does not count against its pull
//! limits, to name a cache by (and says so if only the mirror answered, or
//! refuses to with `--primary-only`). All are native only. A build refuses an image
//! whose compressed layers are over 2 GiB each or 4 GiB in all (as the
//! manifest declares them) before downloading, unless told otherwise with
//! `--max-layer-mib` and `--max-image-mib`.
//!
//! `run` loads a bare-metal ELF program (such as a `riscv-tests` binary)
//! and runs it until it reports through HTIF `tohost`. `--trace` prints each
//! retired instruction to stdout in the format of Spike's `--log-commits`
//! output, and each trap as Spike's `-l` log prints it; `--halt-on-ebreak` stops at `EBREAK` instead of
//! trapping, which suits hand-written programs with no trap handler.
//!
//! `linux` boots a kernel `Image` with an optional initramfs and connects
//! the guest console to the terminal. Each `--disk` attaches a file as a
//! virtio-blk disk (`/dev/vda`, `/dev/vdb`, ... in order), read-only with
//! `,ro`. The guest also gets a virtio-rng device fed from the host's
//! `/dev/urandom` (with a warning if that cannot be opened). `--exit-on`
//! stops as soon as the console prints the given text, for automated boot
//! tests and image builds; if the guest powers off first, the exit status
//! is 6.
//!
//! `snapshot` boots the guest until its agent reports ready, has it `sync`,
//! and writes the whole machine, with the blocks it wrote to its disks, to
//! `--out` (see `rvpod-snapshot`). Disks go through a copy-on-write layer, so
//! the image files are never written. `linux --restore` resumes from one,
//! with the same disks attached in the same order: the guest carries on
//! where it was (press Enter for a prompt), and its disk changes are
//! discarded on exit. If the snapshot is from another build of the emulator
//! and a kernel `Image` was given, it boots from scratch instead.
//! `snapshot-info` prints a snapshot's headers. `--wait-for TEXT` runs the
//! guest on, after the sync, until its console ends with TEXT (the shell's
//! prompt), so the saved console is not mid-boot; `--json FILE` writes the
//! small descriptor the browser reads beside the snapshot (its size, SHA-256,
//! emulator identity, RAM size and disk identities). `--container TEXT`, with an
//! image disk (`rvpod image build`, `--chunked DIR,ro`) as the second disk, has the
//! guest make the image's bundle, start its container on a terminal and run on
//! until the terminal ends with TEXT (the REPL's `>>> `): the snapshot is of the
//! program running, and the descriptor says which session it is and what its
//! terminal showed, for the page to adopt.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(not(target_family = "wasm"))]
mod image;
#[cfg(not(target_family = "wasm"))]
mod precompile;

use rvpod_cli::host::{FileDisk, OsEntropy};
use rvpod_cli::snapshot::{self, Build, DiskSource, DiskSpec, HostDisk, RestoreFailure, serve_all};
use rvpod_core::Stop;
use rvpod_devices::virtio::{Block, Rng};
use rvpod_machine::{LinuxImage, Machine, Outcome};
use rvpod_relay::{Config as RelayConfig, HostNet};
use rvpod_snapshot::Snapshot;
use rvpod_storage::{DEFAULT_CHUNK_KIB, chunk_image, manifest::to_hex};

const USAGE: &str = "usage:
  rvpod run <elf> [--trace] [--halt-on-ebreak] [--max-steps N] [--ram-mib N]
  rvpod linux <Image> [--initrd FILE] [--disk FILE[,ro]]... [--append CMDLINE] [--exit-on TEXT]
              [--max-steps N] [--ram-mib N] [--net]
  rvpod linux [<Image>] --restore FILE [--disk FILE[,ro]]... [--chunked DIR[,ro]]... [--exit-on TEXT]
              [--net]
  rvpod snapshot <Image> --out FILE [--json FILE] [--initrd FILE] [--disk FILE[,ro]]...
              [--chunked DIR[,ro]]... [--append CMDLINE] [--ram-mib N] [--no-sync]
              [--wait-for TEXT] [--container TEXT] [--zstd-level N] [--max-steps N]
  rvpod snapshot-info <file>
  rvpod chunk-image <image> <out-dir> [--chunk-kib N]
  rvpod image build <ref> --out FILE [--size MIB] [--platform OS/ARCH] [--cache DIR]
                     [--max-layer-mib N] [--max-image-mib N]
                     [--precompile [--kernel FILE] [--root-disk FILE]]
  rvpod image resolve <ref> [--platform OS/ARCH] [--cache DIR]
  rvpod image digest <ref> [--primary-only]";

const DEFAULT_CMDLINE: &str = "console=ttyS0 earlycon=sbi";
/// Steps between console flushes and input polls in `linux` mode.
const LINUX_SLICE: u64 = 200_000;
/// The RAM a snapshot is built with unless told otherwise: what the browser
/// gives the guest.
const SNAPSHOT_RAM_MIB: usize = 256;
/// The zstd level a snapshot is compressed at unless told otherwise. A
/// snapshot is built once and downloaded many times, so it is worth the
/// time (a few seconds for Alpine's boot).
const DEFAULT_ZSTD_LEVEL: i32 = 19;
/// How long, in wall-clock time, a guest may take to become ready.
const BUILD_WALL: Duration = Duration::from_mins(10);

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)] // command-line switches
struct Args {
    command: String,
    file: String,
    trace: bool,
    halt_on_ebreak: bool,
    initrd: Option<String>,
    /// The disks, in slot order.
    disks: Vec<DiskSpec>,
    append: Option<String>,
    exit_on: Option<String>,
    max_steps: Option<u64>,
    ram_mib: Option<usize>,
    /// `linux`: resume from this snapshot.
    restore: Option<String>,
    /// `snapshot`: where to write it.
    out: Option<String>,
    /// `snapshot`: where to write the browser's descriptor of it.
    json: Option<String>,
    /// `snapshot`: run on until the console ends with this.
    wait_for: Option<String>,
    /// `snapshot`: start the image's container (on the second disk) and run on
    /// until its terminal ends with this.
    container: Option<String>,
    no_sync: bool,
    zstd_level: Option<i32>,
    /// `linux`: give the guest the network (through the allow-list).
    net: bool,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let command = args.next().ok_or("missing command")?;
    if !["run", "linux", "snapshot"].contains(&command.as_str()) {
        return Err(format!("unknown command `{command}`"));
    }
    let mut parsed = Args {
        command,
        ..Args::default()
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--trace" => parsed.trace = true,
            "--halt-on-ebreak" => parsed.halt_on_ebreak = true,
            "--initrd" => parsed.initrd = Some(value(args.next(), "--initrd")?),
            "--append" => parsed.append = Some(value(args.next(), "--append")?),
            "--disk" | "--chunked" => {
                let spec = value(args.next(), &arg)?;
                let (path, read_only) = match spec.strip_suffix(",ro") {
                    Some(path) => (path.to_owned(), true),
                    None => (spec, false),
                };
                parsed.disks.push(DiskSpec {
                    source: if arg == "--disk" {
                        DiskSource::Image(path)
                    } else {
                        DiskSource::Chunked(path)
                    },
                    read_only,
                });
            }
            "--restore" => parsed.restore = Some(value(args.next(), "--restore")?),
            "--out" => parsed.out = Some(value(args.next(), "--out")?),
            "--json" => parsed.json = Some(value(args.next(), "--json")?),
            "--wait-for" => parsed.wait_for = Some(value(args.next(), "--wait-for")?),
            "--container" => parsed.container = Some(value(args.next(), "--container")?),
            "--no-sync" => parsed.no_sync = true,
            "--net" => parsed.net = true,
            "--zstd-level" => parsed.zstd_level = Some(number(args.next(), "--zstd-level")?),
            "--exit-on" => parsed.exit_on = Some(value(args.next(), "--exit-on")?),
            "--max-steps" => parsed.max_steps = Some(number(args.next(), "--max-steps")?),
            "--ram-mib" => parsed.ram_mib = Some(number(args.next(), "--ram-mib")?),
            flag if flag.starts_with("--") => return Err(format!("unknown option `{flag}`")),
            _ if parsed.file.is_empty() => parsed.file = arg,
            _ => return Err(format!("unexpected argument `{arg}`")),
        }
    }
    if parsed.file.is_empty() && !(parsed.command == "linux" && parsed.restore.is_some()) {
        return Err("missing file".into());
    }
    if parsed.command == "snapshot" && parsed.out.is_none() {
        return Err("snapshot needs --out FILE".into());
    }
    let chunked = parsed
        .disks
        .iter()
        .any(|d| matches!(d.source, DiskSource::Chunked(_)));
    if chunked && parsed.command == "linux" && parsed.restore.is_none() {
        return Err("--chunked is for `snapshot` and `linux --restore`".into());
    }
    if parsed.container.is_some() && (parsed.command != "snapshot" || parsed.disks.len() < 2) {
        return Err("--container is for `snapshot` with an image disk as the second disk".into());
    }
    if parsed.net && parsed.command != "linux" {
        return Err("--net is for `linux`".into());
    }
    if parsed.exit_on.as_deref() == Some("") {
        return Err("--exit-on needs non-empty text".into());
    }
    Ok(parsed)
}

fn value(value: Option<String>, flag: &str) -> Result<String, String> {
    value.ok_or_else(|| format!("{flag} needs a value"))
}

fn number<T: std::str::FromStr>(value: Option<String>, flag: &str) -> Result<T, String> {
    value
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("{flag} needs a number"))
}

fn read(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{path}: {e}"))
}

fn run_elf(args: &Args) -> Result<ExitCode, String> {
    let image = read(&args.file)?;
    let mut machine = Machine::new(args.ram_mib.unwrap_or(128) << 20);
    machine.hart.ebreak_halts = args.halt_on_ebreak;
    machine
        .load_elf(&image)
        .map_err(|e| format!("{}: {e}", args.file))?;

    let mut out = BufWriter::new(io::stdout().lock());
    let outcome = machine.run(args.max_steps.unwrap_or(10_000_000), |event| {
        if args.trace {
            // A closed pipe (e.g. `| head`) just ends the trace early.
            let _ = writeln!(out, "{event}");
        }
    });
    let _ = out.flush();

    let hart = &machine.hart;
    let summary = |what: String| {
        eprintln!(
            "{what} after {} instructions (pc {:#018x})",
            hart.instret, hart.pc
        );
    };
    Ok(match outcome {
        Outcome::Exited { code: 0 } => {
            summary("exited successfully".into());
            ExitCode::SUCCESS
        }
        Outcome::Exited { code } => {
            summary(format!("exited with code {code}"));
            ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX).max(1))
        }
        Outcome::Stopped(Stop::Breakpoint { .. }) => {
            summary("stopped at EBREAK".into());
            ExitCode::SUCCESS
        }
        Outcome::StepLimit => {
            summary("step limit reached".into());
            ExitCode::from(4)
        }
        other => {
            summary(format!("stopped: {other:?}"));
            ExitCode::from(2)
        }
    })
}

/// Reads stdin on a thread, so the machine can poll for input between
/// slices without blocking. Returns a sender for the same channel too:
/// an empty message wakes a host that is waiting for input, which is how the
/// network's relay says something has arrived.
fn spawn_stdin_reader() -> (mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>) {
    let (tx, rx) = mpsc::channel();
    let reader = tx.clone();
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 256];
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 || reader.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    (tx, rx)
}

/// Attaches each `--disk` as a virtio-blk device, then a virtio-rng device
/// fed from the host's entropy, then the guest agent's channel, then the
/// network interface.
fn attach_devices(machine: &mut Machine, args: &Args) -> Result<(), String> {
    for (index, spec) in args.disks.iter().enumerate() {
        let DiskSource::Image(path) = &spec.source else {
            return Err("--chunked is for `snapshot` and `linux --restore`".into());
        };
        let disk = FileDisk::open(path, spec.read_only)?;
        let id = format!("rvpod-disk{index}");
        machine
            .add_virtio(Box::new(Block::new(Box::new(disk), spec.read_only, &id)))
            .map_err(|e| e.to_string())?;
    }
    match OsEntropy::open() {
        Ok(source) => {
            machine
                .add_virtio(Box::new(Rng::new(Box::new(source))))
                .map_err(|e| e.to_string())?;
        }
        Err(e) => eprintln!("rvpod: no virtio-rng device: /dev/urandom: {e}"),
    }
    machine.add_agent_channel().map_err(|e| e.to_string())?;
    machine
        .add_net(rvpod_net::GUEST_MAC)
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Boots the kernel in `args.file` on a machine with the devices of `args`.
fn cold_boot(args: &Args) -> Result<Machine, String> {
    let kernel = read(&args.file)?;
    let initrd = args.initrd.as_deref().map(read).transpose()?;
    let cmdline = args.append.as_deref().unwrap_or(DEFAULT_CMDLINE);
    // With the network, the guest needs the date, which guest/init takes from
    // the command line on a cold boot.
    let cmdline = if args.net {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        format!("{cmdline} rvpod.time={now}")
    } else {
        cmdline.to_owned()
    };

    // The Alpine initramfs is unpacked into RAM, and Python needs room too.
    let mut machine = Machine::new(args.ram_mib.unwrap_or(512) << 20);
    attach_devices(&mut machine, args)?;
    machine
        .boot_linux(&LinuxImage {
            kernel: &kernel,
            initrd: initrd.as_deref(),
            cmdline: &cmdline,
        })
        .map_err(|e| format!("{}: {e}", args.file))?;
    Ok(machine)
}

/// Resumes from the snapshot at `path`. A stale one (another build of the
/// emulator) is not an error if there is a kernel to boot instead: that is
/// what a snapshot's version check is for.
fn restore_or_boot(args: &Args, path: &str) -> Result<(Machine, Vec<HostDisk>), String> {
    let bytes = read(path)?;
    let started = Instant::now();
    match snapshot::restore(&bytes, args.ram_mib, &args.disks) {
        Ok(board) => {
            eprintln!(
                "rvpod: restored {path} in {:.0} ms ({}); changes to the disks are not kept",
                started.elapsed().as_secs_f64() * 1e3,
                match board.reseeded {
                    Some(r) if r.credited && r.reseeded => "guest reseeded",
                    Some(_) => "guest reseeded without credit",
                    None => "guest not reseeded",
                }
            );
            Ok((board.machine, board.disks))
        }
        Err(RestoreFailure::Stale(why)) if !args.file.is_empty() => {
            eprintln!("rvpod: {path}: {why}; booting from scratch instead");
            Ok((cold_boot(args)?, Vec::new()))
        }
        Err(e) => Err(format!("{path}: {e}")),
    }
}

#[allow(clippy::too_many_lines)] // one linear boot-run-report sequence
fn run_linux(args: &Args) -> Result<ExitCode, String> {
    let (mut machine, disks) = match &args.restore {
        Some(path) => restore_or_boot(args, path)?,
        None => (cold_boot(args)?, Vec::new()),
    };
    // Sleep through idle time instead of skipping it, so an idle guest
    // costs no host CPU and its clock keeps pace with the wall clock.
    machine.pace_idle = true;

    let (wake, input) = spawn_stdin_reader();
    // The guest's network: the relay with the production allow-list with
    // `--net`, and otherwise a network with no relay, so that the guest's
    // lookups and connections fail at once instead of waiting.
    let mut net = if args.net {
        HostNet::new(RelayConfig::production(), move || {
            let _ = wake.send(Vec::new());
        })
    } else {
        HostNet::offline()
    };
    let mut stdout = io::stdout().lock();
    let mut seen = Vec::new();
    let mut budget = args.max_steps.unwrap_or(u64::MAX);
    let started = Instant::now();

    let code = loop {
        let before = machine.hart.instret;
        let outcome = machine.run(LINUX_SLICE.min(budget), |_| {});
        serve_all(&disks, &mut machine)?;
        net.pump(&mut machine);
        budget = budget.saturating_sub(machine.hart.instret - before);

        let output = machine.console_output();
        if !output.is_empty() {
            let _ = stdout.write_all(&output);
            let _ = stdout.flush();
            if let Some(marker) = &args.exit_on {
                seen.extend_from_slice(&output);
                if seen.windows(marker.len()).any(|w| w == marker.as_bytes()) {
                    break ExitCode::SUCCESS;
                }
                // Keep only enough history to match a marker split across slices.
                let keep = seen.len().saturating_sub(marker.len());
                seen.drain(..keep);
            }
        }
        while let Ok(bytes) = input.try_recv() {
            machine.console_input(&bytes);
        }

        match outcome {
            Outcome::StepLimit if budget == 0 => {
                eprintln!("\nrvpod: step limit reached");
                break ExitCode::from(4);
            }
            Outcome::StepLimit => {}
            Outcome::Idle => {
                let Ok(bytes) = input.recv() else {
                    eprintln!("\nrvpod: guest is idle and stdin is closed");
                    break ExitCode::from(5);
                };
                machine.console_input(&bytes);
            }
            Outcome::Waiting { ticks } => {
                // Wait for the timer deadline in real time, waking early for
                // input. Once stdin closes, `recv_timeout` returns at once,
                // so sleep instead to keep the guest paced.
                let hz = f64::from(rvpod_machine::TIMEBASE_HZ);
                #[allow(clippy::cast_precision_loss)] // sub-tick precision is irrelevant
                let mut wait = Duration::from_secs_f64(ticks as f64 / hz);
                // The network stack has timers too (a retransmission).
                let mut capped = false;
                if let Some(delay) = net.poll_delay()
                    && delay < wait
                {
                    wait = delay;
                    capped = true;
                }
                let started_waiting = Instant::now();
                match input.recv_timeout(wait) {
                    Ok(bytes) => {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let waited = (started_waiting.elapsed().as_secs_f64() * hz) as u64;
                        machine.advance_time(waited.min(ticks));
                        machine.console_input(&bytes);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) if capped => {
                        // Woken for the network's timer, not the guest's.
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let waited = (started_waiting.elapsed().as_secs_f64() * hz) as u64;
                        machine.advance_time(waited.clamp(1, ticks));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => machine.advance_time(ticks),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        thread::sleep(wait);
                        machine.advance_time(ticks);
                    }
                }
            }
            Outcome::Reset(kind) => {
                eprintln!("\nrvpod: guest requested {kind:?}");
                // With --exit-on, shutting down before the marker appeared
                // means whatever was being waited for did not happen.
                if args.exit_on.is_some() {
                    eprintln!("rvpod: the --exit-on text never appeared");
                    break ExitCode::from(6);
                }
                break ExitCode::SUCCESS;
            }
            other => {
                eprintln!(
                    "\nrvpod: stopped: {other:?} at pc {:#018x}",
                    machine.hart.pc
                );
                break ExitCode::from(3);
            }
        }
    };

    #[allow(clippy::cast_precision_loss)] // statistics only
    let (instructions, ticks) = (machine.hart.instret as f64, machine.time() as f64);
    let seconds = started.elapsed().as_secs_f64();
    let instret = machine.hart.instret;
    eprintln!(
        "rvpod: {instret} instructions in {seconds:.2} s ({:.1} MIPS), guest time {:.2} s",
        instructions / seconds / 1e6,
        ticks / f64::from(rvpod_machine::TIMEBASE_HZ),
    );
    Ok(code)
}

/// `rvpod chunk-image <image> <out-dir> [--chunk-kib N]`: writes
/// `<out-dir>/manifest.json` and one file per distinct non-zero chunk in
/// `<out-dir>/chunks/`, named by the chunk's SHA-256.
fn run_chunk_image(mut args: impl Iterator<Item = String>) -> Result<ExitCode, String> {
    let (mut image, mut out_dir, mut chunk_kib) = (None, None, DEFAULT_CHUNK_KIB);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--chunk-kib" => chunk_kib = number(args.next(), "--chunk-kib")?,
            flag if flag.starts_with("--") => return Err(format!("unknown option `{flag}`")),
            _ if image.is_none() => image = Some(arg),
            _ if out_dir.is_none() => out_dir = Some(arg),
            _ => return Err(format!("unexpected argument `{arg}`")),
        }
    }
    let (Some(image), Some(out_dir)) = (image, out_dir) else {
        return Err("chunk-image needs an image and an output directory".into());
    };
    let out = std::path::Path::new(&out_dir);
    let chunks_dir = out.join("chunks");
    std::fs::create_dir_all(&chunks_dir).map_err(|e| format!("{out_dir}: {e}"))?;

    let file = File::open(&image).map_err(|e| format!("{image}: {e}"))?;
    let size = file.metadata().map_err(|e| format!("{image}: {e}"))?.len();
    let mut written = 0u64;
    let made = chunk_image(BufReader::new(file), size, chunk_kib, |digest, bytes| {
        let path = chunks_dir.join(to_hex(digest));
        // Identical chunks share a file; one already written is left alone.
        if !path.exists() {
            // Write to a temporary name first, so an interrupted run never
            // leaves a truncated file under a hash it does not have.
            let partial = path.with_extension("partial");
            std::fs::write(&partial, bytes)?;
            std::fs::rename(&partial, &path)?;
            written += 1;
        }
        Ok(())
    })
    .map_err(|e| format!("{image}: {e}"))?;
    let manifest = made.manifest;
    std::fs::write(out.join("manifest.json"), manifest.to_json())
        .map_err(|e| format!("{out_dir}/manifest.json: {e}"))?;
    eprintln!(
        "rvpod: {image}: {} MiB in {} chunks of {chunk_kib} KiB; {} hold data ({} MiB, \
         {written} distinct files), the rest are zero",
        size >> 20,
        manifest.chunks().len(),
        manifest.data_chunks(),
        made.data_bytes >> 20,
    );
    Ok(ExitCode::SUCCESS)
}

/// `rvpod snapshot <Image> --out FILE ...`: boots the guest to its agent's
/// `Ready`, syncs, and writes the snapshot.
#[allow(clippy::cast_precision_loss)] // statistics only
fn run_snapshot(args: &Args) -> Result<ExitCode, String> {
    let kernel = read(&args.file)?;
    let initrd = args.initrd.as_deref().map(read).transpose()?;
    let out = args.out.as_deref().ok_or("snapshot needs --out FILE")?;
    let compressor = snapshot::compressor(args.zstd_level.unwrap_or(DEFAULT_ZSTD_LEVEL));
    let mut stderr = io::stderr().lock();
    let built = snapshot::build(
        &Build {
            kernel: &kernel,
            initrd: initrd.as_deref(),
            cmdline: args.append.as_deref().unwrap_or(DEFAULT_CMDLINE),
            ram_mib: args.ram_mib.unwrap_or(SNAPSHOT_RAM_MIB),
            disks: &args.disks,
            sync: !args.no_sync,
            wait_for: args.wait_for.as_deref(),
            container: args
                .container
                .as_deref()
                .map(|wait_for| snapshot::ContainerBuild { wait_for }),
            limits_wall: BUILD_WALL,
            max_steps: args.max_steps.unwrap_or(u64::MAX),
        },
        &*compressor,
        &mut |bytes| {
            let _ = stderr.write_all(bytes);
        },
    )?;
    std::fs::write(out, &built.bytes).map_err(|e| format!("{out}: {e}"))?;
    if let Some(json) = &args.json {
        let name = std::path::Path::new(out)
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("{out}: no file name"))?;
        let text = snapshot::descriptor_with(name, &built.bytes, built.container.as_ref())?;
        std::fs::write(json, text).map_err(|e| format!("{json}: {e}"))?;
    }
    eprintln!(
        "\nrvpod: wrote {out}: {} bytes after {} instructions (guest time {:.2} s); \
         booted in {:.2} s, saved in {:.2} s",
        built.bytes.len(),
        built.instret,
        built.guest_ticks as f64 / f64::from(rvpod_machine::TIMEBASE_HZ),
        built.boot.as_secs_f64(),
        built.save.as_secs_f64(),
    );
    Ok(ExitCode::SUCCESS)
}

/// `rvpod snapshot-info <file>`: the headers of a snapshot.
fn run_snapshot_info(mut args: impl Iterator<Item = String>) -> Result<ExitCode, String> {
    let path = args.next().ok_or("snapshot-info needs a file")?;
    let bytes = read(&path)?;
    let snapshot = Snapshot::parse(&bytes).map_err(|e| format!("{path}: {e}"))?;
    let info = snapshot.info().map_err(|e| format!("{path}: {e}"))?;
    println!("{path}: {} bytes", info.bytes);
    println!("  format {}, emulator {}", info.format, info.emulator);
    for (name, len) in &info.sections {
        println!("  {name:<5} {len:>10} bytes");
    }
    println!(
        "  RAM: {} MiB, {} of {} pages present, {} bytes compressed",
        (info.ram.pages * 4096) >> 20,
        info.ram.present,
        info.ram.pages,
        info.ram.compressed
    );
    for disk in &info.disks {
        println!(
            "  disk in slot {}: image {} MiB, id {}, overlay {} blocks ({} KiB), {} bytes compressed",
            disk.slot,
            disk.image_size >> 20,
            snapshot::hex(&disk.base_id),
            disk.blocks,
            disk.blocks * 4,
            disk.compressed
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `rvpod image ...`: see `image.rs`.
#[cfg(not(target_family = "wasm"))]
fn run_image(args: impl Iterator<Item = String>) -> Result<ExitCode, String> {
    image::run(args)
}

#[cfg(target_family = "wasm")]
fn run_image(_: impl Iterator<Item = String>) -> Result<ExitCode, String> {
    Err("image is not available in the WebAssembly build".into())
}

fn main() -> ExitCode {
    let mut argv = std::env::args().skip(1).peekable();
    let result = match argv.peek().map(String::as_str) {
        Some("chunk-image") => {
            argv.next();
            run_chunk_image(argv)
        }
        Some("image") => {
            argv.next();
            run_image(argv)
        }
        Some("snapshot-info") => {
            argv.next();
            run_snapshot_info(argv)
        }
        _ => parse_args(argv).and_then(|args| match args.command.as_str() {
            "linux" => run_linux(&args),
            "snapshot" => run_snapshot(&args),
            _ => run_elf(&args),
        }),
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            eprintln!("rvpod: {message}\n{USAGE}");
            ExitCode::from(64)
        }
    }
}
