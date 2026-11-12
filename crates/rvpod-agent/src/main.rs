//! `rvpod-agent`: the guest side of rvpod's control channel.
//!
//! ```text
//! rvpod-agent [PORT]     # PORT defaults to /dev/hvc1
//! ```
//!
//! The guest's init starts the agent (and restarts it if it exits) on the
//! virtio-console port the host reserves for it. The agent puts the
//! terminal in raw mode first (with busybox's `stty`, while it holds the
//! port open: the hvc driver resets a terminal's settings when its last
//! user closes it), then announces itself with
//! [`Response::Ready`](rvpod_agent_protocol::Response::Ready). It reads
//! framed requests (see [`rvpod_agent_protocol`]), carries each one out and
//! writes a framed response, one request at a time.
//!
//! A command's output is capped at
//! [`OUTPUT_LIMIT`](rvpod_agent_protocol::OUTPUT_LIMIT) per stream (the
//! rest is read and discarded, so the command never blocks on a full pipe),
//! and a command past its timeout is killed. Bytes that are not a valid
//! frame are skipped, so a corrupt frame costs one request, not the
//! session.
//!
//! It is built as a static riscv64 musl binary for the guest, and runs
//! natively too, which is how its tests drive it.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvpod_agent_protocol::{Deframer, OUTPUT_LIMIT, Request, Response, VERSION, frame, id_of};

const DEFAULT_PORT: &str = "/dev/hvc1";

/// How often a running command is checked for having exited.
const POLL: Duration = Duration::from_millis(10);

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

/// Reads a pipe to its end on a thread, keeping at most [`OUTPUT_LIMIT`]
/// bytes. Returns the kept bytes and whether any were dropped.
fn capture(mut pipe: impl Read + Send + 'static) -> JoinHandle<(Vec<u8>, bool)> {
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut dropped = false;
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => return (kept, dropped),
                Ok(n) => {
                    let room = OUTPUT_LIMIT - kept.len();
                    kept.extend_from_slice(&buf[..n.min(room)]);
                    dropped |= n > room;
                }
            }
        }
    })
}

/// Waits for `child`, killing it once `timeout` has passed. Returns its
/// status and whether it was killed.
fn wait(child: &mut Child, timeout: Option<Duration>) -> io::Result<(ExitStatus, bool)> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, false));
        }
        if timeout.is_some_and(|limit| start.elapsed() >= limit) {
            let _ = child.kill();
            return Ok((child.wait()?, true));
        }
        thread::sleep(POLL);
    }
}

/// Runs a command for a [`Request::Run`].
fn run(id: u32, argv: &[String], timeout_ms: u32) -> Response {
    let Some((program, arguments)) = argv.split_first() else {
        let message = "empty command".to_owned();
        return Response::Error { id, message };
    };
    let spawned = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            return Response::Error {
                id,
                message: format!("{program}: {e}"),
            };
        }
    };
    let stdout = child.stdout.take().map(capture);
    let stderr = child.stderr.take().map(capture);
    let timeout = (timeout_ms != 0).then(|| Duration::from_millis(u64::from(timeout_ms)));
    let (status, timed_out) = match wait(&mut child, timeout) {
        Ok(result) => result,
        Err(e) => {
            return Response::Error {
                id,
                message: format!("{program}: {e}"),
            };
        }
    };
    // A killed command's children may still hold the pipes open; the
    // readers finish when they close them.
    let join =
        |h: Option<JoinHandle<(Vec<u8>, bool)>>| h.and_then(|h| h.join().ok()).unwrap_or_default();
    let (stdout, cut_out) = join(stdout);
    let (stderr, cut_err) = join(stderr);
    Response::Exited {
        id,
        status: status_code(status),
        stdout,
        stderr,
        truncated: cut_out || cut_err,
        timed_out,
    }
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
        Request::Run {
            id,
            argv,
            timeout_ms,
        } => (run(id, &argv, timeout_ms), false),
        Request::Shutdown { id } => (Response::ShuttingDown { id }, true),
    }
}

fn send(output: &mut impl Write, response: &Response) -> io::Result<()> {
    output.write_all(&frame(&response.encode()))?;
    output.flush()
}

/// Announces the agent, then serves requests from `input`, writing
/// responses to `output`, until the stream ends or a shutdown is requested.
/// Returns whether to power off.
fn serve(input: &mut impl Read, output: &mut impl Write) -> io::Result<bool> {
    send(output, &Response::Ready { version: VERSION })?;
    let mut deframer = Deframer::default();
    let mut buf = [0u8; 4096];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(false);
        }
        deframer.push(&buf[..n]);
        while let Some(payload) = deframer.next_payload() {
            let (response, power_off) = match Request::decode(&payload) {
                Ok(request) => handle(request),
                Err(e) => (
                    Response::Error {
                        id: id_of(&payload),
                        message: format!("bad request: {e}"),
                    },
                    false,
                ),
            };
            send(output, &response)?;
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

    fn exchange(stream: &[u8]) -> (Vec<Response>, bool) {
        let mut output = Vec::new();
        let power_off = serve(&mut &stream[..], &mut output).unwrap();
        let mut deframer = Deframer::default();
        deframer.push(&output);
        let mut responses = Vec::new();
        while let Some(payload) = deframer.next_payload() {
            responses.push(Response::decode(&payload).unwrap());
        }
        (responses, power_off)
    }

    fn requests(requests: &[Request]) -> Vec<u8> {
        requests.iter().flat_map(|r| frame(&r.encode())).collect()
    }

    #[cfg(unix)] // the tests that run commands need a Unix shell
    fn run_request(id: u32, argv: &[&str], timeout_ms: u32) -> Request {
        Request::Run {
            id,
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            timeout_ms,
        }
    }

    #[test]
    fn announces_itself_then_answers() {
        let (responses, power_off) = exchange(&requests(&[Request::Ping { id: 5 }]));
        assert_eq!(
            responses,
            [
                Response::Ready { version: VERSION },
                Response::Pong {
                    id: 5,
                    version: VERSION
                }
            ]
        );
        assert!(!power_off);
    }

    #[test]
    fn survives_garbage_and_answers_bad_requests_with_their_id() {
        let mut stream = b"^@^E stray echo".to_vec();
        stream.extend(frame(&[0xee, 6, 0, 0, 0])); // unknown type, ID 6
        stream.extend(frame(&[0xee])); // too short to hold an ID
        stream.extend(requests(&[Request::Ping { id: 7 }]));
        let (responses, _) = exchange(&stream);
        assert!(matches!(&responses[1], Response::Error { id: 6, .. }));
        assert!(matches!(&responses[2], Response::Error { id: 0, .. }));
        assert!(matches!(&responses[3], Response::Pong { id: 7, .. }));
    }

    #[cfg(unix)]
    #[test]
    fn runs_commands_and_reports_their_status() {
        let (responses, _) = exchange(&requests(&[
            run_request(1, &["sh", "-c", "echo out; echo err >&2; exit 3"], 0),
            run_request(2, &["sh", "-c", "kill -9 $$"], 0),
            run_request(3, &["/nonexistent/program"], 0),
            run_request(4, &[], 0),
        ]));
        assert_eq!(
            responses[1],
            Response::Exited {
                id: 1,
                status: 3,
                stdout: b"out\n".to_vec(),
                stderr: b"err\n".to_vec(),
                truncated: false,
                timed_out: false,
            }
        );
        assert!(matches!(
            responses[2],
            Response::Exited {
                id: 2,
                status: 137,
                ..
            }
        ));
        assert!(matches!(&responses[3], Response::Error { id: 3, .. }));
        assert!(matches!(&responses[4], Response::Error { id: 4, .. }));
    }

    #[cfg(unix)]
    #[test]
    fn caps_output_and_kills_commands_past_their_timeout() {
        let chatty = format!("head -c {} /dev/zero", 3 * OUTPUT_LIMIT);
        let (responses, _) = exchange(&requests(&[
            run_request(1, &["sh", "-c", &chatty], 0),
            run_request(2, &["sleep", "30"], 200),
        ]));
        let Response::Exited {
            stdout, truncated, ..
        } = &responses[1]
        else {
            panic!("{:?}", responses[1]);
        };
        assert_eq!(stdout.len(), OUTPUT_LIMIT);
        assert!(truncated);
        assert!(matches!(
            responses[2],
            Response::Exited {
                id: 2,
                status: 137,
                timed_out: true,
                ..
            }
        ));
    }

    #[test]
    fn stops_serving_after_shutdown() {
        let (responses, power_off) = exchange(&requests(&[
            Request::Shutdown { id: 9 },
            Request::Ping { id: 10 },
        ]));
        assert_eq!(responses[1..], [Response::ShuttingDown { id: 9 }]);
        assert!(power_off);
    }
}
