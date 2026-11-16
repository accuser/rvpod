//! The guest's network end to end, with no internet: Alpine booted from its
//! root disk, restored from a snapshot as the browser does, with the host's
//! network stack and the native relay attached, fetching from an HTTP server
//! on this machine.
//!
//! The relay is given a test-only name (`fetch.test`, on port 80) and a
//! resolver that sends it to the local server, so the production allow-list
//! is in force for everything else: a name that is not on it does not
//! resolve, and a port that is not allowed is refused, which the tests check
//! too. The guest is the real thing: its kernel's TCP and its resolver,
//! `wget` and `nc` from busybox, talking through virtio-net, smoltcp and
//! the relay's sockets.
//!
//! TLS is not exercised here: it runs from the guest to the far end and the
//! stack and relay only carry its bytes. That `pip` and `git` work over
//! https is checked against the live site (`web/deploy-tests/`).
//!
//! Needs the guest in `target/linux/` (see `tests/snapshot.rs`); skips without
//! it unless `RVPOD_REQUIRE_LINUX` is set. Run with `--release`.

#![cfg(not(target_os = "wasi"))]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rvpod_agent_protocol::{Request, Response};
use rvpod_cli::snapshot::{
    self, Agent, Board, Build, Built, DiskSource, DiskSpec, Limits, wait_for_agent,
};
use rvpod_relay::{Config, HostNet};
use rvpod_relay_protocol::Policy;
use rvpod_storage::manifest::{sha256, to_hex};

const CMDLINE: &str = "console=ttyS0 root=/dev/vda rw init=/sbin/rvpod-init";
const RAM_MIB: usize = 256;
/// The size of the big file the server has: several windows of the relay's
/// flow control.
const BIG: usize = 3 << 20;

fn guest_dir() -> PathBuf {
    std::env::var_os("RVPOD_LINUX_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/linux"),
        PathBuf::from,
    )
}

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

fn spec(rootfs: &std::path::Path) -> DiskSpec {
    DiskSpec {
        source: DiskSource::Image(rootfs.to_string_lossy().into_owned()),
        read_only: false,
    }
}

fn limits() -> Limits {
    if std::env::var_os("RVPOD_E2E_INTERNET").is_some() {
        // Installing packages is minutes of emulation, not seconds.
        return Limits::new(60_000_000_000, Duration::from_mins(30));
    }
    Limits::new(4_000_000_000, Duration::from_mins(5))
}

/// The bytes of the big file: not compressible into a repeat, so that a lost
/// or reordered chunk shows.
fn big() -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..BIG)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 56) as u8
        })
        .collect()
}

/// A small HTTP server on this machine. `/hello` is a line of text, `/big`
/// is [`big`], `/slow` sends its headers and then waits.
struct Server {
    addr: SocketAddr,
    connections: Arc<AtomicU32>,
}

fn serve() -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicU32::new(0));
    let count = Arc::clone(&connections);
    let body = Arc::new(big());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            let body = Arc::clone(&body);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    return;
                }
                // The headers, to the blank line.
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                        break;
                    }
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let mut out = stream;
                let (kind, bytes): (&str, &[u8]) = match path.as_str() {
                    "/hello" => ("200 OK", b"hello from the host\n"),
                    "/big" => ("200 OK", &body),
                    "/slow" => {
                        let _ = out.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 100\r\n\r\nx");
                        std::thread::sleep(Duration::from_mins(1));
                        return;
                    }
                    _ => ("404 Not Found", b"no such file\n"),
                };
                let head = format!(
                    "HTTP/1.0 {kind}\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\n\r\n",
                    bytes.len()
                );
                let _ = out.write_all(head.as_bytes());
                let _ = out.write_all(bytes);
            });
        }
    });
    Server { addr, connections }
}

/// A relay that allows `fetch.test` on port 80 and sends it to `server`.
fn net_to(server: SocketAddr) -> HostNet {
    let config = Config::with_policy(Policy::production().with_rule("fetch.test", &[80]))
        .with_resolver(move |name, _| {
            assert_eq!(
                name, "fetch.test",
                "the relay resolves only what the policy allows"
            );
            Ok(vec![server])
        });
    HostNet::new(config, || {})
}

/// A snapshot of Alpine at its prompt, built once.
fn built() -> Option<&'static (Built, PathBuf)> {
    static BUILT: OnceLock<Option<(Built, PathBuf)>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let (kernel, rootfs) = guest()?;
            let built = snapshot::build(
                &Build {
                    kernel: &fs::read(kernel).unwrap(),
                    initrd: None,
                    cmdline: CMDLINE,
                    ram_mib: RAM_MIB,
                    disks: &[spec(&rootfs)],
                    sync: true,
                    wait_for: None,
                    container: None,
                    limits_wall: Duration::from_mins(5),
                    max_steps: 2_000_000_000,
                },
                &*snapshot::compressor(3),
                &mut |_| {},
            )
            .expect("the snapshot builds");
            Some((built, rootfs))
        })
        .as_ref()
}

/// A restored guest with a network to `server`, as the browser has one.
fn restored(server: SocketAddr) -> Option<(Board, Agent)> {
    let (built, rootfs) = built()?;
    let mut board = snapshot::restore(&built.bytes, None, &[spec(rootfs)]).expect("restores");
    board.net = Some(net_to(server));
    Some((board, Agent::default()))
}

fn run(board: &mut Board, agent: &mut Agent, id: u32, script: &str) -> (i32, String) {
    Agent::send(
        &mut board.machine,
        &Request::Run {
            id,
            argv: ["sh", "-c", script].map(str::to_owned).into(),
            timeout_ms: 0,
        },
    );
    match wait_for_agent(board, agent, limits(), script, &mut |_| {}).unwrap() {
        Response::Exited {
            id: got,
            status,
            stdout,
            stderr,
            ..
        } => {
            assert_eq!(got, id);
            let mut out = String::from_utf8_lossy(&stdout).into_owned();
            out.push_str(&String::from_utf8_lossy(&stderr));
            (status, out)
        }
        other => panic!("{script:?} gave {other:?}"),
    }
}

#[test]
fn the_guest_fetches_from_a_server_through_the_stack_and_the_relay() {
    let server = serve();
    let Some((mut board, mut agent)) = restored(server.addr) else {
        return;
    };

    // The interface came up as init configured it, and the clock is the host's.
    let (status, out) = run(
        &mut board,
        &mut agent,
        10,
        "ip -4 addr show eth0; ip route; date +%Y",
    );
    assert_eq!(status, 0, "{out}");
    assert!(out.contains("10.0.2.15/24"), "{out}");
    assert!(out.contains("default via 10.0.2.2"), "{out}");
    let year: u32 = out.lines().last().unwrap().trim().parse().unwrap();
    assert!(year >= 2026, "the guest's clock was not set: {out}");
    // The gateway answers a ping.
    let (status, out) = run(&mut board, &mut agent, 11, "ping -c 1 -W 3 10.0.2.2");
    assert_eq!(status, 0, "{out}");

    // A name on the policy resolves to an address that is not a real one.
    let (status, out) = run(&mut board, &mut agent, 12, "nslookup pypi.org 10.0.2.2");
    assert!(
        out.contains("198.1"),
        "pypi.org should be a synthetic address: {out} ({status})"
    );

    // Fetch a small file, then a big one that takes many windows.
    let (status, out) = run(
        &mut board,
        &mut agent,
        13,
        "wget -q -O - http://fetch.test/hello",
    );
    assert_eq!((status, out.as_str()), (0, "hello from the host\n"));
    let (status, out) = run(
        &mut board,
        &mut agent,
        14,
        "wget -q -O - http://fetch.test/big | sha256sum",
    );
    assert_eq!(status, 0, "{out}");
    let expected = to_hex(&sha256(&big()));
    assert!(
        out.starts_with(&expected),
        "the big file arrived changed: {out}"
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);

    // A missing file is the server's answer, passed along.
    let (status, out) = run(
        &mut board,
        &mut agent,
        15,
        "wget -q -O - http://fetch.test/nothing",
    );
    assert_ne!(status, 0);
    assert!(
        out.contains("404") || out.contains("Not Found") || out.contains("server returned"),
        "{out}"
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 3);
}

#[test]
fn what_the_policy_does_not_allow_does_not_work_and_fails_fast() {
    let server = serve();
    let Some((mut board, mut agent)) = restored(server.addr) else {
        return;
    };
    // A name that is not listed does not resolve.
    let started = std::time::Instant::now();
    let (status, out) = run(
        &mut board,
        &mut agent,
        20,
        "wget -q -T 20 -O - http://example.com/",
    );
    assert_ne!(status, 0, "{out}");
    assert!(out.contains("bad address"), "{out}");
    // An IP literal is not a name: the guest can try, and is refused at once.
    let (status, out) = run(
        &mut board,
        &mut agent,
        21,
        "wget -q -T 20 -O - http://93.184.216.34/",
    );
    assert_ne!(status, 0, "{out}");
    let (status, out) = run(
        &mut board,
        &mut agent,
        22,
        "wget -q -T 20 -O - http://127.0.0.1:1/",
    );
    assert_ne!(status, 0, "{out}");
    // A listed name on a port that is not allowed.
    let (status, out) = run(
        &mut board,
        &mut agent,
        23,
        "wget -q -T 20 -O - http://fetch.test:8081/hello",
    );
    assert_ne!(status, 0, "{out}");
    // Another protocol: UDP to anywhere but the DNS server goes nowhere.
    let (_, _) = run(
        &mut board,
        &mut agent,
        24,
        "echo hi | nc -u -w 1 8.8.8.8 53; true",
    );
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        0,
        "nothing reached the server"
    );
    // None of it waited for a timeout (each wget would have waited 20 s).
    assert!(
        started.elapsed() < Duration::from_mins(1),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn with_no_relay_the_guest_fails_at_once() {
    let Some((built, rootfs)) = built() else {
        return;
    };
    let mut board = snapshot::restore(&built.bytes, None, &[spec(rootfs)]).unwrap();
    board.net = Some(HostNet::offline());
    let mut agent = Agent::default();
    let (status, out) = run(
        &mut board,
        &mut agent,
        30,
        "wget -q -T 20 -O - http://pypi.org/",
    );
    assert_ne!(status, 0, "{out}");
    // The interface is there and answers: only the world is not.
    let (status, out) = run(&mut board, &mut agent, 31, "ping -c 1 -W 3 10.0.2.2");
    assert_eq!(status, 0, "{out}");
}

#[test]
fn a_snapshot_with_a_connection_open_restores_to_a_guest_that_can_network() {
    let server = serve();
    let Some((mut board, mut agent)) = restored(server.addr) else {
        return;
    };
    let (_, rootfs) = guest().unwrap();
    // A connection that the server holds open, and a fetch that has worked.
    let (status, out) = run(
        &mut board,
        &mut agent,
        40,
        "(wget -q -O /dev/null http://fetch.test/slow; echo $? > /tmp/slow.status) > /dev/null 2>&1 < /dev/null &",
    );
    assert_eq!(status, 0, "{out}");
    let (status, out) = run(
        &mut board,
        &mut agent,
        41,
        "wget -q -O - http://fetch.test/hello",
    );
    assert_eq!((status, out.as_str()), (0, "hello from the host\n"));
    // Wait for the slow connection to be up, so that it is open at the snapshot.
    for _ in 0..200 {
        if server.connections.load(Ordering::SeqCst) >= 2 {
            break;
        }
        let (_, _) = run(&mut board, &mut agent, 42, "sleep 0.1");
    }
    assert!(server.connections.load(Ordering::SeqCst) >= 2);
    let (_, _) = run(&mut board, &mut agent, 43, "sync");
    for _ in 0..1000 {
        if board.machine.check_quiescent().is_ok() {
            break;
        }
        board.pump().unwrap();
    }
    let bytes = board
        .save(&*snapshot::compressor(3))
        .expect("a snapshot with a connection open");

    // A new machine, a new stack, a new relay: the old connection is gone.
    let server = serve();
    let mut again = snapshot::restore(&bytes, None, &[spec(&rootfs)]).expect("restores");
    again.net = Some(net_to(server.addr));
    let mut agent = Agent::default();
    // The interface and its address are as they were, without anything
    // configuring them again.
    let (status, out) = run(&mut again, &mut agent, 50, "ip -4 addr show eth0; ip route");
    assert_eq!(status, 0, "{out}");
    assert!(
        out.contains("10.0.2.15/24") && out.contains("default via 10.0.2.2"),
        "{out}"
    );
    // A new connection works, and at once (not after the guest's first SYN
    // is lost to an ARP exchange).
    let started = std::time::Instant::now();
    let (status, out) = run(
        &mut again,
        &mut agent,
        51,
        "wget -q -O - http://fetch.test/hello",
    );
    assert_eq!((status, out.as_str()), (0, "hello from the host\n"));
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    // And a big one, through the new stack.
    let (status, out) = run(
        &mut again,
        &mut agent,
        52,
        "wget -q -O - http://fetch.test/big | sha256sum",
    );
    assert_eq!(status, 0, "{out}");
    assert!(out.starts_with(&to_hex(&sha256(&big()))), "{out}");
}

/// Against the real internet, through the production allow-list: `apk add`,
/// `git clone` and `pip install` in the guest, over https. Not run by default
/// (CI has no use for the internet, and the sites' availability is not the
/// emulator's concern): `RVPOD_E2E_INTERNET=1 cargo test --release -p rvpod-cli
/// --test network -- real_internet --nocapture`. The root disk is the test's
/// own copy in memory, as in every test here.
#[test]
fn real_internet_apk_git_and_pip_work_through_the_production_allow_list() {
    if std::env::var_os("RVPOD_E2E_INTERNET").is_none() {
        eprintln!("skipping: RVPOD_E2E_INTERNET is not set");
        return;
    }
    let Some((built, rootfs)) = built() else {
        return;
    };
    let mut board = snapshot::restore(&built.bytes, None, &[spec(rootfs)]).unwrap();
    board.net = Some(HostNet::new(Config::production(), || {}));
    let mut agent = Agent::default();
    // Behind a TLS-intercepting proxy (some sandboxes, some offices) the guest
    // cannot verify the far end: `RVPOD_E2E_EXTRA_CA=file.pem` adds that
    // proxy's CA certificates to the guest's trust store.
    if let Some(path) = std::env::var_os("RVPOD_E2E_EXTRA_CA") {
        let pem = std::fs::read_to_string(path).unwrap();
        let script =
            format!("cat >> /etc/ssl/certs/ca-certificates.crt <<'RVPOD_PEM'\n{pem}RVPOD_PEM\n");
        let (status, out) = run(&mut board, &mut agent, 59, &script);
        assert_eq!(status, 0, "{out}");
    }
    for (id, script) in [
        (60, "apk update 2>&1 | tail -3"),
        (61, "apk add --no-progress git py3-pip 2>&1 | tail -3"),
        (
            62,
            "cd /tmp && git clone --depth 1 https://github.com/octocat/Hello-World 2>&1 && cat Hello-World/README",
        ),
        (
            63,
            "pip install --break-system-packages --no-cache-dir six 2>&1 | tail -3 && python3 -c 'import six; print(six.__version__)'",
        ),
    ] {
        let started = std::time::Instant::now();
        let (status, out) = run(&mut board, &mut agent, id, script);
        eprintln!(
            "--- {script}\n{out}({status}, {:.0} s)",
            started.elapsed().as_secs_f64()
        );
        assert_eq!(status, 0, "{script}: {out}");
    }
}
