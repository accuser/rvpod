//! Platform devices for the rvpod board.
//!
//! Each device is a plain state machine with MMIO `read`/`write` methods
//! taking an offset within its region, plus methods the machine uses to
//! wire interrupts. Devices know nothing about the bus or the hart, and all
//! of their state is plain data so it can be snapshotted.
//!
//! Phase 2b provides the CLINT (timer and software interrupts), the PLIC and
//! a 16550-compatible UART. Phase 4 adds the virtio-mmio devices.

#![no_std]

extern crate alloc;

pub mod clint;
pub mod plic;
pub mod uart;

pub use clint::Clint;
pub use plic::Plic;
pub use uart::Uart16550;
