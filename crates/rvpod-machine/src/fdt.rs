//! A minimal flattened device tree (DTB) writer, following the Devicetree
//! Specification v0.4, section 5.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

const MAGIC: u32 = 0xd00d_feed;
const VERSION: u32 = 17;
const LAST_COMPATIBLE_VERSION: u32 = 16;
const HEADER_SIZE: usize = 40;
/// One empty memory-reservation entry terminates the reservation map.
const RESERVATION_MAP_SIZE: usize = 16;

const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const END: u32 = 9;

/// Builds a device tree one node and property at a time.
#[derive(Debug, Default)]
pub struct Fdt {
    structure: Vec<u8>,
    strings: Vec<u8>,
    string_offsets: BTreeMap<String, u32>,
    depth: usize,
}

impl Fdt {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_node(&mut self, name: &str) {
        self.token(BEGIN_NODE);
        self.structure.extend_from_slice(name.as_bytes());
        self.structure.push(0);
        self.pad();
        self.depth += 1;
    }

    /// # Panics
    /// If no node is open.
    pub fn end_node(&mut self) {
        assert!(self.depth > 0, "end_node without begin_node");
        self.token(END_NODE);
        self.depth -= 1;
    }

    /// # Panics
    /// If the value or the string table outgrows 4 GiB.
    pub fn prop(&mut self, name: &str, value: &[u8]) {
        let name_offset = self.string_offset(name);
        self.token(PROP);
        self.u32(u32::try_from(value.len()).expect("property too large"));
        self.u32(name_offset);
        self.structure.extend_from_slice(value);
        self.pad();
    }

    pub fn prop_empty(&mut self, name: &str) {
        self.prop(name, &[]);
    }

    pub fn prop_u32(&mut self, name: &str, value: u32) {
        self.prop(name, &value.to_be_bytes());
    }

    pub fn prop_u64(&mut self, name: &str, value: u64) {
        self.prop(name, &value.to_be_bytes());
    }

    pub fn prop_cells(&mut self, name: &str, cells: &[u32]) {
        let bytes: Vec<u8> = cells.iter().flat_map(|c| c.to_be_bytes()).collect();
        self.prop(name, &bytes);
    }

    pub fn prop_str(&mut self, name: &str, value: &str) {
        self.prop_strs(name, &[value]);
    }

    /// A string-list property: each string NUL-terminated.
    pub fn prop_strs(&mut self, name: &str, values: &[&str]) {
        let mut bytes = Vec::new();
        for value in values {
            bytes.extend_from_slice(value.as_bytes());
            bytes.push(0);
        }
        self.prop(name, &bytes);
    }

    /// Finishes the tree and returns the DTB.
    ///
    /// # Panics
    /// If a node is still open, or the tree outgrows 4 GiB.
    #[must_use]
    pub fn finish(mut self) -> Vec<u8> {
        assert_eq!(self.depth, 0, "unclosed device tree node");
        self.token(END);

        let structure_offset = HEADER_SIZE + RESERVATION_MAP_SIZE;
        let strings_offset = structure_offset + self.structure.len();
        let total = strings_offset + self.strings.len();
        let as_u32 = |n: usize| u32::try_from(n).expect("device tree too large");

        let mut dtb = Vec::with_capacity(total);
        for field in [
            MAGIC,
            as_u32(total),
            as_u32(structure_offset),
            as_u32(strings_offset),
            as_u32(HEADER_SIZE),
            VERSION,
            LAST_COMPATIBLE_VERSION,
            0, // boot CPU
            as_u32(self.strings.len()),
            as_u32(self.structure.len()),
        ] {
            dtb.extend_from_slice(&field.to_be_bytes());
        }
        dtb.extend_from_slice(&[0; RESERVATION_MAP_SIZE]);
        dtb.extend_from_slice(&self.structure);
        dtb.extend_from_slice(&self.strings);
        dtb
    }

    fn token(&mut self, token: u32) {
        self.u32(token);
    }

    fn u32(&mut self, value: u32) {
        self.structure.extend_from_slice(&value.to_be_bytes());
    }

    fn pad(&mut self) {
        while !self.structure.len().is_multiple_of(4) {
            self.structure.push(0);
        }
    }

    fn string_offset(&mut self, name: &str) -> u32 {
        if let Some(&offset) = self.string_offsets.get(name) {
            return offset;
        }
        let offset = u32::try_from(self.strings.len()).expect("too many strings");
        self.strings.extend_from_slice(name.as_bytes());
        self.strings.push(0);
        self.string_offsets.insert(name.into(), offset);
        offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn be32(bytes: &[u8], at: usize) -> u32 {
        u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn header_and_layout() {
        let mut fdt = Fdt::new();
        fdt.begin_node("");
        fdt.prop_u32("#address-cells", 2);
        fdt.begin_node("chosen");
        fdt.prop_str("bootargs", "console=ttyS0");
        fdt.end_node();
        fdt.end_node();
        let dtb = fdt.finish();

        assert_eq!(be32(&dtb, 0), MAGIC);
        assert_eq!(be32(&dtb, 4) as usize, dtb.len());
        assert_eq!(be32(&dtb, 20), VERSION);
        let structure = be32(&dtb, 8) as usize;
        let strings = be32(&dtb, 12) as usize;
        assert_eq!(structure, 56);
        assert_eq!(be32(&dtb, structure), BEGIN_NODE);
        assert_eq!(be32(&dtb, strings - 4), END);
        assert_eq!(&dtb[strings..], b"#address-cells\0bootargs\0");
        assert_eq!(structure % 8, 0);
    }

    #[test]
    fn property_names_are_shared() {
        let mut fdt = Fdt::new();
        fdt.begin_node("");
        fdt.prop_u32("reg", 1);
        fdt.prop_u32("reg", 2);
        fdt.end_node();
        let dtb = fdt.finish();
        assert_eq!(be32(&dtb, 32), 4, "one string, stored once");
    }
}
