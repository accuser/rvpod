//! Container tests on a small bare-metal machine, with no guest kernel, so
//! they run everywhere (including under Wasmtime). The Linux tests, which
//! need the guest, are in `tests/linux.rs`.

use rvpod_devices::virtio::{Block, Disk, MemoryDisk};
use rvpod_machine::{Machine, RAM_BASE};
use rvpod_storage::{CowDisk, OverlayDisk, Shared};

use super::*;

const RAM_SIZE: usize = 2 << 20;

/// Counts in `a2`, stores it to RAM and prints `A` to the UART, forever.
const PROGRAM: [u32; 7] = [
    0x1000_0537, // lui   a0, 0x10000
    0x0410_0593, // addi  a1, x0, 0x41
    0x0000_1697, // auipc a3, 1
    0x00b5_0023, // sb    a1, 0(a0)
    0x0016_0613, // addi  a2, a2, 1
    0x00c6_b023, // sd    a2, 0(a3)
    0xff5f_f06f, // jal   x0, -12
];

fn base_image() -> Vec<u8> {
    (0..64 * 4096).map(|i| (i / 4096) as u8 + 1).collect()
}

/// A machine running [`PROGRAM`] with a disk over a copy-on-write layer, an
/// entropy-less board otherwise, and the agent channel.
fn machine(id: [u8; 32]) -> (Machine, Shared<CowDisk>) {
    let disk = Shared::new(CowDisk::new(Box::new(MemoryDisk(base_image())), id));
    let mut machine = Machine::new(RAM_SIZE);
    machine
        .add_virtio(Box::new(Block::new(Box::new(disk.clone()), false, "test")))
        .unwrap();
    machine.add_agent_channel().unwrap();
    let bytes: Vec<u8> = PROGRAM.iter().flat_map(|w| w.to_le_bytes()).collect();
    machine.load_raw(RAM_BASE, &bytes).unwrap();
    // Some RAM contents beyond the program, so the section has pages.
    machine.load_raw(RAM_BASE + 0x8000, &[0x5a; 6000]).unwrap();
    // And in the second 1 MiB, so RAM is two frames and a damaged last frame
    // follows a good first one.
    machine
        .load_raw(RAM_BASE + 0x10_2000, &[0x77; 5000])
        .unwrap();
    (machine, disk)
}

fn snapshot_of(machine: &Machine, disk: &Shared<CowDisk>) -> Vec<u8> {
    let mut disk = disk.clone();
    save(
        machine,
        &mut [DiskSlot {
            slot: 0,
            disk: &mut disk,
        }],
        &PureRust,
    )
    .unwrap()
}

fn restore_into(bytes: &[u8], machine: &mut Machine, disk: &Shared<CowDisk>) -> Result<(), Error> {
    let mut disk = disk.clone();
    Snapshot::parse(bytes)?.restore(
        machine,
        &mut [DiskSlot {
            slot: 0,
            disk: &mut disk,
        }],
    )
}

/// Everything that identifies a machine's state, for comparing two.
fn fingerprint(machine: &Machine, disk: &Shared<CowDisk>) -> (MachineState, Vec<u8>, OverlayDelta) {
    let mut disk = disk.clone();
    (
        machine.save_state().unwrap(),
        machine.ram().to_vec(),
        disk.export_overlay().unwrap(),
    )
}

const ID: [u8; 32] = [0x11; 32];

#[test]
fn a_restored_machine_continues_exactly_as_the_original_and_re_saves_identically() {
    let (mut a, disk_a) = machine(ID);
    a.run(1000, |_| {});
    // The guest has written to its disk, and the host has not read its output.
    disk_a.clone().write(5000, &[1, 2, 3]).unwrap();
    let bytes = snapshot_of(&a, &disk_a);

    let (mut b, disk_b) = machine(ID);
    restore_into(&bytes, &mut b, &disk_b).unwrap();
    assert_eq!(fingerprint(&a, &disk_a), fingerprint(&b, &disk_b));
    // Saving again gives the same bytes.
    assert_eq!(snapshot_of(&b, &disk_b), bytes);

    for _ in 0..5 {
        a.run(777, |_| {});
        b.run(777, |_| {});
        assert_eq!(fingerprint(&a, &disk_a), fingerprint(&b, &disk_b));
        assert_eq!(a.console_output(), b.console_output());
    }
    assert!(a.hart.instret > 4000);
}

#[test]
fn the_overlay_travels_with_the_snapshot() {
    let (a, disk_a) = machine(ID);
    disk_a.clone().write(4096 * 3 + 7, &[9, 9]).unwrap();
    let bytes = snapshot_of(&a, &disk_a);

    let (mut b, disk_b) = machine(ID);
    // The target's overlay held something else, which the restore discards.
    disk_b.clone().write(4096 * 10, &[1]).unwrap();
    restore_into(&bytes, &mut b, &disk_b).unwrap();
    let mut buf = [0u8; 4];
    disk_b.clone().read(4096 * 3 + 6, &mut buf).unwrap();
    assert_eq!(buf, [4, 9, 9, 4]);
    assert_eq!(disk_b.clone().export_overlay().unwrap().blocks, [3]);
    let info = Snapshot::parse(&bytes).unwrap().info().unwrap();
    assert_eq!(info.disks[0].blocks, 1);
    assert_eq!(info.disks[0].base_id, ID);
    assert!(info.ram.present >= 2 && info.ram.pages == (RAM_SIZE / 4096) as u64);
}

/// Parses `bytes` and returns the error `parse` gives.
fn parse_error(bytes: &[u8]) -> Error {
    Snapshot::parse(bytes).unwrap_err()
}

#[test]
fn a_damaged_file_is_rejected_with_a_specific_error() {
    let (a, disk) = machine(ID);
    let good = snapshot_of(&a, &disk);
    assert!(Snapshot::parse(&good).is_ok());

    // Wrong magic.
    let mut bad = good.clone();
    bad[0] ^= 0xff;
    assert!(matches!(parse_error(&bad), Error::BadMagic));
    assert!(matches!(parse_error(b"RVP"), Error::Truncated));
    assert!(matches!(parse_error(b""), Error::Truncated));

    // Another format version.
    let mut bad = good.clone();
    bad[8..12].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
    assert!(matches!(
        parse_error(&bad),
        Error::UnsupportedFormat { found, supported } if found == FORMAT_VERSION + 1 && supported == FORMAT_VERSION
    ));

    // Another emulator build.
    let other = save_for(
        "9.9.9+abcdef",
        &a,
        &mut [DiskSlot {
            slot: 0,
            disk: &mut disk.clone(),
        }],
        &PureRust,
    )
    .unwrap();
    let Error::EmulatorMismatch { found, expected } = parse_error(&other) else {
        panic!("expected a mismatch");
    };
    assert_eq!(
        (found.as_str(), expected.as_str()),
        ("9.9.9+abcdef", EMULATOR_VERSION)
    );
    assert!(Snapshot::parse_for("9.9.9+abcdef", &other).is_ok());

    // Truncated, at every depth: in the header, and in the last section.
    for cut in [20, 60, 100, good.len() / 2, good.len() - 1] {
        assert!(
            matches!(
                parse_error(&good[..cut]),
                Error::Truncated | Error::BadChecksum { .. }
            ),
            "cut at {cut}"
        );
    }
    assert!(matches!(
        parse_error(&good[..good.len() - 1]),
        Error::Truncated
    ));

    // A flipped bit in the header's table is caught by the header checksum,
    // and in any section's bytes by that section's.
    let header_end = 16 + EMULATOR_VERSION.len() + 4 + ENTRY_LEN * 6;
    let mut bad = good.clone();
    bad[header_end - 3] ^= 1;
    assert!(matches!(parse_error(&bad), Error::BadChecksum { what } if what == "header"));
    let info = Snapshot::parse(&good).unwrap().info().unwrap();
    let mut at = header_end + 4;
    for (name, len) in &info.sections {
        let mut bad = good.clone();
        bad[at + len / 2] ^= 0x10;
        assert!(
            matches!(parse_error(&bad), Error::BadChecksum { what } if what.starts_with(name.as_str())),
            "{name}"
        );
        at += len;
    }

    // Extra bytes at the end.
    let mut bad = good.clone();
    bad.push(0);
    assert!(matches!(parse_error(&bad), Error::Malformed(_)));
}

#[test]
fn compressed_ram_that_passes_its_checksum_but_will_not_decode_is_an_error() {
    // A forged file: a good one whose RAM section was replaced by garbage
    // frames of the right shape, with every checksum recomputed.
    let (a, disk) = machine(ID);
    let state = a.save_state().unwrap();
    let ram_section = ram::encode(a.ram(), &PureRust);
    let mut damaged = ram_section.clone();
    let n = damaged.len();
    damaged[n - 6..].fill(0xee);
    let delta = OverlayDelta::default();
    let disks = disks::encode(
        &[disks::Disk {
            slot: 0,
            base_id: ID,
            image_size: base_image().len() as u64,
            delta: &delta,
        }],
        &PureRust,
    );
    let forged = encode_container(
        EMULATOR_VERSION,
        &[
            (META, state.layout),
            (HART, state.hart),
            (PLAT, state.platform),
            (VIRT, state.devices),
            (RAM, damaged),
            (DISK, disks),
        ],
    );
    let snapshot = Snapshot::parse(&forged).expect("the container itself is fine");
    let (mut b, disk_b) = machine(ID);
    let before = fingerprint(&b, &disk_b);
    let result = snapshot.restore(
        &mut b,
        &mut [DiskSlot {
            slot: 0,
            disk: &mut disk_b.clone(),
        }],
    );
    assert!(
        matches!(result, Err(Error::Decompress { what: "RAM", .. })),
        "{result:?}"
    );
    assert_eq!(fingerprint(&b, &disk_b), before, "the machine is untouched");
    drop(disk);
}

/// Every way of checking RAM restores the same machine, reports the same
/// steps in the same order, and a skipped check still refuses a snapshot of
/// the wrong size before touching anything.
#[test]
fn every_ram_check_restores_the_same_machine_and_reports_its_phases() {
    let (mut a, disk_a) = machine(ID);
    a.run(1000, |_| {});
    disk_a.clone().write(5000, &[1, 2, 3]).unwrap();
    let bytes = snapshot_of(&a, &disk_a);
    for ram in [
        RamCheck::TwoPass,
        RamCheck::Retain(0),
        RamCheck::Retain(4096),
        RamCheck::Retain(1 << 30),
        RamCheck::Skip,
    ] {
        let (mut b, disk_b) = machine(ID);
        b.load_raw(RAM_BASE + 0x8000, &[0xee; 100]).unwrap();
        let mut phases = Vec::new();
        Snapshot::parse(&bytes)
            .unwrap()
            .restore_with(
                &mut b,
                &mut [DiskSlot {
                    slot: 0,
                    disk: &mut disk_b.clone(),
                }],
                RestoreOptions {
                    ram,
                    ram_is_zero: false,
                },
                &mut |phase| phases.push(phase),
            )
            .unwrap();
        assert_eq!(
            phases,
            [
                Phase::Checked,
                Phase::RamChecked,
                Phase::OverlaysImported,
                Phase::StateApplied,
                Phase::RamWritten
            ],
            "{ram:?}"
        );
        assert_eq!(
            fingerprint(&a, &disk_a),
            fingerprint(&b, &disk_b),
            "{ram:?}"
        );
    }
}

/// With the check skipped, a frame that will not decode is found while RAM
/// is written, which is after the machine has changed: the error says so, and
/// the other checks (the layout, the section's shape) still come first.
#[test]
fn a_skipped_check_finds_a_bad_frame_late_but_still_finds_it() {
    let (a, _disk_a) = machine(ID);
    let state = a.save_state().unwrap();
    let mut damaged = ram::encode(a.ram(), &PureRust);
    let n = damaged.len();
    damaged[n - 6..].fill(0xee);
    let forged = encode_container(
        EMULATOR_VERSION,
        &[
            (META, state.layout),
            (HART, state.hart),
            (PLAT, state.platform),
            (VIRT, state.devices),
            (RAM, damaged),
            (
                DISK,
                disks::encode(
                    &[disks::Disk {
                        slot: 0,
                        base_id: ID,
                        image_size: base_image().len() as u64,
                        delta: &OverlayDelta::default(),
                    }],
                    &PureRust,
                ),
            ),
        ],
    );
    let (mut b, disk_b) = machine(ID);
    let mut phases = Vec::new();
    let result = Snapshot::parse(&forged).unwrap().restore_with(
        &mut b,
        &mut [DiskSlot {
            slot: 0,
            disk: &mut disk_b.clone(),
        }],
        RestoreOptions {
            ram: RamCheck::Skip,
            ram_is_zero: false,
        },
        &mut |phase| phases.push(phase),
    );
    assert!(
        matches!(result, Err(Error::Decompress { what: "RAM", .. })),
        "{result:?}"
    );
    assert_eq!(
        phases.last(),
        Some(&Phase::StateApplied),
        "found after the state was applied"
    );
}

/// A host that knows RAM is all zero need not clear it: the restore leaves
/// out-of-snapshot pages alone. (And one that is wrong sees stale bytes,
/// which is why the option is the caller's to claim.)
#[test]
fn a_machine_known_to_have_zero_ram_is_not_cleared_page_by_page() {
    let (a, disk_a) = machine(ID);
    let bytes = snapshot_of(&a, &disk_a);
    let stale = RAM_BASE + 0x20_0000 - 4096;
    for (ram_is_zero, cleared) in [(false, true), (true, false)] {
        let (mut b, disk_b) = machine(ID);
        b.load_raw(stale, &[0xcc; 4096]).unwrap();
        Snapshot::parse(&bytes)
            .unwrap()
            .restore_with(
                &mut b,
                &mut [DiskSlot {
                    slot: 0,
                    disk: &mut disk_b.clone(),
                }],
                RestoreOptions {
                    ram: RamCheck::TwoPass,
                    ram_is_zero,
                },
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(b.ram() == a.ram(), cleared, "ram_is_zero {ram_is_zero}");
    }
}

#[test]
fn restoring_fills_the_machines_own_ram_without_reallocating_it() {
    let (a, disk_a) = machine(ID);
    let bytes = snapshot_of(&a, &disk_a);
    let (mut b, disk_b) = machine(ID);
    // Make b's RAM differ both ways: a page the snapshot has, changed, and
    // a page the snapshot leaves out, made non-zero (it must be zeroed).
    b.load_raw(RAM_BASE + 0x8000, &[0xee; 100]).unwrap();
    b.load_raw(RAM_BASE + 0x20_0000 - 4096, &[0xcc; 4096])
        .unwrap();
    assert_ne!(a.ram(), b.ram());
    let before = (b.ram().as_ptr(), b.ram().len());
    restore_into(&bytes, &mut b, &disk_b).unwrap();
    assert_eq!((b.ram().as_ptr(), b.ram().len()), before, "the same buffer");
    assert_eq!(a.ram(), b.ram());
}

#[test]
fn a_machine_or_disk_that_differs_is_refused_and_left_untouched() {
    let (mut a, disk_a) = machine(ID);
    a.run(500, |_| {});
    let bytes = snapshot_of(&a, &disk_a);

    // A disk that is another image.
    let (mut b, disk_b) = machine([0x22; 32]);
    b.run(10, |_| {});
    let before = fingerprint(&b, &disk_b);
    let result = restore_into(&bytes, &mut b, &disk_b);
    assert!(
        matches!(result, Err(Error::DiskIdentity { slot: 0, snapshot, found }) if snapshot == ID && found == [0x22; 32]),
        "{result:?}"
    );
    assert_eq!(fingerprint(&b, &disk_b), before);

    // A different RAM size.
    let mut small = Machine::new(RAM_SIZE / 2);
    let disk = Shared::new(CowDisk::new(Box::new(MemoryDisk(base_image())), ID));
    small
        .add_virtio(Box::new(Block::new(Box::new(disk.clone()), false, "test")))
        .unwrap();
    small.add_agent_channel().unwrap();
    let before = small.save_state().unwrap();
    let result = restore_into(&bytes, &mut small, &disk);
    assert!(
        matches!(result, Err(Error::Machine(RestoreError::Layout(ref why))) if why.contains("RAM")),
        "{result:?}"
    );
    assert_eq!(small.save_state().unwrap(), before);

    // A different set of devices: no agent channel.
    let mut bare = Machine::new(RAM_SIZE);
    bare.add_virtio(Box::new(Block::new(Box::new(disk.clone()), false, "test")))
        .unwrap();
    let result = restore_into(&bytes, &mut bare, &disk);
    assert!(
        matches!(result, Err(Error::Machine(RestoreError::Layout(ref why))) if why.contains("virtio devices")),
        "{result:?}"
    );

    // A disk of another size.
    let mut other = Machine::new(RAM_SIZE);
    let big = Shared::new(CowDisk::new(Box::new(MemoryDisk(vec![0; 128 * 4096])), ID));
    other
        .add_virtio(Box::new(Block::new(Box::new(big.clone()), false, "test")))
        .unwrap();
    other.add_agent_channel().unwrap();
    let result = restore_into(&bytes, &mut other, &big);
    assert!(
        matches!(result, Err(Error::Machine(RestoreError::Layout(ref why))) if why.contains("configured differently")),
        "{result:?}"
    );

    // The host forgot to supply the disk.
    let (mut c, _) = machine(ID);
    let result = Snapshot::parse(&bytes).unwrap().restore(&mut c, &mut []);
    assert!(
        matches!(result, Err(Error::Disk { slot: 0, .. })),
        "{result:?}"
    );
}

#[test]
fn a_damaged_section_found_after_the_disks_changed_puts_them_back() {
    // A forged file whose container is fine but whose HART section is junk.
    // The disks' overlays are replaced before the machine is restored, so
    // this checks they are put back when the machine's restore fails.
    let (a, disk_a) = machine(ID);
    disk_a.clone().write(4096 * 2, &[3]).unwrap();
    let state = a.save_state().unwrap();
    let delta = disk_a.clone().export_overlay().unwrap();
    let records = disks::encode(
        &[disks::Disk {
            slot: 0,
            base_id: ID,
            image_size: base_image().len() as u64,
            delta: &delta,
        }],
        &PureRust,
    );
    let forged = encode_container(
        EMULATOR_VERSION,
        &[
            (META, state.layout),
            (HART, vec![1, 2, 3]),
            (PLAT, state.platform),
            (VIRT, state.devices),
            (RAM, ram::encode(a.ram(), &PureRust)),
            (DISK, records),
        ],
    );

    let (mut b, disk_b) = machine(ID);
    disk_b.clone().write(4096 * 9, &[7]).unwrap();
    b.run(300, |_| {});
    let before = fingerprint(&b, &disk_b);
    let result = restore_into(&forged, &mut b, &disk_b);
    assert!(
        matches!(
            result,
            Err(Error::Machine(RestoreError::State {
                section: "hart",
                ..
            }))
        ),
        "{result:?}"
    );
    assert_eq!(
        fingerprint(&b, &disk_b),
        before,
        "machine, RAM and overlay are as they were"
    );
}

#[test]
fn the_emulator_version_is_a_source_identity_with_the_commit_for_display() {
    let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    let (identity, display) = EMULATOR_VERSION.split_once(' ').unwrap();
    assert!(hex(identity, 16), "{EMULATOR_VERSION}");
    assert_eq!(identity, STATE_IDENTITY);
    assert_eq!(identity_of(EMULATOR_VERSION), STATE_IDENTITY);
    let (crate_version, build) = display.split_once('+').unwrap();
    assert_eq!(crate_version, env!("CARGO_PKG_VERSION"));
    let commit = build.strip_suffix("-dirty").unwrap_or(build);
    assert!(hex(commit, 12) || commit == "unknown", "{EMULATOR_VERSION}");
}

#[test]
fn only_the_identity_is_compared_not_the_commit_shown_beside_it() {
    let (a, disk) = machine(ID);
    let save = |version: &str| {
        save_for(
            version,
            &a,
            &mut [DiskSlot {
                slot: 0,
                disk: &mut disk.clone(),
            }],
            &PureRust,
        )
        .unwrap()
    };
    // The same state sources built from another commit, or a dirty tree.
    for other in [
        format!("{STATE_IDENTITY} 0.0.1+000000000000"),
        format!("{STATE_IDENTITY} 9.9.9+000000000000-dirty"),
        format!("{STATE_IDENTITY} unknown"),
    ] {
        let bytes = save(&other);
        let snapshot = Snapshot::parse(&bytes).expect(&other);
        assert_eq!(snapshot.emulator(), other, "the display part is kept");
    }
    // Other sources, whatever the commit says.
    let bytes = save("0000000000000000 0.0.1+0123456789ab");
    assert!(matches!(
        Snapshot::parse(&bytes),
        Err(Error::EmulatorMismatch { .. })
    ));
}

#[test]
fn a_hosts_ebreak_and_sbi_settings_survive_a_restore() {
    // The host's configuration of the hart is not in the snapshot, so a
    // restore must leave a machine's as it is, whichever way it is set.
    for host_setting in [true, false] {
        let (a, disk_a) = machine(ID);
        let bytes = snapshot_of(&a, &disk_a);
        let (mut b, disk_b) = machine(ID);
        b.hart.ebreak_halts = host_setting;
        b.hart.sbi_in_host = host_setting;
        restore_into(&bytes, &mut b, &disk_b).unwrap();
        assert_eq!(b.hart.ebreak_halts, host_setting);
        assert_eq!(b.hart.sbi_in_host, host_setting);
    }
}
