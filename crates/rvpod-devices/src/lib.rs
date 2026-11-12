//! Platform devices for the rvpod board.
//!
//! Phase 2 adds the CLINT (timer and software interrupts), the PLIC and a
//! 16550-compatible UART. Phase 4 adds the virtio-mmio transport with
//! virtio-blk and virtio-rng; phases 7 and 8 add virtio-9p, virtio-console
//! and virtio-net.
//!
//! Devices sit behind an enum on the machine's bus rather than trait
//! objects, and every device's state must be serialisable for snapshots.

#![no_std]
