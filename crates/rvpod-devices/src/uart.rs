//! A 16550-compatible UART, enough for Linux's `8250` driver and `earlycon`.
//!
//! Bytes the guest transmits are collected in [`Uart16550::output`] for the
//! host to drain; bytes the host [`push`](Uart16550::push)es are received
//! by the guest. There is no baud-rate timing: transmission is instant and
//! the receive FIFO is unbounded.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use rvpod_state::{Reader, StateError, Writer};

/// Size of the UART's MMIO region.
pub const SIZE: u64 = 0x100;

const RBR_THR_DLL: u64 = 0;
const IER_DLM: u64 = 1;
const IIR_FCR: u64 = 2;
const LCR: u64 = 3;
const MCR: u64 = 4;
const LSR: u64 = 5;
const MSR: u64 = 6;
const SCR: u64 = 7;

const IER_RDA: u8 = 1 << 0;
const IER_THRE: u8 = 1 << 1;
const LCR_DLAB: u8 = 1 << 7;
const LSR_DR: u8 = 1 << 0;
const LSR_THRE: u8 = 1 << 5;
const LSR_TEMT: u8 = 1 << 6;
const IIR_NONE: u8 = 0x01;
const IIR_THRE: u8 = 0x02;
const IIR_RDA: u8 = 0x04;
/// IIR bits 7:6 report the FIFOs as enabled.
const IIR_FIFO: u8 = 0xc0;

/// 16550 state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Uart16550 {
    rx: VecDeque<u8>,
    /// Bytes transmitted by the guest, not yet taken by the host.
    pub output: Vec<u8>,
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    fifo_enabled: bool,
    /// The transmitter-empty interrupt is raised until IIR reports it or
    /// THR is written.
    thre_pending: bool,
}

impl Uart16550 {
    /// Writes the registers, the receive FIFO and the bytes the guest has
    /// transmitted that the host has not yet taken.
    pub fn save_state(&self, w: &mut Writer) {
        for v in [self.ier, self.lcr, self.mcr, self.scr, self.dll, self.dlm] {
            w.u8(v);
        }
        w.bool(self.fifo_enabled);
        w.bool(self.thre_pending);
        let rx: Vec<u8> = self.rx.iter().copied().collect();
        w.bytes(&rx);
        w.bytes(&self.output);
    }

    /// Reads what [`Uart16550::save_state`] wrote.
    ///
    /// # Errors
    /// [`StateError`] if the input is short or malformed.
    pub fn load_state(r: &mut Reader<'_>) -> Result<Self, StateError> {
        let (ier, lcr, mcr, scr, dll, dlm) = (r.u8()?, r.u8()?, r.u8()?, r.u8()?, r.u8()?, r.u8()?);
        let fifo_enabled = r.bool()?;
        let thre_pending = r.bool()?;
        let rx = r.bytes()?.iter().copied().collect();
        let output = r.bytes()?.to_vec();
        Ok(Self {
            rx,
            output,
            ier,
            lcr,
            mcr,
            scr,
            dll,
            dlm,
            fifo_enabled,
            thre_pending,
        })
    }

    /// Queues bytes for the guest to receive.
    pub fn push(&mut self, bytes: &[u8]) {
        self.rx.extend(bytes);
    }

    /// Takes the next received byte, for a console that bypasses the
    /// registers (the SBI debug console).
    pub fn pop_input(&mut self) -> Option<u8> {
        self.rx.pop_front()
    }

    /// Whether the UART's interrupt line is high.
    #[must_use]
    pub fn interrupt(&self) -> bool {
        self.interrupt_id() != IIR_NONE
    }

    fn interrupt_id(&self) -> u8 {
        if self.ier & IER_RDA != 0 && !self.rx.is_empty() {
            IIR_RDA
        } else if self.ier & IER_THRE != 0 && self.thre_pending {
            IIR_THRE
        } else {
            IIR_NONE
        }
    }

    /// Reads the byte register at `offset`.
    pub fn read(&mut self, offset: u64) -> u8 {
        let dlab = self.lcr & LCR_DLAB != 0;
        match offset {
            RBR_THR_DLL if dlab => self.dll,
            RBR_THR_DLL => self.rx.pop_front().unwrap_or(0),
            IER_DLM if dlab => self.dlm,
            IER_DLM => self.ier,
            IIR_FCR => {
                let id = self.interrupt_id();
                // Reading IIR acknowledges a transmitter-empty interrupt.
                if id == IIR_THRE {
                    self.thre_pending = false;
                }
                id | if self.fifo_enabled { IIR_FIFO } else { 0 }
            }
            LCR => self.lcr,
            MCR => self.mcr,
            LSR => LSR_THRE | LSR_TEMT | if self.rx.is_empty() { 0 } else { LSR_DR },
            // DCD, DSR and CTS asserted: a cable is plugged in.
            MSR => 0xb0,
            SCR => self.scr,
            _ => 0,
        }
    }

    /// Writes the byte register at `offset`.
    pub fn write(&mut self, offset: u64, value: u8) {
        let dlab = self.lcr & LCR_DLAB != 0;
        match offset {
            RBR_THR_DLL if dlab => self.dll = value,
            RBR_THR_DLL => {
                self.output.push(value);
                // The byte leaves at once, so the holding register is empty again.
                self.thre_pending = true;
            }
            IER_DLM if dlab => self.dlm = value,
            IER_DLM => {
                // Enabling the THRE interrupt while THR is empty raises it.
                if value & IER_THRE != 0 && self.ier & IER_THRE == 0 {
                    self.thre_pending = true;
                }
                self.ier = value & 0x0f;
            }
            IIR_FCR => {
                self.fifo_enabled = value & 1 != 0;
                if value & 0b10 != 0 {
                    self.rx.clear();
                }
            }
            LCR => self.lcr = value,
            MCR => self.mcr = value,
            SCR => self.scr = value,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transmit_and_receive() {
        let mut uart = Uart16550::default();
        for &b in b"ok\n" {
            uart.write(RBR_THR_DLL, b);
        }
        assert_eq!(uart.output, b"ok\n");
        assert_eq!(uart.read(LSR) & LSR_DR, 0);
        uart.push(b"hi");
        assert_ne!(uart.read(LSR) & LSR_DR, 0);
        assert_eq!(uart.read(RBR_THR_DLL), b'h');
        assert_eq!(uart.read(RBR_THR_DLL), b'i');
        assert_eq!(uart.read(LSR) & LSR_DR, 0);
    }

    #[test]
    fn state_round_trips_with_fifos_and_unread_output() {
        let mut uart = Uart16550::default();
        uart.write(IIR_FCR, 1);
        uart.write(IER_DLM, IER_RDA | IER_THRE);
        uart.write(LCR, 0x03);
        uart.write(SCR, 0x5a);
        uart.write(RBR_THR_DLL, b'q');
        uart.push(b"pending");
        let mut w = Writer::new();
        uart.save_state(&mut w);
        let mut loaded = Uart16550::load_state(&mut Reader::new(w.as_bytes())).unwrap();
        assert_eq!(loaded, uart);
        assert_eq!(loaded.read(RBR_THR_DLL), b'p');
        assert!(Uart16550::load_state(&mut Reader::new(&w.as_bytes()[..9])).is_err());
    }

    #[test]
    fn divisor_latch_shadows_data_registers() {
        let mut uart = Uart16550::default();
        uart.write(LCR, LCR_DLAB);
        uart.write(RBR_THR_DLL, 0x0c);
        assert!(uart.output.is_empty());
        assert_eq!(uart.read(RBR_THR_DLL), 0x0c);
        uart.write(LCR, 0x03);
        uart.write(RBR_THR_DLL, b'x');
        assert_eq!(uart.output, b"x");
    }

    #[test]
    fn interrupts() {
        let mut uart = Uart16550::default();
        uart.push(b"a");
        assert!(!uart.interrupt(), "disabled until IER says otherwise");
        uart.write(IER_DLM, IER_RDA);
        assert!(uart.interrupt());
        assert_eq!(uart.read(IIR_FCR) & 0x0f, IIR_RDA);
        uart.read(RBR_THR_DLL);
        assert!(!uart.interrupt());

        uart.write(IER_DLM, IER_RDA | IER_THRE);
        assert_eq!(uart.read(IIR_FCR) & 0x0f, IIR_THRE);
        assert!(!uart.interrupt(), "reading IIR acknowledges THRE");
        uart.write(RBR_THR_DLL, b'z');
        assert!(uart.interrupt());
    }
}
