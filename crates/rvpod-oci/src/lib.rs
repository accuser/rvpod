//! rvpod's image pipeline: turns an OCI image into the disk a guest runs it
//! from.
//!
//! ```text
//! reference ──▶ registry ──▶ cache ──▶ tree ──▶ config.json ──▶ ext4 disk
//!  (reference)  (registry)  (cache)   (tree)    (runtime)        (disk)
//! ```
//!
//! [`Reference`] names an image; [`pull::resolve`] picks the `linux/riscv64`
//! manifest from its index; [`pull::fetch`] downloads the config and layers
//! into a [`BlobCache`], checking each blob's SHA-256 against its digest
//! as it arrives and again each time it is opened; [`Tree`] applies the
//! layers, in order and with their whiteouts, to a root filesystem in memory;
//! [`runtime`] writes crun's `config.json` from the image's configuration;
//! and [`disk`] makes the ext4 image holding `config.json` and `rootfs/`.
//! [`precompile`] puts Python's bytecode, which the guest compiles, into the
//! tree before the disk is made.
//! The registry and the disk builder are native only; the rest is plain
//! Rust and is tested without a network.
//!
//! The pieces that touch no network are tested here with small synthetic
//! tarballs and a registry in a `HashMap`.

// Every fallible function here returns this crate's `Error`, whose message
// says what failed and where; an `# Errors` section on each would only repeat
// that.
#![allow(clippy::missing_errors_doc)]

pub mod cache;
#[cfg(not(target_family = "wasm"))]
pub mod disk;
pub mod error;
#[cfg(not(target_family = "wasm"))]
pub mod image;
pub mod manifest;
pub mod precompile;
pub mod pull;
pub mod reference;
#[cfg(not(target_family = "wasm"))]
pub mod registry;
pub mod runtime;
pub mod tree;

pub use cache::BlobCache;
pub use error::{Error, Result};
pub use pull::Caps;
pub use reference::{Digest, Platform, Reference};
pub use tree::Tree;
