//! The rvpod hart: decoder, interpreter, traps and the CSR file.
//!
//! This crate has no knowledge of devices, the browser or the operating
//! system. It sees the rest of the machine only through the [`Bus`] trait,
//! so the same code runs natively and as WebAssembly.
//!
//! # Phase 1 status
//!
//! RV64IMAC with Zicsr and Zifencei, in machine and user mode. Exceptions
//! trap to machine mode; there are no interrupts, no S-mode and no MMU yet
//! (phase 2), and no floating point (phase 3).

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod bus;
mod cache;
mod compressed;
pub mod csr;
mod decode;
mod hart;
mod trace;
mod trap;

pub use bus::{Bus, BusFault, Size};
pub use decode::{AluOp, AmoOp, BranchOp, CsrOp, CsrSrc, Decoded, LoadOp, Op, decode};
pub use hart::{Event, Hart, Retired, Stop};
pub use trace::Privilege;
pub use trap::{Exception, Trap};
