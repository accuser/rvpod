//! `rvpod` — the native runner.
//!
//! ```text
//! rvpod run <elf> [--trace] [--max-steps N] [--ram-mib N]
//! ```
//!
//! `--trace` prints one line per retired instruction to stdout in the
//! Spike commit-log format, ready to diff against `spike --log-commits`.

use std::io::{self, BufWriter, Write};
use std::process::ExitCode;

use rvpod_core::Stop;
use rvpod_machine::{Machine, Outcome};

const USAGE: &str = "usage: rvpod run <elf> [--trace] [--max-steps N] [--ram-mib N]";

struct RunArgs {
    elf: String,
    trace: bool,
    max_steps: u64,
    ram_mib: usize,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<RunArgs, String> {
    match args.next().as_deref() {
        Some("run") => {}
        Some(other) => return Err(format!("unknown command `{other}`")),
        None => return Err("missing command".into()),
    }

    let mut run = RunArgs {
        elf: String::new(),
        trace: false,
        max_steps: 10_000_000,
        ram_mib: 128,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--trace" => run.trace = true,
            "--max-steps" => run.max_steps = number(args.next(), "--max-steps")?,
            "--ram-mib" => run.ram_mib = number(args.next(), "--ram-mib")?,
            flag if flag.starts_with("--") => return Err(format!("unknown option `{flag}`")),
            _ if run.elf.is_empty() => run.elf = arg,
            _ => return Err(format!("unexpected argument `{arg}`")),
        }
    }
    if run.elf.is_empty() {
        return Err("missing ELF file".into());
    }
    Ok(run)
}

fn number<T: std::str::FromStr>(value: Option<String>, flag: &str) -> Result<T, String> {
    value
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("{flag} needs a number"))
}

fn run(args: &RunArgs) -> Result<ExitCode, String> {
    let image = std::fs::read(&args.elf).map_err(|e| format!("{}: {e}", args.elf))?;
    let mut machine = Machine::new(args.ram_mib << 20);
    machine
        .load_elf(&image)
        .map_err(|e| format!("{}: {e}", args.elf))?;

    let mut out = BufWriter::new(io::stdout().lock());
    let outcome = machine.run(args.max_steps, |retired| {
        if args.trace {
            // A closed pipe (e.g. `| head`) just ends the trace early.
            let _ = writeln!(out, "{retired}");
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
        Outcome::UnsupportedHostCall { value } => {
            summary(format!("unsupported HTIF call {value:#x}"));
            ExitCode::from(2)
        }
        Outcome::Stopped(Stop::Breakpoint { .. }) => {
            summary("stopped at EBREAK".into());
            ExitCode::SUCCESS
        }
        Outcome::Stopped(Stop::Unimplemented { raw, len, .. }) => {
            let width = usize::from(len) * 2;
            summary(format!(
                "stopped at unimplemented instruction {raw:#0w$x}",
                w = width + 2
            ));
            ExitCode::from(3)
        }
        Outcome::Stopped(Stop::FetchFault(fault)) => {
            summary(format!("stopped: instruction fetch {fault}"));
            ExitCode::from(3)
        }
        Outcome::StepLimit => {
            summary("step limit reached".into());
            ExitCode::from(4)
        }
    })
}

fn main() -> ExitCode {
    match parse_args(std::env::args().skip(1)).and_then(|args| run(&args)) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("rvpod: {message}\n{USAGE}");
            ExitCode::from(64)
        }
    }
}
