//! Platform devices for the rvpod board.
//!
//! Each device is a plain state machine with MMIO `read`/`write` methods
//! taking an offset within its region, plus methods the machine uses to
//! wire interrupts. Devices know nothing about the bus or the hart, and all
//! of their state is plain data so it can be snapshotted.
//!
//! The CLINT (timer and software interrupts), the PLIC, a 16550-compatible
//! UART, and virtio-mmio devices: block and entropy.

#![no_std]

extern crate alloc;

pub mod clint;
pub mod plic;
pub mod uart;
pub mod virtio;

pub use clint::Clint;
pub use plic::Plic;
pub use uart::Uart16550;
