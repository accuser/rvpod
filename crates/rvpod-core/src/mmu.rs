//! Sv39 address translation and the software TLB.
//!
//! Translation follows the RISC-V privileged specification (section 10.3):
//! a three-level walk from `satp.PPN`, permission checks against the
//! effective privilege with `SUM` and `MXR`, and hardware updates of the
//! accessed and dirty bits. Svnapot and Svpbmt are not implemented, so their
//! PTE bits are reserved and fault.
//!
//! The TLB caches successful translations together with the leaf PTE's
//! R, W, X and U bits, and every hit re-checks them against the current
//! effective privilege, `SUM` and `MXR`. So privilege changes, traps,
//! `xRET` and `mstatus` writes need no flush; only `satp` writes and
//! `SFENCE.VMA` do, and those flush wholesale by bumping a generation
//! counter, which is O(1).

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::bus::{Bus, Size};
use crate::trap::Exception;

/// The kind of access being translated; decides the permission checked and
/// the exception raised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Fetch,
    Load,
    /// Stores and AMOs (including `SC`).
    Store,
}

impl Access {
    pub(crate) const fn page_fault(self, addr: u64) -> Exception {
        match self {
            Access::Fetch => Exception::InstructionPageFault { addr },
            Access::Load => Exception::LoadPageFault { addr },
            Access::Store => Exception::StorePageFault { addr },
        }
    }

    pub(crate) const fn access_fault(self, addr: u64) -> Exception {
        match self {
            Access::Fetch => Exception::InstructionAccessFault { addr },
            Access::Load => Exception::LoadAccessFault { addr },
            Access::Store => Exception::StoreAccessFault { addr },
        }
    }
}

/// `satp.MODE` values.
pub const SATP_MODE_BARE: u64 = 0;
pub const SATP_MODE_SV39: u64 = 8;

const PAGE_SHIFT: u32 = 12;
const PAGE_SIZE: u64 = 1 << PAGE_SHIFT;
const PTE_V: u64 = 1 << 0;
const PTE_R: u64 = 1 << 1;
const PTE_W: u64 = 1 << 2;
const PTE_X: u64 = 1 << 3;
const PTE_U: u64 = 1 << 4;
const PTE_A: u64 = 1 << 6;
const PTE_D: u64 = 1 << 7;
/// Bits 63:54 (N, PBMT and reserved) must be zero without Svnapot/Svpbmt.
const PTE_RESERVED: u64 = 0x3ff << 54;
const PTE_PPN_MASK: u64 = (1 << 44) - 1;

/// What translation needs to know about the hart's state.
#[derive(Clone, Copy, Debug)]
pub struct Context {
    /// `satp` as written.
    pub satp: u64,
    /// The effective privilege for this access is user mode.
    pub user: bool,
    /// `mstatus.SUM`: supervisor may access user pages (not fetch).
    pub sum: bool,
    /// `mstatus.MXR`: executable pages are readable.
    pub mxr: bool,
}

impl Context {
    /// Whether this context translates at all.
    #[must_use]
    pub const fn translates(&self) -> bool {
        self.satp >> 60 == SATP_MODE_SV39
    }
}

/// The leaf PTE bits a TLB entry keeps so a hit can be re-checked.
const PTE_PERMISSIONS: u64 = PTE_R | PTE_W | PTE_X | PTE_U;

/// Whether a leaf with permission bits `pte` allows `access` in `ctx`.
const fn permits(pte: u64, access: Access, ctx: &Context) -> bool {
    let allowed = match access {
        Access::Fetch => pte & PTE_X != 0,
        Access::Load => pte & PTE_R != 0 || (ctx.mxr && pte & PTE_X != 0),
        Access::Store => pte & PTE_W != 0,
    };
    let user_page = pte & PTE_U != 0;
    let privilege_ok = if ctx.user {
        user_page
    } else {
        // SUM lets S-mode load and store user pages, never fetch from them.
        !user_page || (ctx.sum && !matches!(access, Access::Fetch))
    };
    allowed && privilege_ok
}

/// A successful translation: the physical address and the leaf PTE's
/// permission bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    pub paddr: u64,
    pub permissions: u64,
}

/// Walks the Sv39 page table for `vaddr`, updating A/D bits, and returns
/// the physical address and the leaf's permissions.
///
/// # Errors
/// A page fault for an invalid or forbidden translation, or an access fault
/// if a page-table entry is not in mapped memory.
pub fn walk<B: Bus>(
    bus: &mut B,
    ctx: &Context,
    vaddr: u64,
    access: Access,
) -> Result<Translation, Exception> {
    let fault = || access.page_fault(vaddr);

    // Bits 63:39 must all equal bit 38.
    let upper = (vaddr as i64) >> 38;
    if upper != 0 && upper != -1 {
        return Err(fault());
    }

    let mut table = (ctx.satp & PTE_PPN_MASK) << PAGE_SHIFT;
    for level in (0..3).rev() {
        let vpn = (vaddr >> (PAGE_SHIFT + 9 * level)) & 0x1ff;
        let pte_addr = table + vpn * 8;
        let mut pte = bus
            .load(pte_addr, Size::Double)
            .map_err(|_| access.access_fault(vaddr))?;

        if pte & PTE_V == 0 || (pte & PTE_R == 0 && pte & PTE_W != 0) || pte & PTE_RESERVED != 0 {
            return Err(fault());
        }
        let ppn = (pte >> 10) & PTE_PPN_MASK;

        if pte & (PTE_R | PTE_X) == 0 {
            // A pointer to the next level.
            if level == 0 || pte & (PTE_A | PTE_D | PTE_U) != 0 {
                return Err(fault());
            }
            table = ppn << PAGE_SHIFT;
            continue;
        }

        if !permits(pte, access, ctx) {
            return Err(fault());
        }

        // A superpage's low PPN bits must be zero.
        let low_ppn_bits = 9 * level;
        if ppn & ((1 << low_ppn_bits) - 1) != 0 {
            return Err(fault());
        }

        // Hardware A/D update.
        let mut updated = pte | PTE_A;
        if access == Access::Store {
            updated |= PTE_D;
        }
        if updated != pte {
            pte = updated;
            bus.store(pte_addr, Size::Double, pte)
                .map_err(|_| access.access_fault(vaddr))?;
        }

        let page_offset_bits = PAGE_SHIFT + low_ppn_bits;
        let offset_mask = (1 << page_offset_bits) - 1;
        return Ok(Translation {
            paddr: (ppn << PAGE_SHIFT) & !offset_mask | (vaddr & offset_mask),
            permissions: pte & PTE_PERMISSIONS,
        });
    }
    Err(fault())
}

const TLB_ENTRIES: usize = 256;

#[derive(Clone, Copy)]
struct TlbEntry {
    generation: u64,
    vpage: u64,
    ppage: u64,
    /// The leaf's R/W/X/U bits, re-checked on every hit.
    permissions: u64,
}

const EMPTY_TLB_ENTRY: TlbEntry = TlbEntry {
    generation: 0,
    vpage: 0,
    ppage: 0,
    permissions: 0,
};

/// Direct-mapped TLBs for fetches, loads and stores.
#[derive(Clone)]
pub(crate) struct Tlb {
    /// Entries from older generations are stale. Starts at 1 so the zeroed
    /// entries never hit.
    generation: u64,
    fetch: Vec<TlbEntry>,
    load: Vec<TlbEntry>,
    store: Vec<TlbEntry>,
}

impl fmt::Debug for Tlb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Tlb {{ generation: {} }}", self.generation)
    }
}

impl Tlb {
    pub(crate) fn new() -> Self {
        Self {
            generation: 1,
            fetch: vec![EMPTY_TLB_ENTRY; TLB_ENTRIES],
            load: vec![EMPTY_TLB_ENTRY; TLB_ENTRIES],
            store: vec![EMPTY_TLB_ENTRY; TLB_ENTRIES],
        }
    }

    pub(crate) fn flush(&mut self) {
        self.generation += 1;
    }

    fn table(&mut self, access: Access) -> &mut Vec<TlbEntry> {
        match access {
            Access::Fetch => &mut self.fetch,
            Access::Load => &mut self.load,
            Access::Store => &mut self.store,
        }
    }

    /// Looks up `vaddr`. A hit whose permissions do not allow `access` in
    /// `ctx` misses, so the caller walks the table and raises the fault.
    #[inline]
    pub(crate) fn get(&mut self, vaddr: u64, access: Access, ctx: &Context) -> Option<u64> {
        let generation = self.generation;
        let vpage = vaddr >> PAGE_SHIFT;
        let entry = self.table(access)[vpage as usize % TLB_ENTRIES];
        (entry.generation == generation
            && entry.vpage == vpage
            && permits(entry.permissions, access, ctx))
        .then_some(entry.ppage << PAGE_SHIFT | (vaddr & (PAGE_SIZE - 1)))
    }

    #[inline]
    pub(crate) fn insert(&mut self, vaddr: u64, translation: Translation, access: Access) {
        let generation = self.generation;
        let vpage = vaddr >> PAGE_SHIFT;
        self.table(access)[vpage as usize % TLB_ENTRIES] = TlbEntry {
            generation,
            vpage,
            ppage: translation.paddr >> PAGE_SHIFT,
            permissions: translation.permissions,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::BusFault;

    /// Physical memory for page-table tests.
    struct Mem(Vec<u8>);

    impl Bus for Mem {
        fn load(&mut self, addr: u64, size: Size) -> Result<u64, BusFault> {
            let a = addr as usize;
            let bytes = self.0.get(a..a + size.bytes()).ok_or(BusFault { addr })?;
            Ok(bytes
                .iter()
                .rev()
                .fold(0, |acc, &b| (acc << 8) | u64::from(b)))
        }
        fn store(&mut self, addr: u64, size: Size, value: u64) -> Result<(), BusFault> {
            let a = addr as usize;
            let bytes = self
                .0
                .get_mut(a..a + size.bytes())
                .ok_or(BusFault { addr })?;
            bytes.copy_from_slice(&value.to_le_bytes()[..size.bytes()]);
            Ok(())
        }
    }

    const ROOT: u64 = 0x1000;
    const MID: u64 = 0x2000;
    const LEAF: u64 = 0x3000;

    fn pte(ppn: u64, flags: u64) -> u64 {
        ppn << 10 | flags | PTE_V
    }

    /// Maps virtual page `0x40_0000` (VPNs 0, 2, 0) to physical page `0x8000`.
    fn setup(leaf_flags: u64) -> Mem {
        let mut mem = Mem(vec![0; 0x10000]);
        mem.store(ROOT, Size::Double, pte(MID >> 12, 0)).unwrap();
        mem.store(MID + 2 * 8, Size::Double, pte(LEAF >> 12, 0))
            .unwrap();
        mem.store(LEAF, Size::Double, pte(0x8, leaf_flags)).unwrap();
        mem
    }

    fn ctx(user: bool) -> Context {
        Context {
            satp: SATP_MODE_SV39 << 60 | ROOT >> 12,
            user,
            sum: false,
            mxr: false,
        }
    }

    #[test]
    fn translates_a_4k_page_and_sets_a_and_d() {
        let mut mem = setup(PTE_R | PTE_W);
        assert_eq!(
            walk(&mut mem, &ctx(false), 0x40_0123, Access::Load).map(|t| t.paddr),
            Ok(0x8123)
        );
        assert_eq!(
            mem.load(LEAF, Size::Double).unwrap() & (PTE_A | PTE_D),
            PTE_A
        );
        assert_eq!(
            walk(&mut mem, &ctx(false), 0x40_0123, Access::Store).map(|t| t.paddr),
            Ok(0x8123)
        );
        assert_eq!(
            mem.load(LEAF, Size::Double).unwrap() & (PTE_A | PTE_D),
            PTE_A | PTE_D
        );
    }

    #[test]
    fn permissions() {
        let mut mem = setup(PTE_R);
        let fault = Exception::StorePageFault { addr: 0x40_0000 };
        assert_eq!(
            walk(&mut mem, &ctx(false), 0x40_0000, Access::Store),
            Err(fault)
        );
        assert_eq!(
            walk(&mut mem, &ctx(false), 0x40_0000, Access::Fetch),
            Err(Exception::InstructionPageFault { addr: 0x40_0000 })
        );
        // U-mode may not touch a supervisor page.
        assert!(walk(&mut mem, &ctx(true), 0x40_0000, Access::Load).is_err());

        // MXR makes an execute-only page readable.
        let mut mem = setup(PTE_X);
        assert!(walk(&mut mem, &ctx(false), 0x40_0000, Access::Load).is_err());
        let mxr = Context {
            mxr: true,
            ..ctx(false)
        };
        assert!(walk(&mut mem, &mxr, 0x40_0000, Access::Load).is_ok());
    }

    #[test]
    fn sum_controls_supervisor_access_to_user_pages() {
        let mut mem = setup(PTE_R | PTE_X | PTE_U);
        assert!(walk(&mut mem, &ctx(true), 0x40_0000, Access::Load).is_ok());
        assert!(walk(&mut mem, &ctx(false), 0x40_0000, Access::Load).is_err());
        let sum = Context {
            sum: true,
            ..ctx(false)
        };
        assert!(walk(&mut mem, &sum, 0x40_0000, Access::Load).is_ok());
        // SUM never allows supervisor fetches from user pages.
        assert!(walk(&mut mem, &sum, 0x40_0000, Access::Fetch).is_err());
    }

    #[test]
    fn rejects_non_canonical_and_misaligned_superpages() {
        let mut mem = setup(PTE_R);
        assert!(walk(&mut mem, &ctx(false), 0x0000_0040_0000_0000, Access::Load).is_err());
        // A 2 MiB leaf in the middle level with a non-zero low PPN.
        mem.store(MID + 2 * 8, Size::Double, pte(0x201, PTE_R))
            .unwrap();
        assert!(walk(&mut mem, &ctx(false), 0x40_0000, Access::Load).is_err());
        // Aligned: maps virtual 0x40_0000.. to physical 0x20_0000..
        mem.store(MID + 2 * 8, Size::Double, pte(0x200, PTE_R))
            .unwrap();
        assert_eq!(
            walk(&mut mem, &ctx(false), 0x41_2345, Access::Load).map(|t| t.paddr),
            Ok(0x21_2345)
        );
    }

    #[test]
    fn tlb_generations() {
        let supervisor = ctx(false);
        let page = Translation {
            paddr: 0x8000_1234,
            permissions: PTE_R | PTE_W,
        };
        let mut tlb = Tlb::new();
        assert_eq!(tlb.get(0x1234, Access::Load, &supervisor), None);
        tlb.insert(0x1234, page, Access::Load);
        assert_eq!(
            tlb.get(0x1ff0, Access::Load, &supervisor),
            Some(0x8000_1ff0)
        );
        assert_eq!(tlb.get(0x1ff0, Access::Store, &supervisor), None);
        tlb.flush();
        assert_eq!(tlb.get(0x1ff0, Access::Load, &supervisor), None);
    }

    /// TLB entries do not record the privilege or the SUM/MXR settings
    /// they were walked under, so every hit must re-check them.
    #[test]
    fn tlb_hits_respect_privilege_sum_and_mxr() {
        let mut tlb = Tlb::new();
        let user_page = Translation {
            paddr: 0x9000,
            permissions: PTE_R | PTE_U,
        };
        tlb.insert(0x4000, user_page, Access::Load);
        assert!(tlb.get(0x4000, Access::Load, &ctx(true)).is_some());
        // The same entry must not serve S-mode unless SUM is set.
        assert!(tlb.get(0x4000, Access::Load, &ctx(false)).is_none());
        let sum = Context {
            sum: true,
            ..ctx(false)
        };
        assert!(tlb.get(0x4000, Access::Load, &sum).is_some());

        let exec_only = Translation {
            paddr: 0xa000,
            permissions: PTE_X,
        };
        tlb.insert(0x5000, exec_only, Access::Load);
        let mxr = Context {
            mxr: true,
            ..ctx(false)
        };
        assert!(tlb.get(0x5000, Access::Load, &mxr).is_some());
        // Clearing MXR takes effect without a flush.
        assert!(tlb.get(0x5000, Access::Load, &ctx(false)).is_none());

        // A supervisor page cached for S-mode must not serve U-mode.
        let supervisor_page = Translation {
            paddr: 0xb000,
            permissions: PTE_X,
        };
        tlb.insert(0x6000, supervisor_page, Access::Fetch);
        assert!(tlb.get(0x6000, Access::Fetch, &ctx(false)).is_some());
        assert!(tlb.get(0x6000, Access::Fetch, &ctx(true)).is_none());
    }
}
