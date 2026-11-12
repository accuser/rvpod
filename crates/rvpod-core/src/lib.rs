//! The rvpod hart: decoder, interpreter and (in later phases) CSRs, traps
//! and the Sv39 MMU.
//!
//! This crate has no knowledge of devices, the browser or the operating
//! system. It sees the rest of the machine only through the [`Bus`] trait,
//! so the same code runs natively and as WebAssembly.
//!
//! # Phase 0 status
//!
//! Only `LUI`, `ADDI` and `EBREAK` are implemented. Every other encoding
//! stops the hart with [`Stop::Unimplemented`], which is how the conformance
//! harness reports progress while the ISA is filled in during phase 1.

#![cfg_attr(not(test), no_std)]

mod bus;
mod decode;
mod hart;
mod trace;

pub use bus::{Bus, BusFault, Size};
pub use decode::{Decoded, Op, decode};
pub use hart::{Hart, Retired, Stop};
pub use trace::Privilege;
