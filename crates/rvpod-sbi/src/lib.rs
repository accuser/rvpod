//! The Supervisor Binary Interface, implemented in Rust.
//!
//! rvpod runs no M-mode firmware. When the guest executes `ECALL` from
//! S-mode, the machine passes the call to [`handle`] and returns to S-mode
//! as if firmware had serviced it. This implements the parts of SBI 2.0
//! that a single-hart Linux guest uses: Base, TIME, IPI, RFENCE, HSM, SRST
//! and DBCN, plus the legacy timer and console calls. Everything else
//! returns `SBI_ERR_NOT_SUPPORTED`.

#![no_std]

/// SBI extension IDs (`a7`), from the SBI 2.0 specification.
pub mod eid {
    pub const LEGACY_SET_TIMER: u64 = 0x00;
    pub const LEGACY_CONSOLE_PUTCHAR: u64 = 0x01;
    pub const LEGACY_CONSOLE_GETCHAR: u64 = 0x02;
    pub const BASE: u64 = 0x10;
    pub const TIME: u64 = 0x5449_4D45;
    pub const IPI: u64 = 0x0073_5049;
    pub const RFENCE: u64 = 0x5246_4E43;
    pub const HSM: u64 = 0x0048_534D;
    pub const SRST: u64 = 0x5352_5354;
    pub const DBCN: u64 = 0x4442_434E;
}

/// SBI error codes returned in `a0`.
pub mod error {
    pub const SUCCESS: i64 = 0;
    pub const FAILED: i64 = -1;
    pub const NOT_SUPPORTED: i64 = -2;
    pub const INVALID_PARAM: i64 = -3;
    pub const INVALID_ADDRESS: i64 = -5;
    pub const ALREADY_AVAILABLE: i64 = -6;
}

/// The SBI specification version reported: 2.0.
pub const SPEC_VERSION: u64 = 2 << 24;
/// rvpod's SBI implementation ID. Not a registered ID; chosen well clear of
/// the assigned ones.
pub const IMPL_ID: u64 = 0x7276_706f; // "rvpo"
/// The implementation version reported (0.1).
pub const IMPL_VERSION: u64 = 0x0001;

/// The only hart.
const HART_ID: u64 = 0;
/// `hart_get_status`: the hart is running.
const HSM_STARTED: u64 = 0;

/// An SBI call as the guest made it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call {
    /// Extension ID (`a7`).
    pub eid: u64,
    /// Function ID (`a6`).
    pub fid: u64,
    /// Arguments (`a0`–`a5`).
    pub args: [u64; 6],
}

/// The values to return in `a0` and `a1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ret {
    pub error: i64,
    pub value: u64,
}

impl Ret {
    const fn ok(value: u64) -> Self {
        Self {
            error: error::SUCCESS,
            value,
        }
    }

    const fn err(error: i64) -> Self {
        Self { error, value: 0 }
    }
}

/// System reset types (`SRST`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reset {
    Shutdown,
    ColdReboot,
    WarmReboot,
}

/// What the SBI needs from the machine.
pub trait Host {
    /// Programs the supervisor timer: raise STIP at `deadline` (in `time`
    /// units) and clear it now.
    fn set_timer(&mut self, deadline: u64);
    /// Writes bytes to the console.
    fn console_write(&mut self, bytes: &[u8]);
    /// Reads one byte from the console, if one is waiting.
    fn console_read(&mut self) -> Option<u8>;
    /// Reads guest physical memory. Returns `false` if any byte is unmapped.
    fn read_physical(&mut self, addr: u64, buf: &mut [u8]) -> bool;
    /// Writes guest physical memory. Returns `false` if any byte is unmapped.
    fn write_physical(&mut self, addr: u64, buf: &[u8]) -> bool;
    /// Raises a supervisor software interrupt on the hart.
    fn send_ipi(&mut self);
    /// Flushes the hart's address-translation caches.
    fn flush_tlb(&mut self);
    /// Makes stores visible to instruction fetch (`FENCE.I`).
    fn flush_icache(&mut self);
    /// Requests a shutdown or reboot.
    fn reset(&mut self, kind: Reset, reason: u64);
}

/// Services one SBI call.
#[allow(clippy::match_same_arms)] // one arm per (extension, function), as the spec lists them
pub fn handle(call: Call, host: &mut impl Host) -> Ret {
    let [a0, a1, a2, ..] = call.args;
    match (call.eid, call.fid) {
        (eid::BASE, fid) => base(fid, a0),

        (eid::TIME, 0) | (eid::LEGACY_SET_TIMER, _) => {
            host.set_timer(a0);
            Ret::ok(0)
        }

        (eid::IPI, 0) => {
            if targets_hart0(a0, a1) {
                host.send_ipi();
            }
            Ret::ok(0)
        }

        // remote_fence_i, remote_sfence_vma, remote_sfence_vma_asid
        (eid::RFENCE, 0) => {
            host.flush_icache();
            Ret::ok(0)
        }
        (eid::RFENCE, 1 | 2) => {
            host.flush_tlb();
            Ret::ok(0)
        }

        // hart_start, hart_stop, hart_get_status, hart_suspend
        (eid::HSM, 0) if a0 == HART_ID => Ret::err(error::ALREADY_AVAILABLE),
        (eid::HSM, 2) if a0 == HART_ID => Ret::ok(HSM_STARTED),
        (eid::HSM, 0 | 2) => Ret::err(error::INVALID_PARAM),

        (eid::SRST, 0) => {
            let kind = match a0 {
                0 => Reset::Shutdown,
                1 => Reset::ColdReboot,
                2 => Reset::WarmReboot,
                _ => return Ret::err(error::INVALID_PARAM),
            };
            host.reset(kind, a1);
            Ret::ok(0)
        }

        // write, read, write_byte. a1/a2 are the low/high halves of the
        // physical address; on RV64 the high half must be zero.
        (eid::DBCN, 0 | 1) => {
            if a2 != 0 {
                return Ret::err(error::INVALID_PARAM);
            }
            if call.fid == 0 {
                console_write(host, a1, a0)
            } else {
                console_read(host, a1, a0)
            }
        }
        (eid::DBCN, 2) => {
            host.console_write(&[a0 as u8]);
            Ret::ok(0)
        }

        // The legacy calls return only a0.
        (eid::LEGACY_CONSOLE_PUTCHAR, _) => {
            host.console_write(&[a0 as u8]);
            Ret::ok(0)
        }
        (eid::LEGACY_CONSOLE_GETCHAR, _) => Ret {
            error: host.console_read().map_or(-1, i64::from),
            value: 0,
        },

        _ => Ret::err(error::NOT_SUPPORTED),
    }
}

fn base(fid: u64, a0: u64) -> Ret {
    match fid {
        0 => Ret::ok(SPEC_VERSION),
        1 => Ret::ok(IMPL_ID),
        2 => Ret::ok(IMPL_VERSION),
        3 => Ret::ok(u64::from(probe(a0))),
        // mvendorid, marchid, mimpid
        4..=6 => Ret::ok(0),
        _ => Ret::err(error::NOT_SUPPORTED),
    }
}

/// Whether an extension is implemented (`probe_extension`).
#[must_use]
pub const fn probe(eid: u64) -> bool {
    matches!(
        eid,
        eid::LEGACY_SET_TIMER
            | eid::LEGACY_CONSOLE_PUTCHAR
            | eid::LEGACY_CONSOLE_GETCHAR
            | eid::BASE
            | eid::TIME
            | eid::IPI
            | eid::RFENCE
            | eid::HSM
            | eid::SRST
            | eid::DBCN
    )
}

/// Whether a hart mask (`mask`, `base`) includes hart 0. A base of -1
/// means every hart.
const fn targets_hart0(mask: u64, base: u64) -> bool {
    base == u64::MAX || (base == 0 && mask & 1 != 0)
}

/// The most bytes moved by one DBCN call; the guest retries for the rest.
const DBCN_CHUNK: usize = 256;

fn console_write(host: &mut impl Host, addr: u64, len: u64) -> Ret {
    let mut buf = [0u8; DBCN_CHUNK];
    let n = usize::try_from(len).map_or(DBCN_CHUNK, |len| len.min(DBCN_CHUNK));
    if !host.read_physical(addr, &mut buf[..n]) {
        return Ret::err(error::INVALID_ADDRESS);
    }
    host.console_write(&buf[..n]);
    Ret::ok(n as u64)
}

fn console_read(host: &mut impl Host, addr: u64, len: u64) -> Ret {
    let mut buf = [0u8; DBCN_CHUNK];
    let max = usize::try_from(len).map_or(DBCN_CHUNK, |len| len.min(DBCN_CHUNK));
    let mut n = 0;
    while n < max {
        let Some(byte) = host.console_read() else {
            break;
        };
        buf[n] = byte;
        n += 1;
    }
    if !host.write_physical(addr, &buf[..n]) {
        return Ret::err(error::INVALID_ADDRESS);
    }
    Ret::ok(n as u64)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    #[derive(Default)]
    struct Fake {
        timer: Option<u64>,
        out: Vec<u8>,
        input: Vec<u8>,
        ipis: u32,
        tlb_flushes: u32,
        reset: Option<Reset>,
        memory: Vec<u8>,
    }

    impl Host for Fake {
        fn set_timer(&mut self, deadline: u64) {
            self.timer = Some(deadline);
        }
        fn console_write(&mut self, bytes: &[u8]) {
            self.out.extend_from_slice(bytes);
        }
        fn console_read(&mut self) -> Option<u8> {
            (!self.input.is_empty()).then(|| self.input.remove(0))
        }
        fn read_physical(&mut self, addr: u64, buf: &mut [u8]) -> bool {
            let a = addr as usize;
            self.memory
                .get(a..a + buf.len())
                .map(|src| buf.copy_from_slice(src))
                .is_some()
        }
        fn write_physical(&mut self, addr: u64, buf: &[u8]) -> bool {
            let a = addr as usize;
            self.memory
                .get_mut(a..a + buf.len())
                .map(|dst| dst.copy_from_slice(buf))
                .is_some()
        }
        fn send_ipi(&mut self) {
            self.ipis += 1;
        }
        fn flush_tlb(&mut self) {
            self.tlb_flushes += 1;
        }
        fn flush_icache(&mut self) {}
        fn reset(&mut self, kind: Reset, _reason: u64) {
            self.reset = Some(kind);
        }
    }

    fn call(eid: u64, fid: u64, args: &[u64]) -> Call {
        let mut a = [0; 6];
        a[..args.len()].copy_from_slice(args);
        Call { eid, fid, args: a }
    }

    #[test]
    fn base_extension() {
        let mut host = Fake::default();
        assert_eq!(
            handle(call(eid::BASE, 0, &[]), &mut host),
            Ret::ok(SPEC_VERSION)
        );
        assert_eq!(
            handle(call(eid::BASE, 3, &[eid::DBCN]), &mut host),
            Ret::ok(1)
        );
        assert_eq!(handle(call(eid::BASE, 3, &[0x1234]), &mut host), Ret::ok(0));
        assert_eq!(
            handle(call(0x1234, 0, &[]), &mut host),
            Ret::err(error::NOT_SUPPORTED)
        );
    }

    #[test]
    fn timer_ipi_fence_and_reset() {
        let mut host = Fake::default();
        handle(call(eid::TIME, 0, &[5000]), &mut host);
        assert_eq!(host.timer, Some(5000));
        handle(call(eid::IPI, 0, &[1, 0]), &mut host);
        handle(call(eid::IPI, 0, &[0, u64::MAX]), &mut host);
        handle(call(eid::IPI, 0, &[1, 1]), &mut host); // hart 1 does not exist
        assert_eq!(host.ipis, 2);
        handle(call(eid::RFENCE, 1, &[]), &mut host);
        assert_eq!(host.tlb_flushes, 1);
        handle(call(eid::SRST, 0, &[0, 0]), &mut host);
        assert_eq!(host.reset, Some(Reset::Shutdown));
    }

    #[test]
    fn hsm_reports_the_single_hart() {
        let mut host = Fake::default();
        assert_eq!(
            handle(call(eid::HSM, 2, &[0]), &mut host),
            Ret::ok(HSM_STARTED)
        );
        assert_eq!(
            handle(call(eid::HSM, 2, &[1]), &mut host),
            Ret::err(error::INVALID_PARAM)
        );
        assert_eq!(
            handle(call(eid::HSM, 0, &[0]), &mut host),
            Ret::err(error::ALREADY_AVAILABLE)
        );
    }

    #[test]
    fn debug_console() {
        let mut host = Fake {
            memory: b"hello".to_vec(),
            ..Fake::default()
        };
        assert_eq!(
            handle(call(eid::DBCN, 0, &[5, 0, 0]), &mut host),
            Ret::ok(5)
        );
        handle(call(eid::DBCN, 2, &[u64::from(b'!')]), &mut host);
        assert_eq!(host.out, b"hello!");
        assert_eq!(
            handle(call(eid::DBCN, 0, &[5, 100, 0]), &mut host),
            Ret::err(error::INVALID_ADDRESS)
        );

        host.input = b"ab".to_vec();
        assert_eq!(
            handle(call(eid::DBCN, 1, &[4, 0, 0]), &mut host),
            Ret::ok(2)
        );
        assert_eq!(&host.memory[..2], b"ab");
        assert_eq!(
            handle(call(eid::LEGACY_CONSOLE_GETCHAR, 0, &[]), &mut host).error,
            -1
        );
    }
}
