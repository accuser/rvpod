//! The agent's event loop on Linux: sessions on pseudo-terminals, and
//! requests served concurrently.
//!
//! One thread waits in `poll(2)` on the host channel, on every session's
//! terminal and on a descriptor for every session's program (a pidfd, which
//! becomes readable when the program exits), and on a pipe that `Run`
//! worker threads write to when they have a result. Nothing in the loop
//! blocks: every descriptor is non-blocking, and writes that do not fit are
//! queued.
//!
//! Memory is bounded by construction. A session's output is read only while
//! the host has granted it window ([`SESSION_WINDOW`]) and the agent's own
//! queue to the host is short; its input is held only up to the same
//! window. Each pass of the loop reads at most one chunk from each session,
//! starting from a different one each time, so a program that never stops
//! writing cannot crowd out the rest.

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use rvpod_agent_protocol::{
    Deframer, MAX_SESSIONS, OUTPUT_CHUNK, Request, Response, SESSION_WINDOW, VERSION, frame, id_of,
};

use crate::{URANDOM, reseed, run, status_code};

/// Output queued for the host beyond which no session's terminal is read.
/// Responses to requests are queued regardless: they are bounded by the
/// requests the host makes.
const OUT_HIGH: usize = 256 << 10;

/// How long after a session's program has exited its terminal is given to
/// report the end of its output. The kernel signals the end (`EIO`) once
/// the last user of the terminal's far side closes it, but a program's
/// children may keep it open for ever; the session must end all the same.
const EXIT_GRACE: Duration = Duration::from_millis(100);

/// The longest a `crun` helper (`state`, `kill`, `delete`) may take.
const CRUN_TIMEOUT_MS: u32 = 30_000;

/// The longest a container's cleanup after a signal may take. A same-named
/// container can be started once `SessionExited` is sent, which waits for it.
const CLEANUP_TIMEOUT_MS: u32 = 10_000;

/// The longest each container's deletion may take when the host has gone.
/// They run in parallel, so this bounds the whole.
const END_TIMEOUT_MS: u32 = 5_000;

/// The most `Run`s and `crun` helpers in flight at once. Each holds up to
/// two [`rvpod_agent_protocol::OUTPUT_LIMIT`] buffers.
const MAX_JOBS: usize = 8;

/// How often to look for an exited program when the kernel has no pidfds.
const NO_PIDFD_TICK_MS: i32 = 25;

/// The longest a shutdown waits for the host to take the last responses.
const FLUSH_LIMIT: Duration = Duration::from_secs(5);

fn os_error() -> io::Error {
    io::Error::last_os_error()
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is a descriptor the caller owns; these calls only read and
    // set its status flags.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(os_error());
        }
    }
    Ok(())
}

/// A non-blocking read into `buf`: `Ok(None)` if nothing is there yet.
fn read_some(fd: RawFd, buf: &mut [u8]) -> io::Result<Option<usize>> {
    loop {
        // SAFETY: `buf` is valid for `buf.len()` bytes of writes.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(Some(n as usize));
        }
        let e = os_error();
        match e.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(e),
        }
    }
}

/// A non-blocking write: how many bytes went (0 if the descriptor is full).
fn write_some(fd: RawFd, data: &[u8]) -> io::Result<usize> {
    loop {
        // SAFETY: `data` is valid for `data.len()` bytes of reads.
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = os_error();
        match e.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Ok(0),
            _ => return Err(e),
        }
    }
}

/// The host channel and what is queued to send on it.
struct Link {
    fd: OwnedFd,
    queue: Vec<u8>,
    sent: usize,
}

impl Link {
    fn send(&mut self, response: &Response) {
        self.queue.extend_from_slice(&frame(&response.encode()));
    }

    fn pending(&self) -> usize {
        self.queue.len() - self.sent
    }

    /// Writes as much of the queue as the channel takes now.
    fn flush(&mut self) -> io::Result<()> {
        while self.pending() > 0 {
            let n = write_some(self.fd.as_raw_fd(), &self.queue[self.sent..])?;
            if n == 0 {
                break;
            }
            self.sent += n;
        }
        if self.sent == self.queue.len() {
            self.queue.clear();
            self.sent = 0;
        } else if self.sent >= 64 << 10 {
            self.queue.drain(..self.sent);
            self.sent = 0;
        }
        Ok(())
    }
}

/// What a worker thread hands back to the loop.
enum Done {
    /// The response to a request.
    Reply(Response),
    /// The cleanup of a signalled container session has finished.
    Cleaned(u32),
}

/// Gives a job's slot back when dropped, so that a worker which panics does
/// not keep it for ever.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Worker threads for the requests that wait on a program (`Run` and the
/// `crun` helpers), which hand their result back to the loop.
struct Jobs {
    results: Receiver<Done>,
    sender: Sender<Done>,
    /// The write end of the pipe the loop polls, so a result wakes it.
    wake_write: Arc<OwnedFd>,
    wake_read: OwnedFd,
    running: Arc<AtomicUsize>,
}

impl Jobs {
    fn new() -> io::Result<Self> {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe2` returns.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
            return Err(os_error());
        }
        // SAFETY: `pipe2` just made these descriptors, and nothing else has them.
        let (wake_read, wake_write) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let (sender, results) = channel();
        Ok(Self {
            results,
            sender,
            wake_write: Arc::new(wake_write),
            wake_read,
            running: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn deliver(sender: &Sender<Done>, wake: &OwnedFd, done: Done) {
        let _ = sender.send(done);
        // A full pipe already says "wake up".
        let _ = write_some(wake.as_raw_fd(), &[1]);
    }

    /// Runs `work`, the answer to request `id`, on a thread. Returns false,
    /// without running it, if too many are in flight. A worker that panics
    /// still gives its slot back, and the host gets an `Error` for its
    /// request.
    fn spawn(&self, id: u32, work: impl FnOnce() -> Response + Send + 'static) -> bool {
        if self.running.fetch_add(1, Ordering::SeqCst) >= MAX_JOBS {
            self.running.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        let slot = Slot(Arc::clone(&self.running));
        let sender = self.sender.clone();
        let wake = Arc::clone(&self.wake_write);
        thread::spawn(move || {
            let _slot = slot;
            let response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or_else(|_| Response::Error {
                    id,
                    message: "the agent's worker failed".to_owned(),
                });
            Self::deliver(&sender, &wake, Done::Reply(response));
        });
        true
    }

    /// Runs the deletion of a signalled container session's container on a
    /// thread of its own, outside the limit on jobs: it must not wait behind
    /// the host's commands, or be refused for want of a slot.
    fn spawn_cleanup(&self, session: u32, crun: String, name: String) {
        let sender = self.sender.clone();
        let wake = Arc::clone(&self.wake_write);
        thread::spawn(move || {
            let argv = [crun, "delete".into(), "--force".into(), name];
            let _ = run(0, &argv, CLEANUP_TIMEOUT_MS);
            Self::deliver(&sender, &wake, Done::Cleaned(session));
        });
    }

    /// Everything the workers have finished.
    fn take(&self) -> Vec<Done> {
        let mut scratch = [0u8; 64];
        while matches!(read_some(self.wake_read.as_raw_fd(), &mut scratch), Ok(Some(n)) if n > 0) {}
        self.results.try_iter().collect()
    }
}

/// A program running on a pseudo-terminal.
#[allow(clippy::struct_excessive_bools)] // independent flags of one state machine
struct Session {
    child: Child,
    /// The terminal's controlling side; `None` after a hang-up.
    master: Option<OwnedFd>,
    /// Becomes readable when the program exits (`None` if the kernel has no
    /// pidfds, which makes the loop look on a timer instead).
    pidfd: Option<OwnedFd>,
    /// The container this session runs, if it is one.
    container: Option<String>,
    /// How many more output bytes the host will take.
    credit: u32,
    /// Input the host has sent that the terminal has not yet taken.
    input: Vec<u8>,
    /// Type the end-of-file character once the input is written.
    eof_pending: bool,
    /// The terminal has said it has no more output, or was hung up.
    ended: bool,
    /// The last read found nothing, and no read has been skipped, or found
    /// data, since: only then is it known that nothing is left unread.
    drained: bool,
    /// A container's `crun` has yet to be told the terminal's size: it
    /// copies the size to the container's terminal only on `SIGWINCH`, and
    /// the size set before it started raises none.
    winch_pending: bool,
    /// The program's status, and when it was found out.
    exit: Option<(i32, Instant)>,
    /// Its container is being deleted after a signal ended `crun`; the
    /// session ends when that is done.
    cleaning: bool,
}

impl Session {
    fn master_fd(&self) -> Option<RawFd> {
        self.master.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Whether the loop should wait for output from this session.
    fn wants_output(&self, link_pending: usize) -> bool {
        self.master.is_some() && !self.ended && self.credit > 0 && link_pending < OUT_HIGH
    }

    /// Whether the end of the session's output has been reached: the
    /// terminal said so, or the program has been gone a while and the
    /// terminal has nothing left to read.
    fn output_done(&self) -> bool {
        if self.ended || self.master.is_none() {
            return true;
        }
        self.exit
            .is_some_and(|(_, at)| self.drained && at.elapsed() >= EXIT_GRACE)
    }
}

/// Opens a pseudo-terminal of the given size: the controlling side and the
/// name of the other.
fn open_terminal(rows: u16, cols: u16) -> io::Result<(OwnedFd, OwnedFd)> {
    // SAFETY: plain libc calls; the descriptor is wrapped as soon as it exists.
    let master = unsafe {
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(os_error());
        }
        OwnedFd::from_raw_fd(fd)
    };
    // SAFETY: `master` is an open pseudo-terminal master.
    if unsafe { libc::grantpt(master.as_raw_fd()) } < 0
        || unsafe { libc::unlockpt(master.as_raw_fd()) } < 0
    {
        return Err(os_error());
    }
    let mut name = [0 as libc::c_char; 128];
    // SAFETY: `name` has room for the length given.
    let err = unsafe { libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()) };
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err));
    }
    // SAFETY: `ptsname_r` wrote a NUL-terminated string.
    let path = unsafe { CStr::from_ptr(name.as_ptr()) }.to_string_lossy();
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(&*path)?;
    set_size(master.as_raw_fd(), rows, cols)?;
    Ok((master, slave.into()))
}

fn set_size(fd: RawFd, rows: u16, cols: u16) -> io::Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `size` is a `winsize`, which is what this ioctl reads.
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &raw const size) } < 0 {
        return Err(os_error());
    }
    Ok(())
}

/// The terminal's end-of-file character (`^D` unless it was changed).
fn eof_char(fd: RawFd) -> u8 {
    // SAFETY: `termios` is plain data, and `tcgetattr` fills it in.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &raw mut t) == 0 && t.c_cc[libc::VEOF] != 0 {
            return t.c_cc[libc::VEOF];
        }
    }
    4
}

fn pidfd_open(pid: u32) -> Option<OwnedFd> {
    // SAFETY: `pidfd_open` takes a pid and flags and returns a descriptor
    // (or -1), which nothing else owns.
    unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, 0);
        (fd >= 0).then(|| OwnedFd::from_raw_fd(fd as RawFd))
    }
}

/// Whether `name` is safe to hand `crun` as a container name: short, and
/// not something it could take for an option or a path.
fn valid_container_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// The state of the agent: the host channel, the sessions and the workers.
struct Agent {
    link: Link,
    jobs: Jobs,
    sessions: BTreeMap<u32, Session>,
    next_session: u32,
    /// Where the pass of the loop that reads terminals starts, so that
    /// each session gets the first turn in rotation.
    turn: usize,
    power_off: bool,
    /// The OCI runtime to run (`crun`; a test can name another).
    crun: String,
    /// How many times the loop has woken, for the tests.
    wakeups: Arc<AtomicU64>,
}

impl Agent {
    fn error(&mut self, id: u32, message: impl Into<String>) {
        self.link.send(&Response::Error {
            id,
            message: message.into(),
        });
    }

    #[allow(clippy::too_many_lines)] // one arm for each request
    fn handle(&mut self, request: Request) {
        match request {
            Request::Ping { id } => self.link.send(&Response::Pong {
                id,
                version: VERSION,
            }),
            Request::Run {
                id,
                argv,
                timeout_ms,
            } => self.job(id, move || run(id, &argv, timeout_ms)),
            Request::Reseed { id, entropy } => {
                let response = reseed(id, &entropy, URANDOM);
                self.link.send(&response);
            }
            Request::Shutdown { id } => {
                self.link.send(&Response::ShuttingDown { id });
                self.power_off = true;
            }
            Request::Spawn {
                id,
                argv,
                env,
                rows,
                cols,
            } => self.spawn(id, &argv, &env, rows, cols, None),
            Request::Container {
                id,
                name,
                bundle,
                rows,
                cols,
            } => {
                if !valid_container_name(&name) {
                    return self.error(id, format!("bad container name {name:?}"));
                }
                let argv =
                    [self.crun.as_str(), "run", "--bundle", &bundle, &name].map(str::to_owned);
                self.spawn(id, &argv, &[], rows, cols, Some(name));
            }
            Request::Input { id, session, data } => self.input(id, session, &data),
            Request::OutputTaken { session, bytes } => {
                if let Some(s) = self.sessions.get_mut(&session) {
                    s.credit = s.credit.saturating_add(bytes).min(SESSION_WINDOW);
                }
            }
            Request::Resize {
                id,
                session,
                rows,
                cols,
            } => match self.live_master(session) {
                Ok(fd) => match set_size(fd, rows, cols) {
                    Ok(()) => self.link.send(&Response::Done { id }),
                    Err(e) => self.error(id, format!("resize: {e}")),
                },
                Err(message) => self.error(id, message),
            },
            Request::CloseInput { id, session } => match self.live_master(session) {
                Ok(_) => {
                    if let Some(s) = self.sessions.get_mut(&session) {
                        s.eof_pending = true;
                    }
                    self.link.send(&Response::Done { id });
                }
                Err(message) => self.error(id, message),
            },
            Request::Signal {
                id,
                session,
                signal,
            } => match self.sessions.get(&session) {
                Some(s) if s.exit.is_none() => {
                    // SAFETY: `kill` takes a pid and a signal number.
                    let rc = unsafe { libc::kill(s.child.id() as libc::pid_t, signal as _) };
                    if rc == 0 {
                        self.link.send(&Response::Done { id });
                    } else {
                        let e = os_error();
                        self.error(id, format!("signal {signal}: {e}"));
                    }
                }
                Some(_) => self.error(id, format!("session {session} has ended")),
                None => self.error(id, format!("no session {session}")),
            },
            Request::Hangup { id, session } => match self.sessions.get_mut(&session) {
                Some(s) => {
                    // Closing the terminal makes the kernel hang up its
                    // foreground process group.
                    s.master = None;
                    s.input.clear();
                    s.eof_pending = false;
                    self.link.send(&Response::Done { id });
                }
                None => self.error(id, format!("no session {session}")),
            },
            Request::ContainerState { id, name } => {
                self.crun(id, &name, |n| vec!["state".into(), n]);
            }
            Request::ContainerKill { id, name, signal } => self.crun(id, &name, move |n| {
                vec!["kill".into(), n, signal.to_string()]
            }),
            Request::ContainerDelete { id, name, force } => self.crun(id, &name, move |n| {
                let mut argv = vec!["delete".to_owned()];
                if force {
                    argv.push("--force".into());
                }
                argv.push(n);
                argv
            }),
        }
    }

    /// Hands `work` to a worker thread, or says there are too many.
    fn job(&mut self, id: u32, work: impl FnOnce() -> Response + Send + 'static) {
        if !self.jobs.spawn(id, work) {
            self.error(id, "too many commands running");
        }
    }

    /// Runs `crun` with the arguments `args` builds from the container's name.
    fn crun(&mut self, id: u32, name: &str, build: impl FnOnce(String) -> Vec<String>) {
        if !valid_container_name(name) {
            return self.error(id, format!("bad container name {name:?}"));
        }
        let mut argv = vec![self.crun.clone()];
        argv.extend(build(name.to_owned()));
        self.job(id, move || run(id, &argv, CRUN_TIMEOUT_MS));
    }

    /// The terminal of a session that has one.
    fn live_master(&self, session: u32) -> Result<RawFd, String> {
        let s = self
            .sessions
            .get(&session)
            .ok_or_else(|| format!("no session {session}"))?;
        s.master_fd()
            .ok_or_else(|| format!("session {session} was hung up"))
    }

    fn spawn(
        &mut self,
        id: u32,
        argv: &[String],
        env: &[String],
        rows: u16,
        cols: u16,
        container: Option<String>,
    ) {
        if self.sessions.len() >= MAX_SESSIONS {
            return self.error(id, format!("at most {MAX_SESSIONS} sessions at once"));
        }
        let Some((program, arguments)) = argv.split_first() else {
            return self.error(id, "empty command");
        };
        let container_session = container.is_some();
        match start(program, arguments, env, rows, cols, container_session) {
            Ok((child, master)) => {
                let session = self.next_session;
                self.next_session += 1;
                let pidfd = pidfd_open(child.id());
                self.sessions.insert(
                    session,
                    Session {
                        child,
                        master: Some(master),
                        pidfd,
                        container,
                        credit: SESSION_WINDOW,
                        input: Vec::new(),
                        eof_pending: false,
                        ended: false,
                        drained: false,
                        winch_pending: container_session,
                        exit: None,
                        cleaning: false,
                    },
                );
                self.link.send(&Response::Started { id, session });
            }
            Err(e) => self.error(id, format!("{program}: {e}")),
        }
    }

    fn input(&mut self, id: u32, session: u32, data: &[u8]) {
        let Some(s) = self.sessions.get_mut(&session) else {
            return self.error(id, format!("no session {session}"));
        };
        if s.master.is_none() {
            return self.error(id, format!("session {session} was hung up"));
        }
        if s.input.len() + data.len() > SESSION_WINDOW as usize {
            return self.error(id, format!("input over the {SESSION_WINDOW} byte window"));
        }
        s.input.extend_from_slice(data);
    }

    /// Writes each session's queued input to its terminal, and tells the
    /// host how much was taken.
    fn pump_input(&mut self) {
        for (&session, s) in &mut self.sessions {
            let Some(fd) = s.master_fd() else { continue };
            let mut taken = 0usize;
            let mut failed = false;
            while taken < s.input.len() {
                match write_some(fd, &s.input[taken..]) {
                    Ok(0) => break,
                    Ok(n) => taken += n,
                    Err(_) => {
                        // The program's end of the terminal is gone: what is
                        // left can never be delivered, so release it.
                        taken = s.input.len();
                        failed = true;
                    }
                }
            }
            s.input.drain(..taken);
            if taken > 0 {
                self.link.send(&Response::InputTaken {
                    session,
                    bytes: taken as u32,
                });
            }
            if s.input.is_empty() && s.eof_pending && !failed {
                s.eof_pending = false;
                // The terminal may be full; if so, the character is dropped,
                // as a keystroke into a full buffer would be.
                let _ = write_some(fd, &[eof_char(fd)]);
            }
        }
    }

    /// Reads one chunk from each session that may be read, in rotation.
    fn pump_output(&mut self) {
        let ids: Vec<u32> = self.sessions.keys().copied().collect();
        if ids.is_empty() {
            return;
        }
        let start = self.turn % ids.len();
        self.turn = self.turn.wrapping_add(1);
        let mut buf = [0u8; OUTPUT_CHUNK];
        for k in 0..ids.len() {
            let session = ids[(start + k) % ids.len()];
            let pending = self.link.pending();
            let Some(s) = self.sessions.get_mut(&session) else {
                continue;
            };
            if !s.wants_output(pending) {
                // Not read now, so it may have written since the last read
                // that found nothing.
                s.drained = false;
                continue;
            }
            let Some(fd) = s.master_fd() else { continue };
            let room = (s.credit as usize).min(OUTPUT_CHUNK);
            match read_some(fd, &mut buf[..room]) {
                Ok(Some(n)) if n > 0 => {
                    s.drained = false;
                    s.credit -= n as u32;
                    if s.winch_pending {
                        // The container's first output has come through
                        // crun's terminal proxy, so crun is running it and
                        // handles `SIGWINCH`: nudge it to copy the size.
                        // Nothing earlier is reliable, and no delay is
                        // needed.
                        s.winch_pending = false;
                        // SAFETY: `kill` takes a pid and a signal number.
                        unsafe { libc::kill(s.child.id() as libc::pid_t, libc::SIGWINCH) };
                    }
                    self.link.send(&Response::Output {
                        session,
                        data: buf[..n].to_vec(),
                    });
                }
                Ok(None) => s.drained = true,
                // End of file, or `EIO`: nothing has the terminal open now.
                Ok(Some(_)) | Err(_) => s.ended = true,
            }
        }
    }

    /// Notes which programs have exited, and ends the sessions whose output
    /// is all sent (and whose container, if a signal ended `crun`, is gone).
    fn reap(&mut self) {
        let mut finished = Vec::new();
        for (&session, s) in &mut self.sessions {
            if s.exit.is_none()
                && let Ok(Some(status)) = s.child.try_wait()
            {
                s.exit = Some((status_code(status), Instant::now()));
                // Output seen as drained before the exit says nothing about
                // what the program wrote last: read again first.
                s.drained = false;
                // `crun run` normally deletes its container as it exits;
                // one that a signal ended has not had the chance. The
                // session ends once the container is gone, so that the host
                // can start another of the same name straight after.
                if let (Some(name), true) = (&s.container, status.code().is_none()) {
                    s.cleaning = true;
                    self.jobs
                        .spawn_cleanup(session, self.crun.clone(), name.clone());
                }
            }
            if let Some((status, _)) = s.exit
                && s.output_done()
                && !s.cleaning
            {
                finished.push((session, status));
            }
        }
        for (session, status) in finished {
            self.sessions.remove(&session);
            self.link.send(&Response::SessionExited { session, status });
        }
    }

    /// The poll timeout: how long until something needs looking at that no
    /// descriptor will announce.
    fn timeout_ms(&self) -> i32 {
        let pending = self.link.pending();
        let mut timeout = -1i32;
        let mut lower = |ms: i32| {
            if timeout < 0 || ms < timeout {
                timeout = ms;
            }
        };
        for s in self.sessions.values() {
            match s.exit {
                None if s.pidfd.is_none() => lower(NO_PIDFD_TICK_MS),
                Some((_, at)) if !s.output_done() => {
                    let left = EXIT_GRACE.saturating_sub(at.elapsed());
                    if !left.is_zero() {
                        lower(i32::try_from(left.as_millis()).unwrap_or(1).max(1));
                    } else if s.wants_output(pending) && !s.drained {
                        // One more read will say whether anything is left.
                        lower(0);
                    }
                    // Otherwise the session waits for the host's
                    // `OutputTaken`, a writable link or its cleanup, each of
                    // which wakes the loop: no timer, or it would spin.
                }
                _ => {}
            }
        }
        timeout
    }

    /// Takes in what the worker threads have finished.
    fn collect_jobs(&mut self) {
        for done in self.jobs.take() {
            match done {
                Done::Reply(response) => self.link.send(&response),
                Done::Cleaned(session) => {
                    if let Some(s) = self.sessions.get_mut(&session) {
                        s.cleaning = false;
                    }
                }
            }
        }
    }

    /// Flushes the queue to the host. Returns true if the host has gone (it
    /// closed its end with output still queued, as good as the end of the
    /// stream), after ending its sessions.
    fn flush_link(&mut self) -> io::Result<bool> {
        match self.link.flush() {
            Ok(()) => Ok(false),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) =>
            {
                self.end_sessions();
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    /// Runs the loop until the host goes away or asks for a shutdown.
    fn serve(&mut self) -> io::Result<bool> {
        let mut frames = Deframer::default();
        let mut buf = [0u8; 4096];
        self.link.send(&Response::Ready { version: VERSION });
        loop {
            if self.flush_link()? {
                return Ok(false);
            }
            if self.power_off {
                self.drain_link();
                return Ok(true);
            }

            let mut polls = vec![
                libc::pollfd {
                    fd: self.link.fd.as_raw_fd(),
                    events: libc::POLLIN
                        | if self.link.pending() > 0 {
                            libc::POLLOUT
                        } else {
                            0
                        },
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.jobs.wake_read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let pending = self.link.pending();
            for s in self.sessions.values() {
                let mut events = 0;
                if s.wants_output(pending) {
                    events |= libc::POLLIN;
                }
                if !s.input.is_empty() {
                    events |= libc::POLLOUT;
                }
                if let (Some(fd), true) = (s.master_fd(), events != 0) {
                    polls.push(libc::pollfd {
                        fd,
                        events,
                        revents: 0,
                    });
                }
                // Only while it runs: after the exit it stays readable.
                if let (Some(fd), None) = (&s.pidfd, s.exit) {
                    polls.push(libc::pollfd {
                        fd: fd.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
            }
            // SAFETY: `polls` is a valid array of `pollfd`s of the length given.
            let rc = unsafe {
                libc::poll(
                    polls.as_mut_ptr(),
                    polls.len() as libc::nfds_t,
                    self.timeout_ms(),
                )
            };
            if rc < 0 {
                let e = os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }

            self.wakeups.fetch_add(1, Ordering::Relaxed);
            self.collect_jobs();
            // Requests, a few reads' worth at a time so that a flood of them
            // does not starve the sessions.
            for _ in 0..4 {
                match read_some(self.link.fd.as_raw_fd(), &mut buf) {
                    Ok(Some(0)) => {
                        self.end_sessions();
                        return Ok(false);
                    }
                    Ok(Some(n)) => frames.push(&buf[..n]),
                    Ok(None) => break,
                    Err(e) => return Err(e),
                }
                while let Some(payload) = frames.next_payload() {
                    match Request::decode(&payload) {
                        Ok(request) => self.handle(request),
                        Err(e) => self.error(id_of(&payload), format!("bad request: {e}")),
                    }
                    if self.power_off {
                        break;
                    }
                }
            }
            self.pump_input();
            self.pump_output();
            self.reap();
        }
    }

    /// Gives the host a chance to take the last responses before power-off.
    fn drain_link(&mut self) {
        let deadline = Instant::now() + FLUSH_LIMIT;
        while self.link.pending() > 0 && Instant::now() < deadline {
            let mut poll = libc::pollfd {
                fd: self.link.fd.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: one valid `pollfd`.
            unsafe { libc::poll(&raw mut poll, 1, 100) };
            if self.link.flush().is_err() {
                return;
            }
        }
    }

    /// The host has gone: end its sessions rather than leave them running
    /// with nobody to read them. Their containers are deleted in parallel,
    /// each within [`END_TIMEOUT_MS`], so this is bounded by that.
    fn end_sessions(&mut self) {
        for s in self.sessions.values() {
            // SAFETY: `kill` with a negative pid signals the process group,
            // which a session's program leads.
            unsafe { libc::kill(-(s.child.id() as libc::pid_t), libc::SIGKILL) };
        }
        let crun = &self.crun;
        thread::scope(|scope| {
            for name in self.sessions.values().filter_map(|s| s.container.as_ref()) {
                scope.spawn(move || {
                    let argv = [crun.as_str(), "delete", "--force", name].map(str::to_owned);
                    let _ = run(0, &argv, END_TIMEOUT_MS);
                });
            }
        });
        for s in self.sessions.values_mut() {
            let _ = s.child.wait();
        }
        self.sessions.clear();
    }
}

/// Starts `program` as the leader of a new session on a new terminal.
fn start(
    program: &str,
    arguments: &[String],
    env: &[String],
    rows: u16,
    cols: u16,
    container: bool,
) -> io::Result<(Child, OwnedFd)> {
    let (master, slave) = open_terminal(rows, cols)?;
    let mut command = Command::new(program);
    command.args(arguments);
    if !container {
        // The kernel gives init TERM=linux, which is not what a host's
        // terminal emulator is; `env` can say otherwise.
        command.env("TERM", "xterm-256color");
    }
    for entry in env {
        let (name, value) = entry.split_once('=').unwrap_or((entry, ""));
        command.env(name, value);
    }
    if !container {
        // A shell is more useful in the user's home than at the root.
        if let Some(home) = std::env::var_os("HOME").filter(|h| std::path::Path::new(h).is_dir()) {
            command.current_dir(home);
        }
    }
    command
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: the closure runs in the forked child before `exec`, and calls
    // only `setsid` and `ioctl`, which are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(os_error());
            }
            // Standard input is the terminal: make it the controlling one.
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    // The parent's copies of the slave went with `command`, so closing the
    // program's side is seen as a hang-up on the master.
    drop(command);
    set_nonblocking(master.as_raw_fd())?;
    Ok((child, master))
}

/// Serves `channel` until the host goes away or asks for a shutdown.
/// Returns whether to power off.
///
/// # Errors
/// If the channel fails.
pub fn serve(channel: OwnedFd) -> io::Result<bool> {
    serve_with(channel, "crun", Arc::default())
}

/// [`serve`] with the OCI runtime's name, and a counter of the loop's
/// wake-ups, which tests use.
///
/// # Errors
/// If the channel fails.
pub fn serve_with(channel: OwnedFd, crun: &str, wakeups: Arc<AtomicU64>) -> io::Result<bool> {
    set_nonblocking(channel.as_raw_fd())?;
    let mut agent = Agent {
        link: Link {
            fd: channel,
            queue: Vec::new(),
            sent: 0,
        },
        jobs: Jobs::new()?,
        sessions: BTreeMap::new(),
        next_session: 1,
        turn: 0,
        power_off: false,
        crun: crun.to_owned(),
        wakeups,
    };
    agent.serve()
}

/// Tests of sessions against the real thing: pseudo-terminals and processes
/// on this machine, with the agent's loop on a thread and a socket pair for
/// the channel.
#[cfg(test)]
mod tests {
    use super::*;
    use rvpod_agent_protocol::{OUTPUT_CHUNK, SESSION_WINDOW};
    use std::collections::{HashMap, VecDeque};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    const WAIT: Duration = Duration::from_secs(30);

    /// The host's end: sends requests, and sorts what comes back into
    /// session output, acknowledgements, exits and answers to requests.
    struct Host {
        stream: UnixStream,
        frames: Deframer,
        next_id: u32,
        /// Acknowledge output as it is read. Tests of the window turn it off.
        ack: bool,
        output: HashMap<u32, Vec<u8>>,
        taken: HashMap<u32, u32>,
        exited: HashMap<u32, i32>,
        answers: VecDeque<Response>,
        server: Option<thread::JoinHandle<io::Result<bool>>>,
    }

    impl Host {
        fn new() -> Self {
            Self::with("crun", Arc::default())
        }

        /// A host whose agent runs `crun` as its OCI runtime and counts its
        /// wake-ups in `wakeups`.
        fn with(crun: &str, wakeups: Arc<AtomicU64>) -> Self {
            let (stream, agent) = UnixStream::pair().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            let crun = crun.to_owned();
            let server = thread::spawn(move || serve_with(agent.into(), &crun, wakeups));
            let mut host = Self {
                stream,
                frames: Deframer::default(),
                next_id: 1,
                ack: true,
                output: HashMap::new(),
                taken: HashMap::new(),
                exited: HashMap::new(),
                answers: VecDeque::new(),
                server: Some(server),
            };
            assert_eq!(
                host.answer_where(|r| matches!(r, Response::Ready { .. })),
                Response::Ready { version: VERSION }
            );
            host
        }

        fn send(&mut self, request: &Request) {
            self.stream.write_all(&frame(&request.encode())).unwrap();
        }

        fn id(&mut self) -> u32 {
            self.next_id += 1;
            self.next_id - 1
        }

        /// Reads what has arrived (waiting a little), and files it.
        fn pump(&mut self) {
            let mut buf = [0u8; 16384];
            match self.stream.read(&mut buf) {
                Ok(0) => panic!("the agent hung up"),
                Ok(n) => self.frames.push(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => panic!("{e}"),
            }
            while let Some(payload) = self.frames.next_payload() {
                match Response::decode(&payload).unwrap() {
                    Response::Output { session, data } => {
                        assert!(data.len() <= OUTPUT_CHUNK);
                        assert!(
                            !self.exited.contains_key(&session),
                            "output after the session's exit"
                        );
                        let n = data.len() as u32;
                        self.output.entry(session).or_default().extend(data);
                        if self.ack {
                            self.send(&Request::OutputTaken { session, bytes: n });
                        }
                    }
                    Response::InputTaken { session, bytes } => {
                        *self.taken.entry(session).or_default() += bytes;
                    }
                    Response::SessionExited { session, status } => {
                        assert!(self.exited.insert(session, status).is_none());
                    }
                    other => self.answers.push_back(other),
                }
            }
        }

        fn until<T>(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> Option<T>) -> T {
            let deadline = Instant::now() + WAIT;
            loop {
                if let Some(found) = done(self) {
                    return found;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}; output so far: {:?}",
                    self.output
                );
                self.pump();
            }
        }

        fn answer_where(&mut self, f: impl Fn(&Response) -> bool) -> Response {
            self.until("an answer", |h| {
                let at = h.answers.iter().position(&f)?;
                h.answers.remove(at)
            })
        }

        /// Sends a request and waits for the answer with its ID.
        fn call(&mut self, make: impl FnOnce(u32) -> Request) -> Response {
            let id = self.id();
            self.send(&make(id));
            self.answer_where(|r| r.id() == id)
        }

        fn spawn(&mut self, argv: &[&str]) -> u32 {
            let argv = argv.iter().map(|s| (*s).to_owned()).collect();
            let response = self.call(|id| Request::Spawn {
                id,
                argv,
                env: vec!["PS1=$ ".to_owned()],
                rows: 24,
                cols: 80,
            });
            let Response::Started { session, .. } = response else {
                panic!("{response:?}");
            };
            session
        }

        fn shell(&mut self) -> u32 {
            let session = self.spawn(&["sh"]);
            self.type_(session, "echo ready-$((6*7))\n");
            self.wait_for(session, "ready-42\r\n");
            session
        }

        fn type_(&mut self, session: u32, text: &str) {
            let id = self.id();
            self.send(&Request::Input {
                id,
                session,
                data: text.as_bytes().to_vec(),
            });
        }

        fn text(&self, session: u32) -> String {
            String::from_utf8_lossy(self.output.get(&session).map_or(&[][..], Vec::as_slice))
                .into_owned()
        }

        /// Waits until the session has printed `needle`, then forgets what
        /// was printed up to it.
        fn wait_for(&mut self, session: u32, needle: &str) {
            let found = self.until(needle, |h| {
                let text = h.text(session);
                text.find(needle).map(|at| at + needle.len())
            });
            let rest = self.output.get_mut(&session).unwrap().split_off(found);
            *self.output.get_mut(&session).unwrap() = rest;
        }

        fn wait_exit(&mut self, session: u32) -> i32 {
            self.until("the session to exit", |h| h.exited.get(&session).copied())
        }

        /// Reads until nothing has arrived for a while.
        fn settle(&mut self) {
            let mut quiet = 0;
            while quiet < 6 {
                let before = self.output.values().map(Vec::len).sum::<usize>();
                self.pump();
                let after = self.output.values().map(Vec::len).sum::<usize>();
                quiet = if before == after { quiet + 1 } else { 0 };
            }
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            // Closing the channel ends the sessions; the agent must notice.
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
            if let Some(server) = self.server.take()
                && !thread::panicking()
            {
                assert!(!server.join().unwrap().unwrap());
            }
        }
    }

    #[test]
    fn a_shell_on_a_terminal_echoes_resizes_and_reports_its_exit_code() {
        let mut host = Host::new();
        let shell = host.shell();

        host.type_(shell, "stty size\n");
        host.wait_for(shell, "24 80\r\n");

        let resized = host.call(|id| Request::Resize {
            id,
            session: shell,
            rows: 40,
            cols: 100,
        });
        assert!(matches!(resized, Response::Done { .. }));
        host.type_(shell, "stty size\n");
        host.wait_for(shell, "40 100\r\n");

        // It has a controlling terminal of its own, which is a pty.
        host.type_(shell, "tty\n");
        host.wait_for(shell, "/dev/pts/");

        host.type_(shell, "exit 3\n");
        assert_eq!(host.wait_exit(shell), 3);
        assert!(host.taken[&shell] > 0, "the input was acknowledged");
    }

    #[test]
    fn control_characters_reach_the_foreground_job() {
        let mut host = Host::new();
        let shell = host.shell();
        host.type_(shell, "sleep 60\n");
        std::thread::sleep(Duration::from_millis(200));
        // ^C is the terminal's, not the program's: it signals the job.
        host.type_(shell, "\x03");
        host.type_(shell, "echo back-$((6*7))\n");
        host.wait_for(shell, "back-42\r\n");
        host.type_(shell, "exit\n");
        assert_eq!(host.wait_exit(shell), 0);
    }

    #[test]
    fn closing_input_ends_a_program_reading_it() {
        let mut host = Host::new();
        let cat = host.spawn(&["cat"]);
        host.type_(cat, "one line\n");
        host.wait_for(cat, "one line\r\n");
        let done = host.call(|id| Request::CloseInput { id, session: cat });
        assert!(matches!(done, Response::Done { .. }));
        assert_eq!(host.wait_exit(cat), 0);
    }

    #[test]
    fn several_sessions_coexist() {
        let mut host = Host::new();
        let a = host.shell();
        let b = host.shell();
        let c = host.spawn(&["cat"]);
        assert!(a < b && b < c);
        host.type_(a, "echo from-$((1+1))-a\n");
        host.type_(b, "echo from-$((1+2))-b\n");
        host.type_(c, "typed-for-c\n");
        host.wait_for(a, "from-2-a\r\n");
        host.wait_for(b, "from-3-b\r\n");
        host.wait_for(c, "typed-for-c\r\ntyped-for-c");
        assert!(!host.text(a).contains("from-3-b"));
        assert!(!host.text(b).contains("from-2-a"));
        host.type_(a, "exit 4\n");
        assert_eq!(host.wait_exit(a), 4);
        // The others go on.
        host.type_(b, "echo still-$((6*7))\n");
        host.wait_for(b, "still-42\r\n");
        host.type_(b, "exit 5\n");
        assert_eq!(host.wait_exit(b), 5);
        let done = host.call(|id| Request::Signal {
            id,
            session: c,
            signal: 15,
        });
        assert!(matches!(done, Response::Done { .. }));
        assert_eq!(host.wait_exit(c), 128 + 15);
    }

    #[test]
    fn output_stops_at_the_window_until_the_host_takes_it() {
        let mut host = Host::new();
        host.ack = false;
        let total = 1_000_000;
        let session = host.spawn(&[
            "sh",
            "-c",
            &format!("head -c {total} /dev/zero | tr '\\0' x"),
        ]);
        host.settle();
        assert_eq!(
            host.output[&session].len(),
            SESSION_WINDOW as usize,
            "the agent sends one window and waits"
        );
        assert!(!host.exited.contains_key(&session));

        // Acknowledge it all as it comes; the rest follows.
        host.ack = true;
        host.send(&Request::OutputTaken {
            session,
            bytes: SESSION_WINDOW,
        });
        assert_eq!(host.wait_exit(session), 0);
        assert_eq!(host.output[&session].len(), total);
    }

    #[test]
    fn a_chatty_session_does_not_starve_the_others() {
        let mut host = Host::new();
        let chatty = host.spawn(&["yes"]);
        let shell = host.shell();
        for round in 0..5 {
            host.type_(shell, &format!("echo round-{round}\n"));
            host.wait_for(shell, &format!("round-{round}\r\n"));
        }
        // The chatty one has been read all along, within its windows.
        host.until("more of the chatty output", |h| {
            (h.output[&chatty].len() > 3 * SESSION_WINDOW as usize).then_some(())
        });
        let done = host.call(|id| Request::Signal {
            id,
            session: chatty,
            signal: 9,
        });
        assert!(matches!(done, Response::Done { .. }));
        assert_eq!(host.wait_exit(chatty), 137);
    }

    #[test]
    fn a_session_that_is_not_read_does_not_hold_the_agent() {
        let mut host = Host::new();
        host.ack = false;
        let silent = host.spawn(&["yes"]);
        let shell = host.spawn(&["sh"]);
        // `yes` fills its window and then blocks on its full terminal; the
        // agent does not block with it.
        host.until("a full window", |h| {
            (h.output.get(&silent).map_or(0, Vec::len) == SESSION_WINDOW as usize).then_some(())
        });
        host.type_(shell, "echo free-$((6*7))\n");
        host.wait_for(shell, "free-42\r\n");
        host.send(&Request::Signal {
            id: 90,
            session: silent,
            signal: 9,
        });
        // The exit waits for the output the host has not taken.
        host.settle();
        assert!(!host.exited.contains_key(&silent));
        host.ack = true;
        host.send(&Request::OutputTaken {
            session: silent,
            bytes: SESSION_WINDOW,
        });
        assert_eq!(host.wait_exit(silent), 137);
    }

    #[test]
    fn input_beyond_the_window_is_refused() {
        let mut host = Host::new();
        let sleeper = host.spawn(&["sleep", "60"]);
        let too_much = host.call(|id| Request::Input {
            id,
            session: sleeper,
            data: vec![b'x'; SESSION_WINDOW as usize + 1],
        });
        assert!(matches!(too_much, Response::Error { .. }), "{too_much:?}");
        let nobody = host.call(|id| Request::Input {
            id,
            session: 99,
            data: vec![b'x'],
        });
        assert!(matches!(nobody, Response::Error { .. }));
    }

    #[test]
    fn hanging_up_ends_a_session() {
        let mut host = Host::new();
        let sleeper = host.spawn(&["sleep", "60"]);
        let done = host.call(|id| Request::Hangup {
            id,
            session: sleeper,
        });
        assert!(matches!(done, Response::Done { .. }));
        // SIGHUP from the kernel, as the terminal's far side closed.
        assert_eq!(host.wait_exit(sleeper), 128 + 1);
        let late = host.call(|id| Request::Resize {
            id,
            session: sleeper,
            rows: 1,
            cols: 1,
        });
        assert!(matches!(late, Response::Error { .. }));
    }

    #[test]
    fn bad_session_requests_are_errors_with_their_id() {
        let mut host = Host::new();
        for request in [
            |id| Request::Resize {
                id,
                session: 7,
                rows: 1,
                cols: 1,
            },
            |id| Request::CloseInput { id, session: 7 },
            |id| Request::Signal {
                id,
                session: 7,
                signal: 9,
            },
            |id| Request::Hangup { id, session: 7 },
            |id| Request::Spawn {
                id,
                argv: vec![],
                env: vec![],
                rows: 24,
                cols: 80,
            },
            |id| Request::Spawn {
                id,
                argv: vec!["/nonexistent/program".to_owned()],
                env: vec![],
                rows: 24,
                cols: 80,
            },
            |id| Request::Container {
                id,
                name: "--help".to_owned(),
                bundle: "/".to_owned(),
                rows: 24,
                cols: 80,
            },
            |id| Request::ContainerKill {
                id,
                name: "a/b".to_owned(),
                signal: 9,
            },
        ] {
            let response = host.call(request);
            assert!(matches!(response, Response::Error { .. }), "{response:?}");
        }
    }

    #[test]
    fn there_is_a_limit_to_how_many_sessions_run_at_once() {
        let mut host = Host::new();
        for _ in 0..MAX_SESSIONS {
            host.spawn(&["sleep", "60"]);
        }
        let response = host.call(|id| Request::Spawn {
            id,
            argv: vec!["sleep".to_owned(), "60".to_owned()],
            env: vec![],
            rows: 24,
            cols: 80,
        });
        assert!(matches!(response, Response::Error { .. }), "{response:?}");
    }

    #[test]
    fn a_slow_command_does_not_hold_up_the_requests_behind_it() {
        let mut host = Host::new();
        let id = host.id();
        host.send(&Request::Run {
            id,
            argv: vec!["sleep".to_owned(), "1".to_owned()],
            timeout_ms: 0,
        });
        let pong = host.call(|id| Request::Ping { id });
        assert!(matches!(pong, Response::Pong { .. }));
        assert!(host.answers.iter().all(|r| r.id() != id), "not done yet");
        let done = host.answer_where(|r| r.id() == id);
        assert!(matches!(done, Response::Exited { status: 0, .. }));
    }

    #[test]
    fn container_requests_run_crun_or_say_why_not() {
        let mut host = Host::new();
        // Without crun (on a development machine) there is a clean error;
        // with it, the command's own result.
        let state = host.call(|id| Request::ContainerState {
            id,
            name: "no-such-box".to_owned(),
        });
        assert!(
            matches!(state, Response::Error { .. } | Response::Exited { .. }),
            "{state:?}"
        );
        if let Response::Exited { status, .. } = state {
            assert_ne!(status, 0);
        }
    }

    #[test]
    fn the_end_of_the_channel_ends_the_sessions() {
        let mut host = Host::new();
        let session = host.spawn(&["sleep", "60"]);
        assert_eq!(session, 1);
        // Drop's join checks that the agent returned.
    }

    /// Sends a `Spawn` without waiting for, or reading, anything.
    fn spawn_unread(host: &mut Host, argv: &[&str]) {
        let id = host.id();
        host.send(&Request::Spawn {
            id,
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            env: vec![],
            rows: 24,
            cols: 80,
        });
    }

    #[test]
    fn output_written_before_an_exit_is_not_lost_while_the_link_is_backed_up() {
        let mut host = Host::new();
        // The session whose output must survive: it is read once, finding
        // nothing, then writes and exits while nobody is reading the link.
        spawn_unread(&mut host, &["sh", "-c", "sleep 1; printf late-bytes"]);
        thread::sleep(Duration::from_millis(300));
        // Enough unread output from other sessions to back the link up past
        // OUT_HIGH and the channel's own buffer.
        for _ in 0..12 {
            spawn_unread(&mut host, &["head", "-c", "65536", "/dev/zero"]);
        }
        // Longer than the exit grace, with the host reading nothing.
        thread::sleep(Duration::from_millis(2500));
        assert_eq!(host.wait_exit(1), 0);
        assert_eq!(
            host.text(1),
            "late-bytes",
            "the output came before the exit"
        );
    }

    #[test]
    fn a_session_waiting_for_the_host_does_not_wake_the_loop_in_a_spin() {
        let wakeups = Arc::new(AtomicU64::new(0));
        let mut host = Host::with("crun", Arc::clone(&wakeups));
        host.ack = false;
        // Writes a little more than its window, then exits: one window is sent, and
        // the session waits for an `OutputTaken` that does not come.
        let session = host.spawn(&["sh", "-c", "head -c 70000 /dev/zero"]);
        host.settle();
        thread::sleep(Duration::from_millis(500)); // past the grace
        host.settle();
        assert!(!host.exited.contains_key(&session));
        let before = wakeups.load(Ordering::Relaxed);
        thread::sleep(Duration::from_secs(1));
        let woke = wakeups.load(Ordering::Relaxed) - before;
        assert!(woke <= 3, "the loop woke {woke} times in a second");
        host.ack = true;
        host.send(&Request::OutputTaken {
            session,
            bytes: SESSION_WINDOW,
        });
        assert_eq!(host.wait_exit(session), 0);
    }

    /// A stand-in for `crun`: `run` sleeps, and `delete` takes `delay`
    /// seconds, then leaves a file saying it finished. Returns its directory
    /// and path.
    fn fake_crun(delay: &str) -> (std::path::PathBuf, String) {
        use std::os::unix::fs::PermissionsExt;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvpod-fake-crun-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("crun");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in\nrun) exec sleep 60 ;;\n\
             delete) sleep {delay}; echo done > {}/deleted ;;\nesac\n",
            dir.display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = path.to_str().unwrap().to_owned();
        (dir, path)
    }

    fn start_container(host: &mut Host, name: &str) -> u32 {
        let response = host.call(|id| Request::Container {
            id,
            name: name.to_owned(),
            bundle: "/nowhere".to_owned(),
            rows: 24,
            cols: 80,
        });
        let Response::Started { session, .. } = response else {
            panic!("{response:?}");
        };
        session
    }

    #[test]
    fn a_container_a_signal_ended_is_deleted_before_its_session_ends() {
        let (dir, crun) = fake_crun("0.5");
        let mut host = Host::with(&crun, Arc::default());
        let session = start_container(&mut host, "box");
        host.send(&Request::Signal {
            id: 90,
            session,
            signal: 9,
        });
        assert_eq!(host.wait_exit(session), 128 + 9);
        // The delete had finished by the time the host could hear of it, so
        // a container of the same name can be started at once.
        assert!(dir.join("deleted").exists());
        start_container(&mut host, "box");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn that_cleanup_does_not_need_a_free_job_slot() {
        let (dir, crun) = fake_crun("0.2");
        let mut host = Host::with(&crun, Arc::default());
        let session = start_container(&mut host, "box");
        // Every slot taken by commands that run for a while.
        for _ in 0..MAX_JOBS {
            let id = host.id();
            host.send(&Request::Run {
                id,
                argv: vec!["sleep".to_owned(), "3".to_owned()],
                timeout_ms: 0,
            });
        }
        host.send(&Request::Signal {
            id: 90,
            session,
            signal: 9,
        });
        assert_eq!(host.wait_exit(session), 128 + 9);
        assert!(dir.join("deleted").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_worker_that_panics_gives_its_slot_back() {
        let jobs = Jobs::new().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        for id in 0..(MAX_JOBS as u32 * 3) {
            // Slots come back as the threads end.
            while !jobs.spawn(id, || panic!("a worker that fails")) {
                assert!(Instant::now() < deadline, "no slot came back");
                thread::sleep(Duration::from_millis(5));
            }
        }
        let mut errors = 0;
        while errors < MAX_JOBS * 3 {
            assert!(Instant::now() < deadline, "only {errors} answers");
            for done in jobs.take() {
                assert!(matches!(done, Done::Reply(Response::Error { .. })));
                errors += 1;
            }
            thread::sleep(Duration::from_millis(5));
        }
        // And an ordinary job still runs.
        while !jobs.spawn(99, || Response::Done { id: 99 }) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn ending_the_sessions_deletes_the_containers_in_parallel() {
        let (dir, crun) = fake_crun("2");
        let mut host = Host::with(&crun, Arc::default());
        for name in ["a", "b", "c", "d", "e", "f"] {
            start_container(&mut host, name);
        }
        let started = Instant::now();
        drop(host); // closes the channel; the drop joins the agent
        let took = started.elapsed();
        // Six deletes of 2 s each, one after another, would take 12 s.
        assert!(took < Duration::from_secs(8), "took {took:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
