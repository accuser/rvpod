//! The native runner's library half: what `rvpod` and its tests share.
//!
//! [`host`] has the native backends for disks and entropy. [`snapshot`] is
//! the host side of snapshots: building one by booting the guest, and
//! restoring one into a machine.

pub mod host;
pub mod snapshot;
