//! Booting a Linux kernel: loading the `Image`, the initramfs and a
//! generated device tree, and putting the hart in the state `OpenSBI` would
//! leave it in.

use alloc::format;
use alloc::vec::Vec;

use rvpod_core::csr::{MENVCFG_STCE, mstatus};
use rvpod_core::{Privilege, irq};

use crate::bus::{PLIC_BASE, RAM_BASE, UART_BASE, UART_IRQ, VIRTIO_BASE, VIRTIO_IRQ};
use crate::fdt::Fdt;
use crate::{LoadError, Machine};
use rvpod_devices::{plic, uart, virtio};

/// The timebase advertised in the device tree: `mtime` ticks per second.
pub const TIMEBASE_HZ: u32 = 10_000_000;

/// The RISC-V `Image` header (`Documentation/arch/riscv/boot-image-header.rst`).
const IMAGE_MAGIC2: &[u8; 4] = b"RSC\x05";
const IMAGE_MAGIC2_OFFSET: usize = 56;
const IMAGE_HEADER_SIZE: usize = 64;
/// Where to load the kernel if its header gives no offset: 2 MiB into RAM.
const DEFAULT_TEXT_OFFSET: u64 = 0x20_0000;
const PAGE: u64 = 4096;

/// Exceptions the SBI firmware would delegate to S-mode: everything except
/// `ECALL` from S-mode (the SBI itself) and from M-mode.
const MEDELEG: u64 = 1 << 0
    | 1 << 1
    | 1 << 2
    | 1 << 3
    | 1 << 4
    | 1 << 5
    | 1 << 6
    | 1 << 7
    | 1 << 8
    | 1 << 12
    | 1 << 13
    | 1 << 15;

/// The ISA extensions the device tree advertises: everything the hart
/// implements.
const ISA_EXTENSIONS: [&str; 10] = [
    "i", "m", "a", "f", "d", "c", "zicsr", "zifencei", "zicntr", "sstc",
];

const PHANDLE_CPU_INTC: u32 = 1;
const PHANDLE_PLIC: u32 = 2;

/// A kernel, an optional initramfs and a command line.
#[derive(Clone, Copy, Debug)]
pub struct LinuxImage<'a> {
    /// A RISC-V Linux `Image` (`arch/riscv/boot/Image`).
    pub kernel: &'a [u8],
    /// A cpio initramfs, possibly compressed.
    pub initrd: Option<&'a [u8]>,
    pub cmdline: &'a str,
}

impl Machine {
    /// Loads a Linux kernel and starts the hart at its entry point in
    /// S-mode, with `a0` = hart ID and `a1` = the device tree.
    ///
    /// The SBI is served by the host from now on (see
    /// [`rvpod_core::Hart::sbi_in_host`]).
    ///
    /// # Errors
    /// Returns [`LoadError`] if the kernel is not an `Image` or the kernel,
    /// initramfs and device tree do not fit in RAM.
    ///
    /// # Panics
    /// Never in practice: only if the header slice is not 8 bytes.
    pub fn boot_linux(&mut self, image: &LinuxImage<'_>) -> Result<(), LoadError> {
        let kernel = image.kernel;
        if kernel.len() < IMAGE_HEADER_SIZE {
            return Err(LoadError::NotLinuxImage);
        }
        let field = |at: usize| u64::from_le_bytes(kernel[at..at + 8].try_into().expect("8 bytes"));
        let has_header = &kernel[IMAGE_MAGIC2_OFFSET..IMAGE_MAGIC2_OFFSET + 4] == IMAGE_MAGIC2;
        let (text_offset, image_size) = if has_header {
            (field(8), field(16))
        } else {
            (DEFAULT_TEXT_OFFSET, 0)
        };
        let kernel_addr = RAM_BASE + text_offset;
        // The kernel occupies more than the file once BSS is counted; the
        // header's image_size covers it.
        let kernel_end = kernel_addr.saturating_add((kernel.len() as u64).max(image_size));

        // The initramfs goes at the top of RAM, the device tree below it.
        // Everything is placed and checked before any byte is written.
        let ram_end = RAM_BASE + self.bus.ram.len() as u64;
        let too_big = |len: usize| LoadError::OutsideRam {
            addr: RAM_BASE,
            len: len as u64,
        };
        let initrd = match image.initrd {
            Some(initrd) => {
                let start = ram_end
                    .checked_sub(initrd.len() as u64)
                    .ok_or(too_big(initrd.len()))?
                    & !(PAGE - 1);
                Some((start, start + initrd.len() as u64, initrd))
            }
            None => None,
        };
        let dtb = self.device_tree(image.cmdline, initrd.map(|(start, end, _)| (start, end)));
        let below = initrd.map_or(ram_end, |(start, _, _)| start);
        let dtb_addr = below
            .checked_sub(dtb.len() as u64)
            .ok_or(too_big(dtb.len()))?
            & !(PAGE - 1);
        if kernel_end > ram_end || dtb_addr < kernel_end {
            return Err(LoadError::OutsideRam {
                addr: kernel_addr,
                len: kernel_end - kernel_addr,
            });
        }

        self.load_raw(kernel_addr, kernel)?;
        if let Some((start, _, bytes)) = initrd {
            self.load_raw(start, bytes)?;
        }
        self.load_raw(dtb_addr, &dtb)?;

        let hart = &mut self.hart;
        hart.pc = kernel_addr;
        hart.privilege = Privilege::Supervisor;
        hart.x[10] = 0;
        hart.x[11] = dtb_addr;
        hart.sbi_in_host = true;
        let csr = &mut hart.csr;
        csr.medeleg = MEDELEG;
        csr.mideleg = 1 << irq::SSI | 1 << irq::STI | 1 << irq::SEI;
        // Let S-mode read cycle, time and instret, and use Sstc.
        csr.mcounteren = 0b111;
        csr.menvcfg |= MENVCFG_STCE;
        csr.mstatus &= !(mstatus::MIE | mstatus::MPRV);
        hart.flush_tlb();
        Ok(())
    }

    /// Builds the device tree for this machine.
    pub(crate) fn device_tree(&self, cmdline: &str, initrd: Option<(u64, u64)>) -> Vec<u8> {
        let virtio_slots = self.bus.virtio.len();
        let ram_size = self.bus.ram.len() as u64;
        let reg = |base: u64, size: u64| {
            [
                (base >> 32) as u32,
                base as u32,
                (size >> 32) as u32,
                size as u32,
            ]
        };

        let mut fdt = Fdt::new();
        fdt.begin_node("");
        fdt.prop_u32("#address-cells", 2);
        fdt.prop_u32("#size-cells", 2);
        fdt.prop_str("compatible", "rvpod,virt");
        fdt.prop_str("model", "rvpod");

        fdt.begin_node("chosen");
        fdt.prop_str("bootargs", cmdline);
        fdt.prop_str("stdout-path", &format!("/soc/serial@{UART_BASE:x}"));
        if let Some((start, end)) = initrd {
            fdt.prop_u64("linux,initrd-start", start);
            fdt.prop_u64("linux,initrd-end", end);
        }
        fdt.end_node();

        fdt.begin_node(&format!("memory@{RAM_BASE:x}"));
        fdt.prop_str("device_type", "memory");
        fdt.prop_cells("reg", &reg(RAM_BASE, ram_size));
        fdt.end_node();

        fdt.begin_node("cpus");
        fdt.prop_u32("#address-cells", 1);
        fdt.prop_u32("#size-cells", 0);
        fdt.prop_u32("timebase-frequency", TIMEBASE_HZ);
        fdt.begin_node("cpu@0");
        fdt.prop_str("device_type", "cpu");
        fdt.prop_u32("reg", 0);
        fdt.prop_str("status", "okay");
        fdt.prop_str("compatible", "riscv");
        fdt.prop_str("riscv,isa", "rv64imafdc_zicsr_zifencei_zicntr_sstc");
        fdt.prop_str("riscv,isa-base", "rv64i");
        fdt.prop_strs("riscv,isa-extensions", &ISA_EXTENSIONS);
        fdt.prop_str("mmu-type", "riscv,sv39");
        fdt.begin_node("interrupt-controller");
        fdt.prop_u32("#interrupt-cells", 1);
        fdt.prop_empty("interrupt-controller");
        fdt.prop_str("compatible", "riscv,cpu-intc");
        fdt.prop_u32("phandle", PHANDLE_CPU_INTC);
        fdt.end_node();
        fdt.end_node();
        fdt.end_node();

        fdt.begin_node("soc");
        fdt.prop_u32("#address-cells", 2);
        fdt.prop_u32("#size-cells", 2);
        fdt.prop_str("compatible", "simple-bus");
        fdt.prop_empty("ranges");

        // No CLINT node: an S-mode guest takes its timer from Sstc or the
        // SBI, and with no PMP to fence it off, a guest driving the CLINT
        // would raise M-mode interrupts that nothing can take.

        fdt.begin_node(&format!("plic@{PLIC_BASE:x}"));
        fdt.prop_strs("compatible", &["sifive,plic-1.0.0", "riscv,plic0"]);
        fdt.prop_cells("reg", &reg(PLIC_BASE, plic::SIZE));
        fdt.prop_u32("#address-cells", 0);
        fdt.prop_u32("#interrupt-cells", 1);
        fdt.prop_empty("interrupt-controller");
        // Context 0 is M-mode external, context 1 S-mode external.
        fdt.prop_cells(
            "interrupts-extended",
            &[
                PHANDLE_CPU_INTC,
                irq::MEI as u32,
                PHANDLE_CPU_INTC,
                irq::SEI as u32,
            ],
        );
        fdt.prop_u32("riscv,ndev", (plic::SOURCES - 1) as u32);
        fdt.prop_u32("phandle", PHANDLE_PLIC);
        fdt.end_node();

        fdt.begin_node(&format!("serial@{UART_BASE:x}"));
        fdt.prop_str("compatible", "ns16550a");
        fdt.prop_cells("reg", &reg(UART_BASE, uart::SIZE));
        fdt.prop_u32("clock-frequency", 3_686_400);
        fdt.prop_u32("interrupts", UART_IRQ as u32);
        fdt.prop_u32("interrupt-parent", PHANDLE_PLIC);
        fdt.end_node();

        for slot in 0..virtio_slots {
            let base = VIRTIO_BASE + slot as u64 * virtio::SIZE;
            fdt.begin_node(&format!("virtio_mmio@{base:x}"));
            fdt.prop_str("compatible", "virtio,mmio");
            fdt.prop_cells("reg", &reg(base, virtio::SIZE));
            fdt.prop_u32("interrupts", (VIRTIO_IRQ + slot) as u32);
            fdt.prop_u32("interrupt-parent", PHANDLE_PLIC);
            fdt.end_node();
        }

        fdt.end_node(); // soc
        fdt.end_node(); // root
        fdt.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_kernel() -> Vec<u8> {
        let mut image = alloc::vec![0u8; 4096];
        image[8..16].copy_from_slice(&DEFAULT_TEXT_OFFSET.to_le_bytes());
        image[IMAGE_MAGIC2_OFFSET..IMAGE_MAGIC2_OFFSET + 4].copy_from_slice(IMAGE_MAGIC2);
        image
    }

    #[test]
    fn places_kernel_initrd_and_device_tree() {
        let mut machine = Machine::new(64 << 20);
        let kernel = fake_kernel();
        let initrd = [7u8; 5000];
        machine
            .boot_linux(&LinuxImage {
                kernel: &kernel,
                initrd: Some(&initrd),
                cmdline: "console=ttyS0",
            })
            .unwrap();

        let hart = &machine.hart;
        assert_eq!(hart.pc, RAM_BASE + DEFAULT_TEXT_OFFSET);
        assert_eq!(hart.privilege, Privilege::Supervisor);
        assert!(hart.sbi_in_host);

        let dtb = hart.x[11];
        let at = |addr: u64| (addr - RAM_BASE) as usize;
        assert_eq!(
            &machine.bus.ram[at(dtb)..at(dtb) + 4],
            &0xd00d_feed_u32.to_be_bytes()
        );
        assert_eq!(dtb % PAGE, 0);
        let initrd_start = (RAM_BASE + (64 << 20) - 5000) & !(PAGE - 1);
        assert_eq!(machine.bus.ram[at(initrd_start)], 7);
        assert!(dtb < initrd_start);
    }

    #[test]
    fn checks_the_kernel_footprint_before_writing_anything() {
        // A 4 KiB file whose image_size claims 30 MiB of BSS, in 32 MiB of
        // RAM with a 2 MiB initramfs: the initramfs would land in the BSS.
        let mut kernel = fake_kernel();
        kernel[16..24].copy_from_slice(&(30u64 << 20).to_le_bytes());
        let initrd = alloc::vec![1u8; 2 << 20];
        let mut machine = Machine::new(32 << 20);
        let image = LinuxImage {
            kernel: &kernel,
            initrd: Some(&initrd),
            cmdline: "",
        };
        assert!(matches!(
            machine.boot_linux(&image),
            Err(LoadError::OutsideRam { .. })
        ));
        assert!(machine.bus.ram.iter().all(|&b| b == 0), "nothing written");
    }

    #[test]
    fn rejects_tiny_images() {
        let mut machine = Machine::new(64 << 20);
        let image = LinuxImage {
            kernel: &[0; 16],
            initrd: None,
            cmdline: "",
        };
        assert_eq!(machine.boot_linux(&image), Err(LoadError::NotLinuxImage));
    }
}
