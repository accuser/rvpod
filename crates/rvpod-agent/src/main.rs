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
//! writes framed responses. Bytes that are not a valid frame are skipped,
//! so a corrupt frame costs one request, not the session.
//!
//! On Linux (the guest) it serves many requests at once, from one
//! event loop (the `linux` module): a command run with `Run` waits on a
//! worker thread, and interactive sessions, programs on pseudo-terminals,
//! stream their input and output through the loop within fixed windows.
//! Elsewhere (the tests under WebAssembly) it serves one request at a time
//! and has no sessions.
//!
//! A command's output is capped at
//! [`OUTPUT_LIMIT`](rvpod_agent_protocol::OUTPUT_LIMIT) per stream (the
//! rest is read and discarded, so the command never blocks on a full pipe),
//! and a command past its timeout is killed.
//!
//! It is built as a static riscv64 musl binary for the guest, and runs
//! natively too, which is how its tests drive it.

#[cfg(target_os = "linux")]
mod linux;

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(not(target_os = "linux"))]
use rvpod_agent_protocol::{Deframer, Request, VERSION, frame, id_of};
use rvpod_agent_protocol::{OUTPUT_LIMIT, RESEED_MAX, RESEED_MIN, Response};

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

/// The kernel's random-number device, which the agent writes fresh bytes to.
const URANDOM: &str = "/dev/urandom";

/// `RNDADDENTROPY` from `<linux/random.h>`: `_IOW('R', 0x03, int[2])`. It takes
/// a `struct rand_pool_info { int entropy_count; int buf_size; u32 buf[]; }`,
/// adds the bytes to the input pool and credits `entropy_count` bits.
#[cfg(target_os = "linux")]
const RNDADDENTROPY: u64 = 0x4008_5203;

/// `RNDRESEEDCRNG` from `<linux/random.h>`: `_IO('R', 0x07)`. It makes the
/// kernel's generator reseed from the input pool now.
#[cfg(target_os = "linux")]
const RNDRESEEDCRNG: u64 = 0x5207;

/// Adds `entropy` to the kernel's pool through `device` (a file opened for
/// writing): credited, then a forced reseed, if the kernel lets this process
/// do so. Returns whether the bytes were credited and whether the generator
/// was reseeded. If the ioctls are not there or not allowed, the bytes are
/// written to the device instead, which mixes them into the pool without
/// credit, and nothing is claimed beyond that.
#[cfg(target_os = "linux")]
fn add_entropy(device: &std::fs::File, entropy: &[u8]) -> io::Result<(bool, bool)> {
    use std::os::fd::AsRawFd;

    let fd = device.as_raw_fd();
    // The struct, as bytes: two native ints, then the data. RESEED_MAX bytes
    // fit an int count many times over.
    let bits = i32::try_from(entropy.len() * 8).unwrap_or(i32::MAX);
    let mut pool = Vec::with_capacity(8 + entropy.len());
    pool.extend_from_slice(&bits.to_ne_bytes());
    pool.extend_from_slice(&(entropy.len() as i32).to_ne_bytes());
    pool.extend_from_slice(entropy);
    // SAFETY: `fd` is open for the call, and `pool` is a `rand_pool_info`
    // whose `buf_size` is the number of data bytes after its header.
    let credited = unsafe { libc::ioctl(fd, RNDADDENTROPY as _, pool.as_ptr()) } == 0;
    if !credited {
        // Without credit, but mixed in all the same.
        (&*device).write_all(entropy)?;
    }
    // After the bytes are in: with them credited, the kernel is ready to
    // reseed from them (before it, it may say it has too little to).
    // SAFETY: this ioctl takes no argument.
    let reseeded = unsafe { libc::ioctl(fd, RNDRESEEDCRNG as _) } == 0;
    Ok((credited, reseeded))
}

/// Where the ioctls do not exist, writing is all there is.
#[cfg(not(target_os = "linux"))]
fn add_entropy(mut device: &std::fs::File, entropy: &[u8]) -> io::Result<(bool, bool)> {
    device.write_all(entropy)?;
    Ok((false, false))
}

/// Carries out a [`Request::Reseed`] through `device`.
fn reseed(id: u32, entropy: &[u8], device: &str) -> Response {
    if !(RESEED_MIN..=RESEED_MAX).contains(&entropy.len()) {
        return Response::Error {
            id,
            message: format!(
                "reseed needs {RESEED_MIN} to {RESEED_MAX} bytes, not {}",
                entropy.len()
            ),
        };
    }
    let result = OpenOptions::new()
        .write(true)
        .open(device)
        .and_then(|file| add_entropy(&file, entropy));
    match result {
        Ok((credited, reseeded)) => Response::Reseeded {
            id,
            credited,
            reseeded,
        },
        Err(e) => Response::Error {
            id,
            message: format!("{device}: {e}"),
        },
    }
}

/// Carries out one request, without sessions. Returns the response and
/// whether to power off after sending it.
#[cfg(not(target_os = "linux"))]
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
        Request::Reseed { id, entropy } => (reseed(id, &entropy, URANDOM), false),
        Request::Shutdown { id } => (Response::ShuttingDown { id }, true),
        other => (
            Response::Error {
                id: other.id(),
                message: "sessions and containers need Linux".to_owned(),
            },
            false,
        ),
    }
}

#[cfg(not(target_os = "linux"))]
fn send(output: &mut impl Write, response: &Response) -> io::Result<()> {
    output.write_all(&frame(&response.encode()))?;
    output.flush()
}

/// Announces the agent, then serves requests from `input`, writing
/// responses to `output`, one at a time, until the stream ends or a
/// shutdown is requested. Returns whether to power off.
#[cfg(not(target_os = "linux"))]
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
    let channel = match opened {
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
    #[cfg(target_os = "linux")]
    let served = linux::serve(channel.into());
    #[cfg(not(target_os = "linux"))]
    let served = {
        let mut channel = channel;
        let mut writer = match channel.try_clone() {
            Ok(file) => file,
            Err(e) => {
                eprintln!("rvpod-agent: {port}: {e}");
                return ExitCode::FAILURE;
            }
        };
        serve(&mut channel, &mut writer)
    };
    match served {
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
    use rvpod_agent_protocol::{Deframer, Request, VERSION, frame};

    /// Sends `stream` to a fresh agent, collects its responses until there
    /// are `count` (the agent's `Ready` included), and returns them with
    /// whether the agent asked to power off.
    #[cfg(target_os = "linux")]
    fn exchange(stream: &[u8], count: usize) -> (Vec<Response>, bool) {
        use std::os::unix::net::UnixStream;
        let (mut host, agent) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let server = thread::spawn(move || linux::serve(agent.into()));
        host.write_all(stream).unwrap();
        let mut deframer = Deframer::default();
        let mut responses = Vec::new();
        let mut buf = [0u8; 4096];
        while responses.len() < count {
            let n = match host.read(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => other.unwrap(),
            };
            assert!(n > 0, "the agent hung up after {responses:?}");
            deframer.push(&buf[..n]);
            while let Some(payload) = deframer.next_payload() {
                responses.push(Response::decode(&payload).unwrap());
            }
        }
        drop(host);
        (responses, server.join().unwrap().unwrap())
    }

    #[cfg(not(target_os = "linux"))]
    fn exchange(stream: &[u8], _count: usize) -> (Vec<Response>, bool) {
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

    /// The response with this ID: commands run at once on Linux, so their
    /// answers come in the order they finish.
    #[cfg(unix)]
    fn answer(responses: &[Response], id: u32) -> &Response {
        responses
            .iter()
            .find(|r| r.id() == id)
            .unwrap_or_else(|| panic!("no response with ID {id} in {responses:?}"))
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
        let (responses, power_off) = exchange(&requests(&[Request::Ping { id: 5 }]), 2);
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
        let (responses, _) = exchange(&stream, 4);
        assert!(matches!(&responses[1], Response::Error { id: 6, .. }));
        assert!(matches!(&responses[2], Response::Error { id: 0, .. }));
        assert!(matches!(&responses[3], Response::Pong { id: 7, .. }));
    }

    #[cfg(unix)]
    #[test]
    fn runs_commands_and_reports_their_status() {
        let (responses, _) = exchange(
            &requests(&[
                run_request(1, &["sh", "-c", "echo out; echo err >&2; exit 3"], 0),
                run_request(2, &["sh", "-c", "kill -9 $$"], 0),
                run_request(3, &["/nonexistent/program"], 0),
                run_request(4, &[], 0),
            ]),
            5,
        );
        assert_eq!(
            *answer(&responses, 1),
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
            answer(&responses, 2),
            Response::Exited {
                id: 2,
                status: 137,
                ..
            }
        ));
        assert!(matches!(
            answer(&responses, 3),
            Response::Error { id: 3, .. }
        ));
        assert!(matches!(
            answer(&responses, 4),
            Response::Error { id: 4, .. }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn caps_output_and_kills_commands_past_their_timeout() {
        let chatty = format!("head -c {} /dev/zero", 3 * OUTPUT_LIMIT);
        let (responses, _) = exchange(
            &requests(&[
                run_request(1, &["sh", "-c", &chatty], 0),
                run_request(2, &["sleep", "30"], 200),
            ]),
            3,
        );
        let Response::Exited {
            stdout, truncated, ..
        } = answer(&responses, 1)
        else {
            panic!("{:?}", answer(&responses, 1));
        };
        assert_eq!(stdout.len(), OUTPUT_LIMIT);
        assert!(truncated);
        assert!(matches!(
            answer(&responses, 2),
            Response::Exited {
                id: 2,
                status: 137,
                timed_out: true,
                ..
            }
        ));
    }

    #[test]
    fn reseed_checks_its_input_before_touching_the_kernel() {
        for len in [0, RESEED_MIN - 1, RESEED_MAX + 1] {
            // A device that does not exist: the length is refused first.
            let response = reseed(3, &vec![1; len], "/nonexistent/urandom");
            let Response::Error { id: 3, message } = response else {
                panic!("{response:?}");
            };
            assert!(message.contains("needs"), "{message}");
        }
        let response = reseed(4, &[1; RESEED_MIN], "/nonexistent/urandom");
        assert!(matches!(response, Response::Error { id: 4, .. }));
    }

    #[cfg(unix)]
    #[test]
    fn reseed_writes_the_bytes_when_the_device_has_no_ioctls() {
        // A plain file stands in for /dev/urandom: the ioctls fail (so
        // nothing is claimed) and the bytes are written to it.
        let path = std::env::temp_dir().join(format!("rvpod-reseed-{}", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        let entropy: Vec<u8> = (0..64).collect();
        let response = reseed(8, &entropy, path.to_str().unwrap());
        let written = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            response,
            Response::Reseeded {
                id: 8,
                credited: false,
                reseeded: false
            }
        );
        assert_eq!(written, entropy);
    }

    #[test]
    fn stops_serving_after_shutdown() {
        let (responses, power_off) = exchange(
            &requests(&[Request::Shutdown { id: 9 }, Request::Ping { id: 10 }]),
            2,
        );
        assert_eq!(responses[1..], [Response::ShuttingDown { id: 9 }]);
        assert!(power_off);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn sessions_need_linux() {
        let (responses, _) = exchange(
            &requests(&[Request::Spawn {
                id: 1,
                argv: vec!["sh".to_owned()],
                env: vec![],
                rows: 24,
                cols: 80,
            }]),
            2,
        );
        assert!(matches!(&responses[1], Response::Error { id: 1, .. }));
    }
}
