//! `rvpod-agent`: the guest side of rvpod's control channel.
//!
//! ```text
//! rvpod-agent [PORT]     # PORT defaults to /dev/hvc1
//! ```
//!
//! The guest's init starts the agent on the virtio-console port the host
//! reserves for it. The agent puts the terminal in raw mode first (with
//! busybox's `stty`, while it holds the port open: the hvc driver resets a
//! terminal's settings when its last user closes it), so frames pass
//! through untouched. It then reads framed requests
//! (see [`rvpod_agent_protocol`]), carries each one out and writes a framed
//! response, one request at a time.
//!
//! It is built as a static riscv64 musl binary for the guest, and runs
//! natively too, which is how its tests drive it.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::process::{Command, ExitCode, ExitStatus, Stdio};

use rvpod_agent_protocol::{Deframer, Request, Response, VERSION, frame};

const DEFAULT_PORT: &str = "/dev/hvc1";

/// An exit status as one number: the exit code, or 128 plus the signal
/// number for a process a signal ended (as a shell reports it).
fn status_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    -1
}

/// Carries out one request. Returns the response and whether to power off
/// after sending it.
fn handle(request: Request) -> (Response, bool) {
    match request {
        Request::Ping { id } => (
            Response::Pong {
                id,
                version: VERSION,
            },
            false,
        ),
        Request::Run { id, argv } => {
            let Some((program, args)) = argv.split_first() else {
                let message = "empty command".to_owned();
                return (Response::Error { id, message }, false);
            };
            let response = match Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .output()
            {
                Ok(output) => Response::Exited {
                    id,
                    status: status_code(output.status),
                    stdout: output.stdout,
                    stderr: output.stderr,
                },
                Err(e) => Response::Error {
                    id,
                    message: format!("{program}: {e}"),
                },
            };
            (response, false)
        }
        Request::Shutdown { id } => (Response::ShuttingDown { id }, true),
    }
}

/// Serves requests from `input`, writing responses to `output`, until the
/// stream ends or a shutdown is requested. Returns whether to power off.
fn serve(input: &mut impl Read, output: &mut impl Write) -> io::Result<bool> {
    let mut deframer = Deframer::default();
    let mut buf = [0u8; 4096];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(false);
        }
        deframer.push(&buf[..n]);
        loop {
            let payload = match deframer.next_payload() {
                Ok(Some(payload)) => payload,
                Ok(None) => break,
                Err(too_large) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("frame of {} bytes is too large", too_large.0),
                    ));
                }
            };
            let (response, power_off) = match Request::decode(&payload) {
                Ok(request) => handle(request),
                // Without a valid request there is no ID to answer to.
                Err(e) => (
                    Response::Error {
                        id: 0,
                        message: format!("bad request: {e}"),
                    },
                    false,
                ),
            };
            output.write_all(&frame(&response.encode()))?;
            output.flush()?;
            if power_off {
                return Ok(true);
            }
        }
    }
}

/// Whether `file` is a terminal (as the port is; the tests use pipes).
fn is_terminal(file: &std::fs::File) -> bool {
    use std::io::IsTerminal;
    file.is_terminal()
}

fn main() -> ExitCode {
    let port = std::env::args()
        .nth(1)
        .unwrap_or_else(|| DEFAULT_PORT.to_owned());
    let opened = OpenOptions::new().read(true).write(true).open(&port);
    let mut channel = match opened {
        Ok(file) => file,
        Err(e) => {
            eprintln!("rvpod-agent: {port}: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Raw, without echo, so the line discipline leaves frames alone.
    if is_terminal(&channel) {
        match Command::new("stty")
            .args(["-F", &port, "raw", "-echo"])
            .status()
        {
            Ok(status) if status.success() => {}
            _ => {
                eprintln!("rvpod-agent: could not put {port} in raw mode");
                return ExitCode::FAILURE;
            }
        }
    }
    let mut writer = match channel.try_clone() {
        Ok(file) => file,
        Err(e) => {
            eprintln!("rvpod-agent: {port}: {e}");
            return ExitCode::FAILURE;
        }
    };
    match serve(&mut channel, &mut writer) {
        Ok(true) => {
            // busybox's poweroff -f syncs the disks first.
            let _ = Command::new("poweroff").arg("-f").status();
            ExitCode::SUCCESS
        }
        Ok(false) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rvpod-agent: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(requests: &[Request]) -> (Vec<Response>, bool) {
        let mut input: Vec<u8> = requests.iter().flat_map(|r| frame(&r.encode())).collect();
        input.extend(frame(&[0xee, 0, 0, 0, 0])); // an unknown request
        let mut output = Vec::new();
        let power_off = serve(&mut input.as_slice(), &mut output).unwrap();
        let mut deframer = Deframer::default();
        deframer.push(&output);
        let mut responses = Vec::new();
        while let Some(payload) = deframer.next_payload().unwrap() {
            responses.push(Response::decode(&payload).unwrap());
        }
        (responses, power_off)
    }

    #[test]
    fn answers_ping_and_reports_bad_requests() {
        let (responses, power_off) = exchange(&[Request::Ping { id: 5 }]);
        assert_eq!(
            responses[0],
            Response::Pong {
                id: 5,
                version: VERSION
            }
        );
        assert!(matches!(&responses[1], Response::Error { id: 0, .. }));
        assert!(!power_off);
    }

    #[cfg(unix)]
    #[test]
    fn runs_commands_and_reports_their_status() {
        let run = |id, argv: &[&str]| Request::Run {
            id,
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
        };
        let (responses, _) = exchange(&[
            run(1, &["sh", "-c", "echo out; echo err >&2; exit 3"]),
            run(2, &["sh", "-c", "kill -9 $$"]),
            run(3, &["/nonexistent/program"]),
            run(4, &[]),
        ]);
        assert_eq!(
            responses[0],
            Response::Exited {
                id: 1,
                status: 3,
                stdout: b"out\n".to_vec(),
                stderr: b"err\n".to_vec()
            }
        );
        assert!(matches!(
            responses[1],
            Response::Exited {
                id: 2,
                status: 137,
                ..
            }
        ));
        assert!(matches!(&responses[2], Response::Error { id: 3, .. }));
        assert!(matches!(&responses[3], Response::Error { id: 4, .. }));
    }

    #[test]
    fn stops_serving_after_shutdown() {
        let (responses, power_off) =
            exchange(&[Request::Shutdown { id: 9 }, Request::Ping { id: 10 }]);
        assert_eq!(responses, [Response::ShuttingDown { id: 9 }]);
        assert!(power_off);
    }
}
