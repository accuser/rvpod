//! The rvpod hart: decoder, interpreter, traps and the CSR file.
//!
//! This crate has no knowledge of devices, the browser or the operating
//! system. It sees the rest of the machine only through the [`Bus`] trait,
//! so the same code runs natively and as WebAssembly.
//!
//! # Status
//!
//! RV64IMAC with Zicsr and Zifencei, in machine, supervisor and user mode,
//! with trap delegation, interrupts and Sv39 virtual memory. Floating point
//! arrives in phase 3.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod bus;
mod cache;
mod compressed;
pub mod csr;
mod decode;
mod hart;
pub mod mmu;
mod trace;
mod trap;

pub use bus::{Bus, BusFault, Size};
pub use decode::{AluOp, AmoOp, BranchOp, CsrOp, CsrSrc, Decoded, LoadOp, Op, decode};
pub use hart::{Event, Hart, Retired, Stop};
pub use trace::Privilege;
pub use trap::{Exception, INTERRUPT, Trap, irq};
