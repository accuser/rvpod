//! The rvpod board: RAM, the physical memory map, devices and boot.
//!
//! # Memory map
//!
//! | Region   | Base          | Size          |
//! | -------- | ------------- | ------------- |
//! | CLINT    | `0x0200_0000` | 64 KiB        |
//! | PLIC     | `0x0c00_0000` | 4 MiB         |
//! | UART0    | `0x1000_0000` | 256 B, IRQ 10 |
//! | virtio n | `0x1000_1000` + n × `0x1000` | 4 KiB each, IRQ 1 + n |
//! | RAM      | `0x8000_0000` | configurable  |
//!
//! Up to eight virtio-mmio devices (disks, an entropy source, the agent's
//! console, a network interface) are added
//! with [`Machine::add_virtio`] before boot; the device tree lists the
//! populated slots.
//!
//! Bare-metal programs (such as `riscv-tests`) are loaded with
//! [`Machine::load_elf`] and report through the HTIF `tohost` word. A Linux
//! kernel is started with [`Machine::boot_linux`], which builds the device
//! tree and serves the SBI from Rust instead of running M-mode firmware.
//!
//! # Snapshots
//!
//! [`Machine::save_state`] and [`Machine::restore_state`] save and restore
//! everything the guest can observe except RAM and the host's backends; the
//! `rvpod-snapshot` crate puts them, RAM and the disks in a file. The
//! documentation at the top of `src/state.rs` lists what is and is not saved.
//!
//! # Time
//!
//! `mtime` advances by one tick per step, so time is deterministic: the
//! same program sees the same clock on every run. The device tree
//! advertises a 10 MHz timebase.
//!
//! When the hart executes `WFI` with nothing pending, the machine either
//! skips straight to the next timer deadline (the default, for tests and
//! batch runs), or, with [`Machine::pace_idle`] set, returns
//! [`Outcome::Waiting`] so an interactive host can sleep for that long, or
//! until input arrives, and then call [`Machine::advance_time`].

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod bus;
pub mod elf;
pub mod fdt;
mod linux;
mod state;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;

pub use bus::{
    CLINT_BASE, PLIC_BASE, RAM_BASE, UART_BASE, UART_IRQ, VIRTIO_BASE, VIRTIO_IRQ, VIRTIO_SLOTS,
};
pub use linux::{LinuxImage, TIMEBASE_HZ};
use rvpod_core::{Event, Hart, Privilege, Stop, Trap, irq};
use rvpod_devices::virtio::console::{self, Console};
use rvpod_devices::virtio::net::{self, Net};
use rvpod_devices::virtio::{Mmio, VirtioDevice};
pub use rvpod_sbi::Reset;
pub use state::{MachineState, RestoreError, SaveError};

use crate::bus::SystemBus;
use crate::elf::{Elf, ElfError};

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
    /// The guest asked the SBI to shut down or reboot.
    Reset(Reset),
    /// The hart is in `WFI` with nothing that can wake it except console
    /// input. Call [`Machine::console_input`] and run again.
    Idle,
    /// The hart is in `WFI` and the next timer deadline is `ticks` away.
    /// Only returned when [`Machine::pace_idle`] is set: the host waits
    /// (for at most that long, or until input arrives), then calls
    /// [`Machine::advance_time`] and runs again.
    Waiting { ticks: u64 },
    /// A trap reached M-mode while the SBI is served by the host, so there
    /// is no firmware to handle it. Always a bug in rvpod or the guest.
    MachineTrap(Trap),
    /// The step budget ran out first.
    StepLimit,
}

/// Why an image could not be loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadError {
    Elf(ElfError),
    /// The kernel image is too small to be a RISC-V Linux `Image`.
    NotLinuxImage,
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
            LoadError::NotLinuxImage => f.write_str("not a RISC-V Linux kernel Image"),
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

/// Every virtio-mmio slot is already in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotsFull;

impl fmt::Display for SlotsFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "all {VIRTIO_SLOTS} virtio slots are in use")
    }
}

/// A complete rvpod machine.
#[derive(Debug)]
pub struct Machine {
    pub hart: Hart,
    /// When set, an idle `WFI` returns [`Outcome::Waiting`] instead of
    /// skipping time ahead, so an interactive host can sleep rather than
    /// spin and keep guest time close to wall time while idle.
    pub pace_idle: bool,
    bus: SystemBus,
    /// The deadline set through the SBI timer call, in `mtime` ticks.
    sbi_timer: u64,
    /// External interrupt lines from the PLIC, as `mip` bits.
    external_mip: u64,
    /// The virtio slot of the guest agent's console, if there is one.
    agent_slot: Option<usize>,
    /// The virtio slot of the network interface, if there is one.
    net_slot: Option<usize>,
    reset: Option<Reset>,
}

impl Machine {
    /// A machine with `ram_size` bytes of zeroed RAM and the hart reset to
    /// [`RAM_BASE`].
    #[must_use]
    pub fn new(ram_size: usize) -> Self {
        Self {
            hart: Hart::new(RAM_BASE),
            pace_idle: false,
            bus: SystemBus::new(ram_size),
            sbi_timer: u64::MAX,
            external_mip: 0,
            agent_slot: None,
            net_slot: None,
            reset: None,
        }
    }

    /// Puts `device` in the next free virtio-mmio slot and returns the slot.
    /// Devices must be added before [`Machine::boot_linux`], which lists
    /// them in the device tree; Linux names disks in slot order
    /// (`/dev/vda`, `/dev/vdb`, ...).
    ///
    /// # Errors
    /// [`SlotsFull`] if all [`VIRTIO_SLOTS`] are taken.
    pub fn add_virtio(&mut self, device: Box<dyn VirtioDevice + Send>) -> Result<usize, SlotsFull> {
        if self.bus.virtio.len() >= VIRTIO_SLOTS {
            return Err(SlotsFull);
        }
        self.bus.virtio.push(Mmio::new(device));
        Ok(self.bus.virtio.len() - 1)
    }

    /// Processes `queue` of the device in virtio `slot` as if the guest had
    /// notified it. A host calls this when something a device was waiting
    /// for has arrived, such as a disk's data (see
    /// [`rvpod_devices::virtio::Ready`]); requests that were left queued are
    /// then tried again.
    ///
    /// # Panics
    /// If `slot` has no device; use a slot [`Machine::add_virtio`] returned.
    pub fn kick_virtio(&mut self, slot: usize, queue: usize) {
        self.bus.kick_virtio(slot, queue);
    }

    /// Adds the guest agent's control channel: a virtio-console device in
    /// the next free slot. The guest sees it as a `hvc` terminal (the agent
    /// expects `/dev/hvc1`, after the SBI console's `hvc0`).
    ///
    /// # Errors
    /// [`SlotsFull`] if all [`VIRTIO_SLOTS`] are taken.
    pub fn add_agent_channel(&mut self) -> Result<usize, SlotsFull> {
        let slot = self.add_virtio(Box::new(Console::default()))?;
        self.agent_slot = Some(slot);
        Ok(slot)
    }

    fn agent(&mut self) -> Option<&mut Console> {
        let slot = self.agent_slot?;
        self.bus.virtio[slot]
            .device_mut()
            .as_any_mut()
            .downcast_mut::<Console>()
    }

    /// How many bytes [`Machine::agent_send`] would take now (0 without an
    /// agent channel). A host that sends whole frames, which are of no use
    /// cut short and would corrupt the stream if the rest were sent later,
    /// checks this first.
    pub fn agent_room(&mut self) -> usize {
        self.agent().map_or(0, |agent| agent.input_room())
    }

    /// Sends bytes to the guest agent, as many as its channel's buffer
    /// takes ([`console::BUFFER_LIMIT`]), and returns how many that was.
    /// Without an agent channel ([`Machine::add_agent_channel`]) nothing is
    /// sent. A host should wait for the agent's `Ready` message (from
    /// [`Machine::agent_receive`]) before sending anything.
    pub fn agent_send(&mut self, bytes: &[u8]) -> usize {
        let Some(agent) = self.agent() else {
            return 0;
        };
        let taken = agent.push_input(bytes);
        let slot = self.agent_slot.unwrap_or_default();
        self.bus.kick_virtio(slot, console::RECEIVE_QUEUE);
        taken
    }

    /// Takes the bytes the guest agent has sent since the last call, and
    /// lets a guest that was held back by a full buffer carry on. A host that
    /// reassembles frames from them wants [`Machine::agent_receive_sessions`],
    /// which also says where the guest was reset.
    pub fn agent_receive(&mut self) -> Vec<u8> {
        let Some(output) = self.agent().map(Console::take_output) else {
            return Vec::new();
        };
        let slot = self.agent_slot.unwrap_or_default();
        self.bus.kick_virtio(slot, console::TRANSMIT_QUEUE);
        output
    }

    /// As [`Machine::agent_receive`], with the offsets in the bytes where the
    /// guest was reset and a new console session began. Feed both to
    /// `Deframer::push_sessions`.
    pub fn agent_receive_sessions(&mut self) -> (Vec<u8>, Vec<usize>) {
        let Some(output) = self.agent().map(Console::take_session_output) else {
            return (Vec::new(), Vec::new());
        };
        let slot = self.agent_slot.unwrap_or_default();
        self.bus.kick_virtio(slot, console::TRANSMIT_QUEUE);
        output
    }

    /// Adds the guest's network interface: a virtio-net device with hardware
    /// address `mac`, in the next free slot. The guest sees it as `eth0`. The
    /// host moves its frames with [`Machine::net_transmitted`] and
    /// [`Machine::net_receive`]; the network stack that answers them is the
    /// host's (`rvpod-net`), and is not part of the machine or its snapshots.
    ///
    /// # Errors
    /// [`SlotsFull`] if all [`VIRTIO_SLOTS`] are taken.
    pub fn add_net(&mut self, mac: [u8; 6]) -> Result<usize, SlotsFull> {
        let slot = self.add_virtio(Box::new(Net::new(mac)))?;
        self.net_slot = Some(slot);
        Ok(slot)
    }

    fn net(&mut self) -> Option<&mut Net> {
        let slot = self.net_slot?;
        self.bus.virtio[slot]
            .device_mut()
            .as_any_mut()
            .downcast_mut::<Net>()
    }

    /// Takes the Ethernet frames the guest has sent since the last call, and
    /// lets a guest that was held back by a full queue carry on. Empty
    /// without a network interface ([`Machine::add_net`]).
    pub fn net_transmitted(&mut self) -> Vec<Vec<u8>> {
        let Some(frames) = self.net().map(Net::take_transmitted) else {
            return Vec::new();
        };
        if !frames.is_empty() {
            let slot = self.net_slot.unwrap_or_default();
            self.bus.kick_virtio(slot, net::TRANSMIT_QUEUE);
        }
        frames
    }

    /// How many frames [`Machine::net_receive`] would take now.
    pub fn net_receive_room(&mut self) -> usize {
        self.net().map_or(0, |n| n.receive_room())
    }

    /// Queues an Ethernet frame for the guest and delivers it if the guest has
    /// a buffer for it. `false` (and the frame is dropped) if there is no
    /// interface, the guest is not taking frames, or the frame is not one
    /// the device carries.
    pub fn net_receive(&mut self, frame: Vec<u8>) -> bool {
        let Some(taken) = self.net().map(|n| n.push_received(frame)) else {
            return false;
        };
        if taken {
            let slot = self.net_slot.unwrap_or_default();
            self.bus.kick_virtio(slot, net::RECEIVE_QUEUE);
        }
        taken
    }

    /// The current platform time, in ticks of [`TIMEBASE_HZ`].
    #[must_use]
    pub fn time(&self) -> u64 {
        self.bus.mtime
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
            let outside = LoadError::OutsideRam {
                addr: segment.paddr,
                len: segment.mem_size,
            };
            let mem_len = usize::try_from(segment.mem_size).map_err(|_| outside)?;
            let range = self
                .bus
                .ram_range(segment.paddr, mem_len.max(segment.data.len()))
                .ok_or(outside)?;
            let ram = &mut self.bus.ram[range];
            ram[..segment.data.len()].copy_from_slice(segment.data);
            ram[segment.data.len()..].fill(0);
        }
        self.hart.flush_decode_cache();
        self.hart.pc = elf.entry;
        self.bus.tohost = elf.symbol("tohost");
        Ok(())
    }

    /// Takes the bytes the guest has written to its console (the UART and
    /// the SBI debug console) since the last call.
    pub fn console_output(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.bus.uart.output)
    }

    /// Queues bytes for the guest to read from its console.
    pub fn console_input(&mut self, bytes: &[u8]) {
        self.bus.uart.push(bytes);
        self.bus.irq_dirty = true;
    }

    /// Runs until the program exits or stops, the guest resets or idles with
    /// nothing to wake it, or `max_steps` steps (retired instructions plus
    /// traps) have run. `on_event` sees every step, for tracing.
    pub fn run(&mut self, max_steps: u64, mut on_event: impl FnMut(&Event)) -> Outcome {
        for _ in 0..max_steps {
            self.update_interrupts();
            match self.hart.step(&mut self.bus) {
                Ok(event) => {
                    on_event(&event);
                    if let Event::Trap(trap) = event
                        && self.hart.sbi_in_host
                        && trap.target == Privilege::Machine
                    {
                        return Outcome::MachineTrap(trap);
                    }
                }
                Err(Stop::SupervisorCall { .. }) => {
                    self.supervisor_call();
                    if let Some(reset) = self.reset.take() {
                        return Outcome::Reset(reset);
                    }
                }
                Err(stop) => return Outcome::Stopped(stop),
            }
            self.bus.mtime = self.bus.mtime.wrapping_add(1);

            if let Some(value) = self.bus.host_request.take() {
                return if value & 1 == 1 {
                    Outcome::Exited { code: value >> 1 }
                } else {
                    Outcome::UnsupportedHostCall { value }
                };
            }
            if core::mem::take(&mut self.hart.waiting)
                && let Some(outcome) = self.idle()
            {
                return outcome;
            }
        }
        Outcome::StepLimit
    }

    /// Drives the hart's `time` and device interrupt lines.
    fn update_interrupts(&mut self) {
        let mtime = self.bus.mtime;
        let csr = &mut self.hart.csr;
        csr.time = mtime;

        if core::mem::take(&mut self.bus.irq_dirty) {
            let plic = &mut self.bus.plic;
            plic.set_level(UART_IRQ, self.bus.uart.interrupt());
            for (slot, device) in self.bus.virtio.iter().enumerate() {
                plic.set_level(VIRTIO_IRQ + slot, device.interrupt());
            }
            self.external_mip =
                u64::from(plic.interrupt(0)) << irq::MEI | u64::from(plic.interrupt(1)) << irq::SEI;
        }
        let clint = &self.bus.clint;
        csr.mip_hw = self.external_mip
            | u64::from(clint.msip) << irq::MSI
            | u64::from(clint.mtip(mtime)) << irq::MTI;
        if mtime >= self.sbi_timer {
            csr.mip_sw |= 1 << irq::STI;
        }
    }

    /// Moves the platform timer forward by `ticks`, for a host that waited
    /// after [`Outcome::Waiting`].
    pub fn advance_time(&mut self, ticks: u64) {
        self.bus.mtime = self.bus.mtime.saturating_add(ticks);
    }

    /// The hart executed `WFI`. Returns `None` to keep running: an interrupt
    /// is already pending, or time was skipped to the next deadline.
    /// Otherwise tells the host to wait.
    fn idle(&mut self) -> Option<Outcome> {
        self.update_interrupts();
        let csr = &self.hart.csr;
        if csr.mip() & csr.mie != 0 {
            return None;
        }
        let mut deadline = self.bus.clint.mtimecmp.min(self.sbi_timer);
        if csr.sstc() {
            deadline = deadline.min(csr.stimecmp);
        }
        if deadline == u64::MAX {
            return Some(Outcome::Idle);
        }
        let ticks = deadline.saturating_sub(self.bus.mtime);
        if ticks == 0 {
            return None;
        }
        if self.pace_idle {
            return Some(Outcome::Waiting { ticks });
        }
        self.bus.mtime = deadline;
        None
    }

    /// Services an `ECALL` from S-mode as the SBI.
    fn supervisor_call(&mut self) {
        let x = &self.hart.x;
        let call = rvpod_sbi::Call {
            eid: x[17],
            fid: x[16],
            args: [x[10], x[11], x[12], x[13], x[14], x[15]],
        };
        let original_a1 = x[11];
        let mut host = SbiHost {
            hart: &mut self.hart,
            bus: &mut self.bus,
            sbi_timer: &mut self.sbi_timer,
            reset: &mut self.reset,
        };
        let ret = rvpod_sbi::handle(call, &mut host);
        // Legacy (v0.1) calls return only a0 and leave a1 alone.
        let a1 = if call.eid < 0x10 {
            original_a1
        } else {
            ret.value
        };
        self.hart.complete_supervisor_call(ret.error as u64, a1);
    }
}

/// The machine as the SBI sees it.
struct SbiHost<'a> {
    hart: &'a mut Hart,
    bus: &'a mut SystemBus,
    sbi_timer: &'a mut u64,
    reset: &'a mut Option<Reset>,
}

impl rvpod_sbi::Host for SbiHost<'_> {
    fn set_timer(&mut self, deadline: u64) {
        // With Sstc on, STIP follows stimecmp, so program that (as OpenSBI
        // does); otherwise raise STIP ourselves when the deadline passes.
        if self.hart.csr.sstc() {
            self.hart.csr.stimecmp = deadline;
        } else {
            *self.sbi_timer = deadline;
        }
        self.hart.csr.mip_sw &= !(1 << irq::STI);
    }

    fn console_write(&mut self, bytes: &[u8]) {
        self.bus.uart.output.extend_from_slice(bytes);
    }

    fn console_read(&mut self) -> Option<u8> {
        self.bus.uart.pop_input()
    }

    fn read_physical(&mut self, addr: u64, buf: &mut [u8]) -> bool {
        let Some(range) = self.bus.ram_range(addr, buf.len()) else {
            return false;
        };
        buf.copy_from_slice(&self.bus.ram[range]);
        true
    }

    fn write_physical(&mut self, addr: u64, buf: &[u8]) -> bool {
        let Some(range) = self.bus.ram_range(addr, buf.len()) else {
            return false;
        };
        self.bus.ram[range].copy_from_slice(buf);
        self.hart.flush_decode_cache();
        true
    }

    fn send_ipi(&mut self) {
        self.hart.csr.mip_sw |= 1 << irq::SSI;
    }

    fn flush_tlb(&mut self) {
        self.hart.flush_tlb();
    }

    fn flush_icache(&mut self) {
        self.hart.flush_decode_cache();
    }

    fn reset(&mut self, kind: Reset, _reason: u64) {
        *self.reset = Some(kind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_raw_rejects_images_outside_ram() {
        let mut machine = Machine::new(16);
        assert_eq!(
            machine.load_raw(RAM_BASE + 8, &[0; 9]),
            Err(LoadError::OutsideRam {
                addr: RAM_BASE + 8,
                len: 9
            })
        );
    }

    #[test]
    fn virtio_slots_are_mapped_in_order_and_limited() {
        use rvpod_core::{Bus, Size};
        use rvpod_devices::virtio::{Block, MemoryDisk};
        let disk = || Box::new(Block::new(Box::new(MemoryDisk(vec![0; 4096])), false, "t"));
        let mut machine = Machine::new(4096);
        assert_eq!(machine.add_virtio(disk()), Ok(0));
        let bus = &mut machine.bus;
        assert_eq!(bus.load(VIRTIO_BASE, Size::Word), Ok(0x7472_6976));
        assert_eq!(bus.load(VIRTIO_BASE + 8, Size::Word), Ok(2));
        // Slot 1 is empty, so it is not mapped.
        assert!(bus.load(VIRTIO_BASE + 0x1000, Size::Word).is_err());
        for slot in 1..VIRTIO_SLOTS {
            assert_eq!(machine.add_virtio(disk()), Ok(slot));
        }
        assert_eq!(machine.add_virtio(disk()), Err(SlotsFull));
        let dtb = machine.device_tree("", None);
        let text = String::from_utf8_lossy(&dtb);
        assert_eq!(text.matches("virtio,mmio").count(), VIRTIO_SLOTS);
    }

    #[test]
    fn wfi_skips_to_the_timer_deadline() {
        let mut machine = Machine::new(4096);
        // wfi; wfi
        machine
            .load_raw(RAM_BASE, &[0x73, 0x00, 0x50, 0x10, 0x73, 0x00, 0x50, 0x10])
            .unwrap();
        machine.bus.clint.mtimecmp = 1_000_000;
        assert_eq!(machine.run(1, |_| {}), Outcome::StepLimit);
        assert_eq!(machine.time(), 1_000_000);

        // With no deadline at all, the machine reports that it is idle.
        machine.bus.clint.mtimecmp = u64::MAX;
        assert_eq!(machine.run(1, |_| {}), Outcome::Idle);
    }

    #[test]
    fn paced_wfi_hands_the_wait_to_the_host() {
        let mut machine = Machine::new(4096);
        machine.pace_idle = true;
        // wfi; wfi
        machine
            .load_raw(RAM_BASE, &[0x73, 0x00, 0x50, 0x10, 0x73, 0x00, 0x50, 0x10])
            .unwrap();
        machine.bus.clint.mtimecmp = 1_000;
        assert_eq!(machine.run(10, |_| {}), Outcome::Waiting { ticks: 999 });
        assert_eq!(machine.time(), 1);
        machine.advance_time(999);
        assert_eq!(machine.time(), 1_000);
    }

    /// `ECALL` with the SBI TIME extension's `set_timer` from S-mode.
    fn sbi_set_timer(machine: &mut Machine, deadline: u64) {
        // ecall
        machine
            .load_raw(RAM_BASE, &[0x73, 0x00, 0x00, 0x00])
            .unwrap();
        let hart = &mut machine.hart;
        hart.pc = RAM_BASE;
        hart.privilege = Privilege::Supervisor;
        hart.sbi_in_host = true;
        hart.x[17] = rvpod_sbi::eid::TIME;
        hart.x[16] = 0;
        hart.x[10] = deadline;
        machine.run(1, |_| {});
        assert_eq!(machine.hart.x[10], 0, "set_timer succeeds");
    }

    #[test]
    fn sbi_set_timer_raises_stip_without_sstc() {
        let mut machine = Machine::new(4096);
        sbi_set_timer(&mut machine, 100);
        machine.bus.mtime = 100;
        machine.update_interrupts();
        assert_ne!(machine.hart.csr.mip() & (1 << irq::STI), 0);
    }

    #[test]
    fn sbi_set_timer_programs_stimecmp_with_sstc() {
        let mut machine = Machine::new(4096);
        machine.hart.csr.menvcfg |= rvpod_core::csr::MENVCFG_STCE;
        sbi_set_timer(&mut machine, 100);
        assert_eq!(machine.hart.csr.stimecmp, 100);
        machine.bus.mtime = 99;
        machine.update_interrupts();
        assert_eq!(machine.hart.csr.mip() & (1 << irq::STI), 0);
        machine.bus.mtime = 100;
        machine.update_interrupts();
        assert_ne!(machine.hart.csr.mip() & (1 << irq::STI), 0);
    }
}
