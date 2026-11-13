//! Works out the build's identity, so a snapshot made by one build is not
//! restored by another (see `EMULATOR_VERSION`).
//!
//! The identity has to change whenever the code that defines saved state
//! does, not merely when the commit does, or a snapshot from a modified
//! build would be accepted by a build with a different state layout. So:
//!
//! * a clean git tree is its commit (`abc123def456`);
//! * a tree with uncommitted changes to the sources is the commit plus a
//!   hash of those sources as they are now (`abc123def456-dirty-<hash>`),
//!   so two different edits of one commit do not match;
//! * with no git of its own (a source tarball, a vendored copy) it is
//!   `src-<hash>`.
//!   Two such builds match exactly when their sources do, which is when
//!   their state layouts do, so they are right to accept each other's
//!   snapshots, and a modified copy is not.
//!
//! The hash covers every file under `crates/` plus the workspace manifest
//! and lock file, tracked or not, so a new untracked source file counts. It
//! is FNV-1a over each file's path, length and bytes, in path order: it
//! tells builds apart, and makes no claim against an adversary (a snapshot is
//! checksummed, not signed).
//!
//! Cargo reruns this script when anything it read changes: the sources
//! (a directory is scanned recursively), the lock file, and git's own
//! records of what is checked out. `.git/HEAD` alone is not enough, as it
//! names a branch and does not change when the branch moves, so the branch's
//! ref (loose or packed), the index and the HEAD reflog are watched too.
//! Paths come from `git rev-parse --git-path`, which finds them in a
//! worktree or submodule where `.git` is a file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// The files to hash: everything under `dir`, except build output and
/// hidden directories, appended to `files`.
fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                collect(&path, files);
            }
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

/// A hash of the state-defining sources under `root`.
fn source_hash(root: &Path) -> String {
    let mut files = Vec::new();
    collect(&root.join("crates"), &mut files);
    for name in ["Cargo.toml", "Cargo.lock"] {
        files.push(root.join(name));
    }
    files.sort();
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for path in &files {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let name = path.strip_prefix(root).unwrap_or(path);
        fnv(&mut hash, name.to_string_lossy().as_bytes());
        fnv(&mut hash, &(bytes.len() as u64).to_le_bytes());
        fnv(&mut hash, &bytes);
    }
    format!("{hash:016x}")
}

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    // The workspace root, or (built from a package on its own) this crate.
    let root = manifest.join("../..");
    let root = if root.join("crates").is_dir() {
        root
    } else {
        manifest
    };

    let hash = source_hash(&root);
    // Git must be this tree's own: a tarball unpacked inside someone else's
    // checkout is not that checkout's commit.
    let own = git(&["rev-parse", "--show-toplevel"])
        .and_then(|top| Some(fs::canonicalize(top).ok()? == fs::canonicalize(&root).ok()?))
        .unwrap_or(false);
    let commit = git(&["rev-parse", "--short=12", "HEAD"]).filter(|c| own && !c.is_empty());
    let version = match commit {
        Some(commit) => {
            // Changes to the sources, new files included. Other files in the
            // tree (notes, build output) do not change what was built.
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
                format!("{commit}-dirty-{hash}")
            } else {
                commit
            }
        }
        None => format!("src-{hash}"),
    };
    println!("cargo:rustc-env=RVPOD_GIT_VERSION={version}");

    println!("cargo:rerun-if-changed={}", root.join("crates").display());
    println!(
        "cargo:rerun-if-changed={}",
        root.join("Cargo.toml").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        root.join("Cargo.lock").display()
    );
    println!("cargo:rerun-if-env-changed=PATH");
    watch_git_path("HEAD");
    watch_git_path("index");
    watch_git_path("logs/HEAD");
    watch_git_path("packed-refs");
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watch_git_path(&branch);
    }
}
