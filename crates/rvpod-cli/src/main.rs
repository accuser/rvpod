//! `rvpod` — the native runner.
//!
//! ```text
//! rvpod run <elf> [--trace] [--halt-on-ebreak] [--max-steps N] [--ram-mib N]
//! rvpod linux <Image> [--initrd FILE] [--disk FILE[,ro]]... [--append CMDLINE]
//!                     [--exit-on TEXT] [--max-steps N] [--ram-mib N]
//! rvpod chunk-image <image> <out-dir> [--chunk-kib N]
//! ```
//!
//! `chunk-image` cuts a disk image into content-addressed chunks and a
//! manifest, for the browser to fetch on demand (see `rvpod-storage`).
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

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvpod_core::Stop;
use rvpod_devices::virtio::{Block, Disk, DiskError, Entropy, Rng};
use rvpod_machine::{LinuxImage, Machine, Outcome};
use rvpod_storage::{DEFAULT_CHUNK_KIB, chunk_image, manifest::to_hex};

const USAGE: &str = "usage:
  rvpod run <elf> [--trace] [--halt-on-ebreak] [--max-steps N] [--ram-mib N]
  rvpod linux <Image> [--initrd FILE] [--disk FILE[,ro]]... [--append CMDLINE] [--exit-on TEXT]
              [--max-steps N] [--ram-mib N]
  rvpod chunk-image <image> <out-dir> [--chunk-kib N]";

const DEFAULT_CMDLINE: &str = "console=ttyS0 earlycon=sbi";
/// Steps between console flushes and input polls in `linux` mode.
const LINUX_SLICE: u64 = 200_000;

#[derive(Default)]
struct Args {
    command: String,
    file: String,
    trace: bool,
    halt_on_ebreak: bool,
    initrd: Option<String>,
    /// Disk image paths and whether each is read-only.
    disks: Vec<(String, bool)>,
    append: Option<String>,
    exit_on: Option<String>,
    max_steps: Option<u64>,
    ram_mib: Option<usize>,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let command = args.next().ok_or("missing command")?;
    if command != "run" && command != "linux" {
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
            "--disk" => {
                let spec = value(args.next(), "--disk")?;
                parsed.disks.push(match spec.strip_suffix(",ro") {
                    Some(path) => (path.to_owned(), true),
                    None => (spec, false),
                });
            }
            "--exit-on" => parsed.exit_on = Some(value(args.next(), "--exit-on")?),
            "--max-steps" => parsed.max_steps = Some(number(args.next(), "--max-steps")?),
            "--ram-mib" => parsed.ram_mib = Some(number(args.next(), "--ram-mib")?),
            flag if flag.starts_with("--") => return Err(format!("unknown option `{flag}`")),
            _ if parsed.file.is_empty() => parsed.file = arg,
            _ => return Err(format!("unexpected argument `{arg}`")),
        }
    }
    if parsed.file.is_empty() {
        return Err("missing file".into());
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

/// A disk image file.
struct FileDisk {
    file: File,
    len: u64,
}

impl FileDisk {
    fn open(path: &str, read_only: bool) -> Result<Self, String> {
        let file = File::options()
            .read(true)
            .write(!read_only)
            .open(path)
            .map_err(|e| format!("{path}: {e}"))?;
        let len = file.metadata().map_err(|e| format!("{path}: {e}"))?.len();
        Ok(Self { file, len })
    }
}

impl Disk for FileDisk {
    fn size(&self) -> u64 {
        self.len
    }

    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DiskError> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| DiskError)?;
        self.file.read_exact(buf).map_err(|_| DiskError)
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DiskError> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| DiskError)?;
        self.file.write_all(data).map_err(|_| DiskError)
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        self.file.sync_data().map_err(|_| DiskError)
    }
}

/// The operating system's entropy, read from `/dev/urandom`.
struct OsEntropy(File);

impl Entropy for OsEntropy {
    fn fill(&mut self, buf: &mut [u8]) -> bool {
        // A failed read hands the guest nothing rather than stopping the
        // emulator; the guest's driver asks again later.
        self.0.read_exact(buf).is_ok()
    }
}

/// Reads stdin on a thread, so the machine can poll for input between
/// slices without blocking.
fn spawn_stdin_reader() -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 256];
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    rx
}

/// Attaches each `--disk` as a virtio-blk device, then a virtio-rng device
/// fed from the host's entropy, then the guest agent's channel.
fn attach_devices(machine: &mut Machine, args: &Args) -> Result<(), String> {
    for (index, (path, read_only)) in args.disks.iter().enumerate() {
        let disk = FileDisk::open(path, *read_only)?;
        let id = format!("rvpod-disk{index}");
        machine
            .add_virtio(Box::new(Block::new(Box::new(disk), *read_only, &id)))
            .map_err(|e| e.to_string())?;
    }
    match File::open("/dev/urandom") {
        Ok(urandom) => {
            machine
                .add_virtio(Box::new(Rng::new(Box::new(OsEntropy(urandom)))))
                .map_err(|e| e.to_string())?;
        }
        Err(e) => eprintln!("rvpod: no virtio-rng device: /dev/urandom: {e}"),
    }
    machine.add_agent_channel().map_err(|e| e.to_string())?;
    Ok(())
}

fn run_linux(args: &Args) -> Result<ExitCode, String> {
    let kernel = read(&args.file)?;
    let initrd = args.initrd.as_deref().map(read).transpose()?;
    let cmdline = args.append.as_deref().unwrap_or(DEFAULT_CMDLINE);

    // The Alpine initramfs is unpacked into RAM, and Python needs room too.
    let mut machine = Machine::new(args.ram_mib.unwrap_or(512) << 20);
    // Sleep through idle time instead of skipping it, so an idle guest
    // costs no host CPU and its clock keeps pace with the wall clock.
    machine.pace_idle = true;
    attach_devices(&mut machine, args)?;
    machine
        .boot_linux(&LinuxImage {
            kernel: &kernel,
            initrd: initrd.as_deref(),
            cmdline,
        })
        .map_err(|e| format!("{}: {e}", args.file))?;

    let input = spawn_stdin_reader();
    let mut stdout = io::stdout().lock();
    let mut seen = Vec::new();
    let mut budget = args.max_steps.unwrap_or(u64::MAX);
    let started = Instant::now();

    let code = loop {
        let before = machine.hart.instret;
        let outcome = machine.run(LINUX_SLICE.min(budget), |_| {});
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
                let wait = Duration::from_secs_f64(ticks as f64 / hz);
                let started_waiting = Instant::now();
                match input.recv_timeout(wait) {
                    Ok(bytes) => {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let waited = (started_waiting.elapsed().as_secs_f64() * hz) as u64;
                        machine.advance_time(waited.min(ticks));
                        machine.console_input(&bytes);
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

fn main() -> ExitCode {
    let mut argv = std::env::args().skip(1).peekable();
    let result = if argv.peek().map(String::as_str) == Some("chunk-image") {
        argv.next();
        run_chunk_image(argv)
    } else {
        parse_args(argv).and_then(|args| match args.command.as_str() {
            "linux" => run_linux(&args),
            _ => run_elf(&args),
        })
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            eprintln!("rvpod: {message}\n{USAGE}");
            ExitCode::from(64)
        }
    }
}
