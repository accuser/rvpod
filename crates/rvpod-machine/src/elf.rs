//! A minimal loader for statically linked 64-bit little-endian RISC-V ELF
//! executables — enough for `riscv-tests`, bare-metal test programs and,
//! later, the kernel's ELF image when debugging with symbols.

use alloc::vec::Vec;
use core::fmt;

const EM_RISCV: u16 = 243;
const PT_LOAD: u32 = 1;
const SHT_SYMTAB: u32 = 2;

/// Why an image could not be parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    NotElf,
    Not64BitLittleEndian,
    NotRiscV,
    /// A header or table points past the end of the file.
    Truncated,
}

impl fmt::Display for ElfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ElfError::NotElf => "not an ELF file",
            ElfError::Not64BitLittleEndian => "not a 64-bit little-endian ELF file",
            ElfError::NotRiscV => "not a RISC-V ELF file",
            ElfError::Truncated => "ELF file is truncated or malformed",
        })
    }
}

/// A loadable segment: `data` is copied to `paddr` and the remaining
/// `mem_size - data.len()` bytes are zero.
#[derive(Clone, Copy, Debug)]
pub struct Segment<'a> {
    pub paddr: u64,
    pub data: &'a [u8],
    pub mem_size: u64,
}

/// A parsed ELF executable borrowing the file's bytes.
#[derive(Clone, Debug)]
pub struct Elf<'a> {
    bytes: &'a [u8],
    pub entry: u64,
    pub segments: Vec<Segment<'a>>,
}

impl<'a> Elf<'a> {
    /// Parses an ELF executable.
    ///
    /// # Errors
    /// Returns [`ElfError`] if the file is not a well-formed 64-bit
    /// little-endian RISC-V ELF.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ElfError> {
        if bytes.get(..4) != Some(b"\x7fELF") {
            return Err(ElfError::NotElf);
        }
        if bytes.get(4..6) != Some(&[2, 1]) {
            return Err(ElfError::Not64BitLittleEndian);
        }
        if u16_at(bytes, 18)? != EM_RISCV {
            return Err(ElfError::NotRiscV);
        }

        let entry = u64_at(bytes, 24)?;
        let ph_off = to_usize(u64_at(bytes, 32)?)?;
        let ph_size = usize::from(u16_at(bytes, 54)?);
        let ph_count = usize::from(u16_at(bytes, 56)?);

        let mut segments = Vec::new();
        for i in 0..ph_count {
            let ph = ph_off + i * ph_size;
            if u32_at(bytes, ph)? != PT_LOAD {
                continue;
            }
            let offset = to_usize(u64_at(bytes, ph + 8)?)?;
            let paddr = u64_at(bytes, ph + 24)?;
            let file_size = to_usize(u64_at(bytes, ph + 32)?)?;
            let mem_size = u64_at(bytes, ph + 40)?;
            let data = bytes
                .get(offset..offset + file_size)
                .ok_or(ElfError::Truncated)?;
            segments.push(Segment {
                paddr,
                data,
                mem_size,
            });
        }

        Ok(Self {
            bytes,
            entry,
            segments,
        })
    }

    /// Looks up a symbol's value in the static symbol table.
    ///
    /// Returns `None` if the file has no symbol table or no such symbol.
    #[must_use]
    pub fn symbol(&self, name: &str) -> Option<u64> {
        self.find_symbol(name.as_bytes()).ok().flatten()
    }

    fn find_symbol(&self, name: &[u8]) -> Result<Option<u64>, ElfError> {
        let b = self.bytes;
        let sh_off = to_usize(u64_at(b, 40)?)?;
        let sh_size = usize::from(u16_at(b, 58)?);
        let sh_count = usize::from(u16_at(b, 60)?);
        let section = |i: usize| sh_off + i * sh_size;

        for i in 0..sh_count {
            let sh = section(i);
            if u32_at(b, sh + 4)? != SHT_SYMTAB {
                continue;
            }
            let sym_off = to_usize(u64_at(b, sh + 24)?)?;
            let sym_total = to_usize(u64_at(b, sh + 32)?)?;
            let sym_entsize = to_usize(u64_at(b, sh + 56)?)?.max(24);
            let strtab = section(to_usize(u64::from(u32_at(b, sh + 40)?))?);
            let str_off = to_usize(u64_at(b, strtab + 24)?)?;

            for s in (sym_off..sym_off + sym_total).step_by(sym_entsize) {
                let name_off = str_off + to_usize(u64::from(u32_at(b, s)?))?;
                let rest = b.get(name_off..).ok_or(ElfError::Truncated)?;
                let len = rest
                    .iter()
                    .position(|&c| c == 0)
                    .ok_or(ElfError::Truncated)?;
                if &rest[..len] == name {
                    return Ok(Some(u64_at(b, s + 8)?));
                }
            }
        }
        Ok(None)
    }
}

fn to_usize(value: u64) -> Result<usize, ElfError> {
    usize::try_from(value).map_err(|_| ElfError::Truncated)
}

fn field<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], ElfError> {
    bytes
        .get(at..at + N)
        .and_then(|s| s.try_into().ok())
        .ok_or(ElfError::Truncated)
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16, ElfError> {
    field(bytes, at).map(u16::from_le_bytes)
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, ElfError> {
    field(bytes, at).map(u32::from_le_bytes)
}

fn u64_at(bytes: &[u8], at: usize) -> Result<u64, ElfError> {
    field(bytes, at).map(u64::from_le_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// Builds an ELF with one `PT_LOAD` segment and no section headers.
    fn tiny_elf(entry: u64, code: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; 64 + 56];
        f[..4].copy_from_slice(b"\x7fELF");
        f[4] = 2;
        f[5] = 1;
        f[18..20].copy_from_slice(&EM_RISCV.to_le_bytes());
        f[24..32].copy_from_slice(&entry.to_le_bytes());
        f[32..40].copy_from_slice(&64u64.to_le_bytes());
        f[54..56].copy_from_slice(&56u16.to_le_bytes());
        f[56..58].copy_from_slice(&1u16.to_le_bytes());
        let ph = 64;
        f[ph..ph + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        f[ph + 8..ph + 16].copy_from_slice(&120u64.to_le_bytes());
        f[ph + 24..ph + 32].copy_from_slice(&entry.to_le_bytes());
        f[ph + 32..ph + 40].copy_from_slice(&(code.len() as u64).to_le_bytes());
        f[ph + 40..ph + 48].copy_from_slice(&(code.len() as u64 + 16).to_le_bytes());
        f.extend_from_slice(code);
        f
    }

    #[test]
    fn parses_entry_and_load_segment() {
        let file = tiny_elf(0x8000_0000, &[0x13, 0, 0, 0]);
        let elf = Elf::parse(&file).unwrap();
        assert_eq!(elf.entry, 0x8000_0000);
        assert_eq!(elf.segments.len(), 1);
        assert_eq!(elf.segments[0].paddr, 0x8000_0000);
        assert_eq!(elf.segments[0].data, &[0x13, 0, 0, 0]);
        assert_eq!(elf.segments[0].mem_size, 20);
        assert_eq!(elf.symbol("tohost"), None);
    }

    #[test]
    fn rejects_other_files() {
        assert_eq!(Elf::parse(b"#!/bin/sh").unwrap_err(), ElfError::NotElf);
        let mut file = tiny_elf(0, &[]);
        file[18] = 0x3e; // x86-64
        assert_eq!(Elf::parse(&file).unwrap_err(), ElfError::NotRiscV);
        assert_eq!(Elf::parse(&file[..40]).unwrap_err(), ElfError::NotRiscV);
        let file = tiny_elf(0, &[1, 2, 3, 4]);
        assert_eq!(
            Elf::parse(&file[..file.len() - 1]).unwrap_err(),
            ElfError::Truncated
        );
    }
}
