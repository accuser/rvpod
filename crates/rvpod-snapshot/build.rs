//! Works out the build's identity, so a snapshot made by one build is not
//! restored by another whose saved state differs (see `EMULATOR_VERSION`).
//!
//! **What is compared** is a hash of the sources of the crates that define
//! saved state: `rvpod-core`, `rvpod-devices`, `rvpod-machine`,
//! `rvpod-state`, `rvpod-snapshot` and `rvpod-storage` (each one's `src/`
//! and `Cargo.toml`). It is the same for a clean tree, a tree with
//! uncommitted changes and a source tarball with no git, so a snapshot stays
//! valid across every commit and merge that leaves those crates alone (a
//! README edit, a change to the web page or CI), and a snapshot built and
//! tested on a branch loads after a squash merge of it. Anything that
//! changes a byte of those sources changes it. The hash does not depend on
//! the target either, so the wasm build of the same sources has the same
//! identity as the native build that wrote a snapshot.
//!
//! **What is only displayed** is the git commit, with `-dirty` if the
//! sources have uncommitted changes, or `unknown` with no git of its own:
//! it says where a build came from and is never compared.
//!
//! The hash is FNV-1a over, for each file in path order, the length and
//! bytes of its `/`-separated path relative to `crates/` and the length and
//! bytes of its contents with CRLF read as LF (so a Windows checkout agrees
//! with a Linux one). Lengths delimit every piece, so no two distinct sets of
//! files feed it the same bytes. It tells builds apart; it makes no claim
//! against an adversary (a snapshot is checksummed, not signed).
//!
//! Cargo reruns this script when a hashed file changes (a directory is
//! scanned recursively), and when git's records of the checkout do, for the
//! displayed commit. `.git/HEAD` alone is not enough, as it names a branch
//! and does not change when the branch moves, so the branch's ref (loose or
//! packed), the index and the HEAD reflog are watched too. Paths come from
//! `git rev-parse --git-path`, which finds them in a worktree or submodule
//! where `.git` is a file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The crates whose sources define what a snapshot holds and how it is
/// read: the hart, the devices and their queues, the machine's own state,
/// the encoding, the container and the disk overlays.
const STATE_CRATES: [&str; 6] = [
    "rvpod-core",
    "rvpod-devices",
    "rvpod-machine",
    "rvpod-state",
    "rvpod-snapshot",
    "rvpod-storage",
];

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Asks cargo to rerun if git's file `name` changes, if it exists (cargo
/// treats a watched file that is missing as always changed).
fn watch_git_path(name: &str) {
    if let Some(path) = git(&["rev-parse", "--git-path", name])
        && Path::new(&path).exists()
    {
        println!("cargo:rerun-if-changed={path}");
    }
}

/// Appends every file under `dir` to `files`.
fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, files);
        } else {
            files.push(path);
        }
    }
}

fn fnv(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
}

/// Feeds `bytes` to the hash, preceded by its length.
fn fnv_piece(hash: &mut u64, bytes: &[u8]) {
    fnv(hash, &(bytes.len() as u64).to_le_bytes());
    fnv(hash, bytes);
}

/// `bytes` with each CRLF read as LF.
fn normalise_newlines(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        if !(b == b'\r' && bytes.get(i + 1) == Some(&b'\n')) {
            out.push(b);
        }
    }
    out
}

/// A path relative to `base`, with `/` separators whatever the platform.
fn portable(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// The files that define saved state, under `crates`, and the directories
/// and files cargo should watch for them.
fn state_files(crates: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for name in STATE_CRATES {
        let dir = crates.join(name);
        collect(&dir.join("src"), &mut files);
        files.push(dir.join("Cargo.toml"));
    }
    files.sort();
    files
}

fn state_hash(crates: &Path, files: &[PathBuf]) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for path in files {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        fnv_piece(&mut hash, portable(path, crates).as_bytes());
        fnv_piece(&mut hash, &normalise_newlines(&bytes));
    }
    format!("{hash:016x}")
}

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    // `crates/` of the workspace this crate is in.
    let crates = manifest.join("..");
    let files = state_files(&crates);
    let identity = state_hash(&crates, &files);

    // The commit is for display, and git must be this tree's own: a tarball
    // unpacked inside someone else's checkout is not that checkout's commit.
    let root = crates.join("..");
    let own = git(&["rev-parse", "--show-toplevel"])
        .and_then(|top| Some(fs::canonicalize(top).ok()? == fs::canonicalize(&root).ok()?))
        .unwrap_or(false);
    let commit = git(&["rev-parse", "--short=12", "HEAD"]).filter(|c| own && !c.is_empty());
    let build = match commit {
        Some(commit) => {
            let dirty = git(&[
                "-C",
                &root.to_string_lossy(),
                "status",
                "--porcelain",
                "--",
                "crates",
                "Cargo.toml",
                "Cargo.lock",
            ])
            .is_none_or(|status| !status.is_empty());
            if dirty {
                format!("{commit}-dirty")
            } else {
                commit
            }
        }
        None => "unknown".to_owned(),
    };
    println!("cargo:rustc-env=RVPOD_STATE_IDENTITY={identity}");
    println!("cargo:rustc-env=RVPOD_BUILD={build}");

    for name in STATE_CRATES {
        let dir = crates.join(name);
        println!("cargo:rerun-if-changed={}", dir.join("src").display());
        println!(
            "cargo:rerun-if-changed={}",
            dir.join("Cargo.toml").display()
        );
    }
    watch_git_path("HEAD");
    watch_git_path("index");
    watch_git_path("logs/HEAD");
    watch_git_path("packed-refs");
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watch_git_path(&branch);
    }
}
