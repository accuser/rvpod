//! Disks for rvpod that live in storage the host provides.
//!
//! The base image is cut into fixed-size chunks, each named by its SHA-256
//! and fetched only when the guest first reads it ([`manifest`], [`base`]).
//! Guest writes never touch the base: they go to a copy-on-write overlay in
//! 4 KiB blocks, whose map is persisted with the ordering rules in
//! [`tracked`] so a closed tab cannot leave a block marked present with
//! garbage in it. [`disk`] puts the two behind virtio-blk's [`Disk`] trait,
//! deferring a request while the chunks it needs are on their way.
//!
//! None of this knows about browsers. Everything is plain Rust over the
//! small [`store::Store`] trait, so `cargo test` exercises it all, including
//! a reload. The browser supplies the Origin Private File System as the
//! store (in `rvpod-web`).
//!
//! [`Disk`]: rvpod_devices::virtio::Disk

pub mod base;
pub mod cow;
pub mod disk;
pub mod manifest;
pub mod overlay;
pub mod store;
pub mod tracked;

pub use base::{Base, SupplyError};
pub use cow::CowDisk;
pub use disk::{ChunkedDisk, DiskFiles, DiskStats, Opened, Shared};
pub use manifest::{BLOCK, Chunk, DEFAULT_CHUNK_KIB, Manifest, ManifestError, chunk_image};
pub use overlay::{OverlayDelta, OverlayDisk};
pub use store::{MemoryStore, Store, StoreError};
pub use tracked::Start;
