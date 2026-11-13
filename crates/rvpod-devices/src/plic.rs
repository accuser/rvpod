//! The platform-level interrupt controller (PLIC), laid out as on QEMU
//! `virt`, for one hart with two contexts: 0 is M-mode, 1 is S-mode.
//!
//! | Offset                       | Register                        |
//! | ---------------------------- | ------------------------------- |
//! | `0x000000 + 4·source`        | priority                        |
//! | `0x001000`                   | pending bits (read-only)        |
//! | `0x002000 + 0x80·context`    | enable bits                     |
//! | `0x200000 + 0x1000·context`  | priority threshold              |
//! | `0x200004 + 0x1000·context`  | claim (read) / complete (write) |
//!
//! Sources are level-triggered: a source becomes pending when its line is
//! high and it is not already being served, stops being pending when a
//! context claims it, and can become pending again once that context
//! completes it.

/// Size of the PLIC's MMIO region.
use rvpod_state::{Reader, StateError, Writer};

pub const SIZE: u64 = 0x40_0000;

/// Number of interrupt sources, including the reserved source 0.
pub const SOURCES: usize = 32;
/// Number of contexts: hart 0 M-mode and hart 0 S-mode.
pub const CONTEXTS: usize = 2;

const PRIORITY: u64 = 0x0;
const PENDING: u64 = 0x1000;
const ENABLE: u64 = 0x2000;
const ENABLE_STRIDE: u64 = 0x80;
const CONTEXT: u64 = 0x20_0000;
const CONTEXT_STRIDE: u64 = 0x1000;
/// Priorities and thresholds are 3 bits wide, as on QEMU `virt`.
const PRIORITY_MASK: u32 = 0b111;

/// PLIC state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plic {
    priority: [u32; SOURCES],
    /// The current level of each source's interrupt line.
    level: u32,
    pending: u32,
    /// Sources claimed and not yet completed.
    in_service: u32,
    enable: [u32; CONTEXTS],
    threshold: [u32; CONTEXTS],
}

impl Plic {
    /// Writes priorities, the line levels, pending and in-service bits, and
    /// each context's enables and threshold.
    pub fn save_state(&self, w: &mut Writer) {
        for &p in &self.priority {
            w.u32(p);
        }
        w.u32(self.level);
        w.u32(self.pending);
        w.u32(self.in_service);
        for &e in &self.enable {
            w.u32(e);
        }
        for &t in &self.threshold {
            w.u32(t);
        }
    }

    /// Reads what [`Plic::save_state`] wrote.
    ///
    /// # Errors
    /// [`StateError`] if the input is short, or a priority or threshold is
    /// out of range, or source 0 (which does not exist) is set anywhere.
    pub fn load_state(r: &mut Reader<'_>) -> Result<Self, StateError> {
        let mut plic = Self::default();
        for p in &mut plic.priority {
            *p = r.u32()?;
        }
        plic.level = r.u32()?;
        plic.pending = r.u32()?;
        plic.in_service = r.u32()?;
        for e in &mut plic.enable {
            *e = r.u32()?;
        }
        for t in &mut plic.threshold {
            *t = r.u32()?;
        }
        let bad_priority = plic
            .priority
            .iter()
            .chain(&plic.threshold)
            .any(|&p| p & !PRIORITY_MASK != 0);
        let source_zero = (plic.level | plic.pending | plic.in_service) & 1 != 0
            || plic.enable.iter().any(|&e| e & 1 != 0)
            || plic.priority[0] != 0;
        if bad_priority || source_zero {
            return Err(StateError::Invalid("a PLIC register out of range"));
        }
        Ok(plic)
    }

    /// Sets the level of `source`'s interrupt line.
    pub fn set_level(&mut self, source: usize, high: bool) {
        if source == 0 || source >= SOURCES {
            return;
        }
        let bit = 1 << source;
        if high {
            self.level |= bit;
            if self.in_service & bit == 0 {
                self.pending |= bit;
            }
        } else {
            self.level &= !bit;
            self.pending &= !bit;
        }
    }

    /// Whether `context` has an interrupt to take: an enabled pending
    /// source whose priority exceeds the context's threshold.
    #[must_use]
    pub fn interrupt(&self, context: usize) -> bool {
        self.best(context).is_some()
    }

    /// The highest-priority claimable source for `context` (lowest ID wins
    /// ties).
    fn best(&self, context: usize) -> Option<usize> {
        let candidates = self.pending & self.enable[context];
        let mut best: Option<(u32, usize)> = None;
        for source in 1..SOURCES {
            let priority = self.priority[source];
            if candidates & (1 << source) != 0
                && priority > self.threshold[context]
                && best.is_none_or(|(p, _)| priority > p)
            {
                best = Some((priority, source));
            }
        }
        best.map(|(_, source)| source)
    }

    /// Reads a 32-bit register at `offset`. Unmapped offsets read as zero.
    pub fn read(&mut self, offset: u64) -> u32 {
        match offset {
            o if o < PENDING => self
                .priority
                .get(index(o - PRIORITY, 4))
                .copied()
                .unwrap_or(0),
            PENDING => self.pending,
            o if (ENABLE..ENABLE + ENABLE_STRIDE * CONTEXTS as u64).contains(&o) => {
                let context = index(o - ENABLE, ENABLE_STRIDE);
                if (o - ENABLE).is_multiple_of(ENABLE_STRIDE) {
                    self.enable[context]
                } else {
                    0
                }
            }
            o if (CONTEXT..CONTEXT + CONTEXT_STRIDE * CONTEXTS as u64).contains(&o) => {
                let context = index(o - CONTEXT, CONTEXT_STRIDE);
                match (o - CONTEXT) % CONTEXT_STRIDE {
                    0 => self.threshold[context],
                    4 => self.claim(context),
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    /// Writes a 32-bit register at `offset`.
    pub fn write(&mut self, offset: u64, value: u32) {
        match offset {
            o if o < PENDING => {
                let source = index(o - PRIORITY, 4);
                if (1..SOURCES).contains(&source) {
                    self.priority[source] = value & PRIORITY_MASK;
                }
            }
            o if (ENABLE..ENABLE + ENABLE_STRIDE * CONTEXTS as u64).contains(&o) => {
                if (o - ENABLE).is_multiple_of(ENABLE_STRIDE) {
                    // Source 0 does not exist.
                    self.enable[index(o - ENABLE, ENABLE_STRIDE)] = value & !1;
                }
            }
            o if (CONTEXT..CONTEXT + CONTEXT_STRIDE * CONTEXTS as u64).contains(&o) => {
                let context = index(o - CONTEXT, CONTEXT_STRIDE);
                match (o - CONTEXT) % CONTEXT_STRIDE {
                    0 => self.threshold[context] = value & PRIORITY_MASK,
                    4 => self.complete(value as usize),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn claim(&mut self, context: usize) -> u32 {
        let Some(source) = self.best(context) else {
            return 0;
        };
        let bit = 1 << source;
        self.pending &= !bit;
        self.in_service |= bit;
        source as u32
    }

    fn complete(&mut self, source: usize) {
        if source == 0 || source >= SOURCES {
            return;
        }
        let bit = 1 << source;
        self.in_service &= !bit;
        if self.level & bit != 0 {
            self.pending |= bit;
        }
    }
}

fn index(offset: u64, stride: u64) -> usize {
    usize::try_from(offset / stride).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UART: usize = 10;

    fn plic_with_uart_enabled(context: usize) -> Plic {
        let mut plic = Plic::default();
        plic.write(4 * UART as u64, 1);
        plic.write(ENABLE + ENABLE_STRIDE * context as u64, 1 << UART);
        plic
    }

    #[test]
    fn claim_and_complete_a_level_triggered_source() {
        let mut plic = plic_with_uart_enabled(1);
        assert!(!plic.interrupt(1));
        plic.set_level(UART, true);
        assert!(plic.interrupt(1));
        assert!(!plic.interrupt(0), "not enabled for M-mode");

        let claim = CONTEXT + CONTEXT_STRIDE + 4;
        assert_eq!(plic.read(claim), UART as u32);
        assert!(!plic.interrupt(1), "claimed sources stop pending");
        assert_eq!(plic.read(claim), 0);

        // Still high at completion: pending again.
        plic.write(claim, UART as u32);
        assert!(plic.interrupt(1));
        plic.read(claim);
        plic.set_level(UART, false);
        plic.write(claim, UART as u32);
        assert!(!plic.interrupt(1));
    }

    #[test]
    fn state_round_trips_in_the_middle_of_a_claim() {
        let mut plic = plic_with_uart_enabled(1);
        plic.set_level(UART, true);
        plic.write(CONTEXT + CONTEXT_STRIDE, 0);
        assert_eq!(plic.read(CONTEXT + CONTEXT_STRIDE + 4), UART as u32);
        let mut w = Writer::new();
        plic.save_state(&mut w);
        let loaded = Plic::load_state(&mut Reader::new(w.as_bytes())).unwrap();
        assert_eq!(loaded, plic);
        // Source 0 does not exist, and priorities are 3 bits.
        for bad_at in [0, 4 * 5] {
            let mut bytes = w.as_bytes().to_vec();
            bytes[bad_at] = 0x40;
            assert!(
                Plic::load_state(&mut Reader::new(&bytes)).is_err(),
                "{bad_at}"
            );
        }
    }

    #[test]
    fn threshold_and_priority() {
        let mut plic = plic_with_uart_enabled(1);
        plic.set_level(UART, true);
        plic.write(CONTEXT + CONTEXT_STRIDE, 1);
        assert!(!plic.interrupt(1), "priority must exceed the threshold");
        plic.write(4 * UART as u64, 2);
        assert!(plic.interrupt(1));
        // Priority 0 means never.
        plic.write(4 * UART as u64, 0);
        plic.write(CONTEXT + CONTEXT_STRIDE, 0);
        assert!(!plic.interrupt(1));
    }
}
