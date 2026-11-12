//! The rvpod board: RAM, the physical memory map, devices and boot.
//!
//! # Status
//!
//! The board is a single hart and RAM at [`RAM_BASE`], plus the HTIF
//! `tohost` convention that `riscv-tests` and other bare-metal test programs
//! use to report their result. The CLINT, PLIC, UART, virtio devices and the
//! device tree arrive in phases 2 and 4.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod elf;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use rvpod_core::{Bus, BusFault, Event, Hart, Size, Stop};

use crate::elf::{Elf, ElfError};

/// Where RAM starts in the physical memory map (as on QEMU `virt`).
pub const RAM_BASE: u64 = 0x8000_0000;

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The program wrote an exit request to `tohost`. Code 0 is success; for
    /// `riscv-tests` a non-zero code is the number of the failing test case.
    Exited { code: u64 },
    /// The program wrote a `tohost` value that is not an exit request (an
    /// HTIF system call), which rvpod does not support.
    UnsupportedHostCall { value: u64 },
    /// The hart returned control to the host (see [`Hart::ebreak_halts`]).
    Stopped(Stop),
    /// The step budget ran out first.
    StepLimit,
}

/// Why an image could not be loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadError {
    Elf(ElfError),
    /// Part of the image falls outside RAM.
    OutsideRam {
        addr: u64,
        len: u64,
    },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Elf(e) => e.fmt(f),
            LoadError::OutsideRam { addr, len } => {
                write!(f, "{len} bytes at {addr:#018x} fall outside RAM")
            }
        }
    }
}

impl From<ElfError> for LoadError {
    fn from(e: ElfError) -> Self {
        LoadError::Elf(e)
    }
}

/// Physical address space: RAM plus the HTIF `tohost` word.
#[derive(Debug)]
struct SystemBus {
    ram: Vec<u8>,
    tohost: Option<u64>,
    host_request: Option<u64>,
}

impl SystemBus {
    /// The RAM byte range for an access, if it lies wholly inside RAM.
    fn ram_range(&self, addr: u64, len: usize) -> Option<core::ops::Range<usize>> {
        let start = usize::try_from(addr.checked_sub(RAM_BASE)?).ok()?;
        let end = start.checked_add(len)?;
        (end <= self.ram.len()).then_some(start..end)
    }
}

impl Bus for SystemBus {
    fn load(&mut self, addr: u64, size: Size) -> Result<u64, BusFault> {
        let range = self
            .ram_range(addr, size.bytes())
            .ok_or(BusFault { addr })?;
        let mut buf = [0u8; 8];
        buf[..size.bytes()].copy_from_slice(&self.ram[range]);
        Ok(u64::from_le_bytes(buf))
    }

    fn store(&mut self, addr: u64, size: Size, value: u64) -> Result<(), BusFault> {
        let range = self
            .ram_range(addr, size.bytes())
            .ok_or(BusFault { addr })?;
        self.ram[range].copy_from_slice(&value.to_le_bytes()[..size.bytes()]);
        if Some(addr) == self.tohost && value != 0 {
            self.host_request = Some(value);
        }
        Ok(())
    }
}

/// A complete rvpod machine.
#[derive(Debug)]
pub struct Machine {
    pub hart: Hart,
    bus: SystemBus,
}

impl Machine {
    /// A machine with `ram_size` bytes of zeroed RAM and the hart reset to
    /// [`RAM_BASE`].
    #[must_use]
    pub fn new(ram_size: usize) -> Self {
        Self {
            hart: Hart::new(RAM_BASE),
            bus: SystemBus {
                ram: vec![0; ram_size],
                tohost: None,
                host_request: None,
            },
        }
    }

    /// Copies `bytes` into RAM at physical address `addr`.
    ///
    /// # Errors
    /// Returns [`LoadError::OutsideRam`] if any byte would fall outside RAM.
    pub fn load_raw(&mut self, addr: u64, bytes: &[u8]) -> Result<(), LoadError> {
        let range = self
            .bus
            .ram_range(addr, bytes.len())
            .ok_or(LoadError::OutsideRam {
                addr,
                len: bytes.len() as u64,
            })?;
        self.bus.ram[range].copy_from_slice(bytes);
        self.hart.flush_decode_cache();
        Ok(())
    }

    /// Loads an ELF executable, points the hart at its entry, and watches its
    /// `tohost` symbol if it has one.
    ///
    /// # Errors
    /// Returns [`LoadError`] if the file is not a RISC-V ELF or does not fit
    /// in RAM.
    pub fn load_elf(&mut self, bytes: &[u8]) -> Result<(), LoadError> {
        let elf = Elf::parse(bytes)?;
        for segment in &elf.segments {
            let mem_len = usize::try_from(segment.mem_size).map_err(|_| LoadError::OutsideRam {
                addr: segment.paddr,
                len: segment.mem_size,
            })?;
            let range = self
                .bus
                .ram_range(segment.paddr, mem_len.max(segment.data.len()))
                .ok_or(LoadError::OutsideRam {
                    addr: segment.paddr,
                    len: segment.mem_size,
                })?;
            let ram = &mut self.bus.ram[range];
            ram[..segment.data.len()].copy_from_slice(segment.data);
            ram[segment.data.len()..].fill(0);
        }
        self.hart.flush_decode_cache();
        self.hart.pc = elf.entry;
        self.bus.tohost = elf.symbol("tohost");
        Ok(())
    }

    /// Runs until the program exits, the hart stops, or `max_steps` steps
    /// (retired instructions plus traps) have run. `on_event` sees every
    /// step, for tracing.
    pub fn run(&mut self, max_steps: u64, mut on_event: impl FnMut(&Event)) -> Outcome {
        for _ in 0..max_steps {
            match self.hart.step(&mut self.bus) {
                Ok(event) => on_event(&event),
                Err(stop) => return Outcome::Stopped(stop),
            }
            if let Some(value) = self.bus.host_request.take() {
                return if value & 1 == 1 {
                    Outcome::Exited { code: value >> 1 }
                } else {
                    Outcome::UnsupportedHostCall { value }
                };
            }
        }
        Outcome::StepLimit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tohost_exit_codes() {
        let mut machine = Machine::new(64);
        machine.bus.tohost = Some(RAM_BASE + 32);

        machine.bus.store(RAM_BASE + 32, Size::Word, 1).unwrap();
        assert_eq!(machine.bus.host_request.take(), Some(1));
        machine.bus.store(RAM_BASE + 32, Size::Word, 0).unwrap();
        assert_eq!(machine.bus.host_request, None);
    }

    #[test]
    fn accesses_outside_ram_fault() {
        let mut machine = Machine::new(16);
        assert!(machine.bus.load(RAM_BASE + 12, Size::Word).is_ok());
        assert_eq!(
            machine.bus.load(RAM_BASE + 13, Size::Word),
            Err(BusFault {
                addr: RAM_BASE + 13
            })
        );
        assert_eq!(machine.bus.load(0, Size::Byte), Err(BusFault { addr: 0 }));
        assert_eq!(
            machine.load_raw(RAM_BASE + 8, &[0; 9]),
            Err(LoadError::OutsideRam {
                addr: RAM_BASE + 8,
                len: 9
            })
        );
    }
}
