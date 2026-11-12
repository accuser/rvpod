//! The Supervisor Binary Interface, implemented in Rust.
//!
//! rvpod runs no M-mode firmware. When the guest executes `ECALL` from
//! S-mode, the machine passes the call here and returns to S-mode as if
//! firmware had serviced it. Phase 2 implements the Base, TIME, IPI, RFENCE,
//! HSM, SRST and DBCN extensions from SBI 2.0, plus the legacy console calls.
//! Everything else returns `SBI_ERR_NOT_SUPPORTED`.

#![no_std]

/// SBI extension IDs (`a7`), from the SBI 2.0 specification.
pub mod eid {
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
}
