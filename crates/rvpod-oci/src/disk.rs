//! The ext4 disk an image is run from: `config.json` and `rootfs/` in the
//! root of a read-only filesystem.
//!
//! The tree is written to a staging directory and `mke2fs -d` populates the
//! filesystem from it. Ownership and modes come from the layers, not from the
//! builder: the staging directory is written as root, or under `fakeroot`
//! (which `rvpod image build` re-runs itself under when it is not root, see
//! [`needs_fakeroot`]), so that `chown`, `mknod` and the modes are what the
//! layers say and `mke2fs` reads them back as such. No root is needed, and
//! nothing from the image is ever run on the host.
//!
//! The filesystem has no journal (the guest mounts it read-only, with an
//! overlay above it) and no reserved blocks. Its size is worked out from the
//! tree, with headroom for ext4's own metadata, unless the caller gives one.

use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{PermissionsExt, chown, lchown, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Error, Result};
use crate::reference::Digest;
use crate::tree::{Kind, NodeId, ROOT, Tree};

const BLOCK: u64 = 4096;
/// ext4's inode size, which `mke2fs` makes 256 for filesystems this small.
const INODE_SIZE: u64 = 256;

/// What [`build`] is asked for.
#[derive(Clone, Debug)]
pub struct Options {
    /// The disk's size in MiB, or `None` to work it out from the tree.
    pub size_mib: Option<u64>,
    /// The filesystem's label.
    pub label: String,
    /// What the filesystem's UUID and hash seed are made from, so the same
    /// image gives the same identity: the manifest's digest.
    pub identity: Digest,
}

/// What [`build`] made.
#[derive(Clone, Debug)]
pub struct Report {
    pub size_mib: u64,
    pub inodes: u64,
    /// Device nodes left out of the disk (see [`build`]).
    pub devices_skipped: u64,
}

/// Whether the process is neither root nor under `fakeroot`, and so cannot
/// make files owned by anyone else. [`build`] needs this to be false.
#[must_use]
pub fn needs_fakeroot() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    !root && std::env::var_os("FAKEROOTKEY").is_none()
}

/// Runs this program again, with `args` (its arguments, without the program
/// name), under `fakeroot`, and returns its exit code. For a build run by an
/// ordinary user: the second run sees itself as root.
pub fn rerun_under_fakeroot(args: &[OsString]) -> Result<u8> {
    let exe = std::env::current_exe().map_err(|e| Error::io("finding rvpod's own path", e))?;
    let status = Command::new("fakeroot")
        .arg("--")
        .arg(exe)
        .args(args)
        .status()
        .map_err(|e| {
            Error::Tool(format!(
                "building an image as a user other than root needs fakeroot, which could not be run ({e}); \
                 install it (`apt-get install fakeroot`) or run as root"
            ))
        })?;
    Ok(status.code().map_or(1, |c| u8::try_from(c).unwrap_or(1)))
}

/// The tool `mke2fs`, from `MKE2FS`, the `PATH` or the places a user's `PATH`
/// often leaves out.
fn mke2fs() -> PathBuf {
    tool("MKE2FS", "mke2fs")
}

/// The tool `debugfs`, found as [`mke2fs`] is (`DEBUGFS` overrides).
fn debugfs() -> PathBuf {
    tool("DEBUGFS", "debugfs")
}

fn tool(variable: &str, name: &str) -> PathBuf {
    if let Some(path) = std::env::var_os(variable) {
        return path.into();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

/// How big the tree is, as ext4 will count it.
struct Measure {
    inodes: u64,
    blocks: u64,
    /// The latest modification time of any node, in seconds.
    latest: u64,
}

fn measure(tree: &Tree) -> Measure {
    let mut m = Measure {
        inodes: 0,
        blocks: 0,
        latest: 0,
    };
    let mut seen = HashSet::new();
    let mut work = vec![ROOT];
    while let Some(id) = work.pop() {
        if !seen.insert(id) {
            continue;
        }
        m.inodes += 1;
        m.latest = m.latest.max(tree.node(id).meta.mtime);
        match &tree.node(id).kind {
            Kind::Dir(children) => {
                // A directory entry is 8 bytes and the name, padded to 4.
                let bytes: u64 = children
                    .keys()
                    .map(|n| (8 + n.len() as u64).div_ceil(4) * 4)
                    .sum();
                m.blocks += bytes.div_ceil(BLOCK).max(1);
                work.extend(children.values());
            }
            Kind::File(data) => m.blocks += (data.len() as u64).div_ceil(BLOCK),
            // Short targets live in the inode.
            Kind::Symlink(target) if target.len() >= 60 => m.blocks += 1,
            _ => {}
        }
    }
    m
}

/// The least a filesystem can be and hold this much: the data blocks and
/// the inode tables, with none of ext4's own structures. A disk smaller than
/// this cannot work whatever mke2fs says, so it is refused before it runs.
fn floor_bytes(m: &Measure, extra_blocks: u64, inodes: u64) -> u64 {
    (m.blocks + extra_blocks) * BLOCK + inodes * INODE_SIZE
}

/// The size in MiB to try: the data, the inode tables, ext4's own structures
/// (extent blocks, bitmaps, group descriptors), and a margin.
fn estimate_mib(m: &Measure, extra_blocks: u64) -> u64 {
    let bytes = (m.blocks + extra_blocks) * BLOCK + m.inodes * INODE_SIZE;
    // 6% and 2 MiB for the filesystem's own, and the 1 MiB rounding.
    let padded = bytes + bytes / 16 + (3 << 20);
    padded.div_ceil(1 << 20).max(4)
}

fn uuid_from(identity: &Digest) -> String {
    let h = identity.hex();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Where staging stopped: what [`stage`] needs to carry between nodes.
struct Stage<'a> {
    tree: &'a Tree,
    /// Where each non-directory node was first written, so that its other
    /// names are hard links.
    written: HashMap<NodeId, PathBuf>,
    devices_skipped: u64,
}

/// Makes the private directory the disk is staged in, beside `out` (so the
/// finished image is renamed, not copied, into place). It is created with
/// mode 0700, whatever the umask, and is unique to this build, so nothing
/// else is ever removed with it. Everything the image controls (setuid
/// files, modes of any kind) is written inside it, where nobody else can
/// reach it, whatever the modes the layers give the files and directories.
fn private_dir(parent: &Path) -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(".rvpod-image-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(io_at(parent))
}

fn io_at(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |e| Error::io(path.display().to_string(), e)
}

impl Stage<'_> {
    /// Makes `path` hold what directory `id` holds, then gives the directory
    /// its owner, mode and time, which goes last so that a mode without write
    /// permission does not stop its own contents being written.
    ///
    /// This recurses once per directory of a path. The tree refuses paths
    /// deeper than 4096 names, and a path of more than 2048 cannot be made
    /// on Linux anyway (`PATH_MAX`, so it is an error here, not a crash), so
    /// the recursion is shallow.
    fn directory(&mut self, id: NodeId, path: &Path) -> Result<()> {
        let Kind::Dir(children) = &self.tree.node(id).kind else {
            unreachable!("only directories are staged as directories");
        };
        for (name, &child) in children {
            let child_path = path.join(OsStr::from_bytes(name));
            match &self.tree.node(child).kind {
                Kind::Dir(_) => {
                    fs::create_dir(&child_path).map_err(io_at(&child_path))?;
                    self.directory(child, &child_path)?;
                }
                _ => self.leaf(child, &child_path)?,
            }
        }
        self.finish(id, path, false)
    }

    /// Writes a node that is not a directory, or links it if an earlier name
    /// of it has been written.
    fn leaf(&mut self, id: NodeId, path: &Path) -> Result<()> {
        if let Some(first) = self.written.get(&id) {
            return fs::hard_link(first, path).map_err(io_at(path));
        }
        let node = self.tree.node(id);
        match &node.kind {
            Kind::File(data) => {
                let mut file = File::create(path).map_err(io_at(path))?;
                file.write_all(data).map_err(io_at(path))?;
            }
            Kind::Symlink(target) => {
                symlink(OsStr::from_bytes(target), path).map_err(io_at(path))?;
            }
            Kind::Device { .. } => {
                // Never made: a device node from an image is not something
                // to put on a disk the guest mounts, and the container
                // runtime makes the container's own /dev. (It would also
                // need the privilege to make one.) It is counted.
                self.devices_skipped += 1;
                return Ok(());
            }
            Kind::Fifo => {
                if !mknod(path, libc::S_IFIFO | (node.meta.mode & 0o7777), 0) {
                    return Err(io_at(path)(std::io::Error::last_os_error()));
                }
            }
            Kind::Dir(_) => unreachable!("directories are staged as directories"),
        }
        self.finish(id, path, matches!(node.kind, Kind::Symlink(_)))?;
        self.written.insert(id, path.to_owned());
        Ok(())
    }

    /// Owner, then mode (a change of owner clears setuid), then time. None of
    /// it opens the node: a FIFO would block, and a device node would be opened
    /// on the host.
    fn finish(&self, id: NodeId, path: &Path, symlink: bool) -> Result<()> {
        let meta = self.tree.node(id).meta;
        if symlink {
            lchown(path, Some(meta.uid), Some(meta.gid)).map_err(io_at(path))?;
        } else {
            chown(path, Some(meta.uid), Some(meta.gid)).map_err(io_at(path))?;
            fs::set_permissions(path, fs::Permissions::from_mode(meta.mode))
                .map_err(io_at(path))?;
        }
        set_mtime(path, meta.mtime).map_err(io_at(path))
    }
}

/// Sets the modification time of `path` itself (not what a symlink points to)
/// without opening it; the access time is left alone.
fn set_mtime(path: &Path, seconds: u64) -> std::io::Result<()> {
    let c_path = CString::new(path.as_os_str().to_owned().into_vec())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: libc::time_t::try_from(seconds).unwrap_or(libc::time_t::MAX),
            tv_nsec: 0,
        },
    ];
    // SAFETY: `c_path` is a valid NUL-terminated string and `times` points to
    // two timespecs, both alive for the call.
    let done = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if done == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn mknod(path: &Path, mode: libc::mode_t, dev: libc::dev_t) -> bool {
    let Ok(path) = CString::new(path.as_os_str().to_owned().into_vec()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string that outlives the call.
    unsafe { libc::mknod(path.as_ptr(), mode, dev) == 0 }
}

/// Writes the bundle (`config.json` and `rootfs/`) to a staging directory
/// beside `out`, and makes `out` from it. Needs root or `fakeroot` (see
/// [`needs_fakeroot`]). The staging directory is a new private one (mode
/// 0700) made in `out`'s directory, and is removed afterwards; nothing else
/// there is touched.
///
/// Device nodes are not written to the disk, and are counted in the report
/// (once per name); FIFOs are.
pub fn build(tree: &Tree, config_json: &[u8], out: &Path, options: &Options) -> Result<Report> {
    if needs_fakeroot() {
        return Err(Error::Tool(
            "making files owned by root needs root or fakeroot".to_owned(),
        ));
    }
    let parent = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let private = private_dir(parent)?;
    let staging = private.path().join("stage");
    // Not 0700: mke2fs gives the disk's root directory the mode of this one.
    // It is inside the private directory, so nobody else can see it.
    fs::create_dir(&staging).map_err(io_at(&staging))?;
    let result = build_in(tree, config_json, out, options, private.path(), &staging);
    let cleanup = private.close();
    let report = result?;
    cleanup.map_err(io_at(parent))?;
    Ok(report)
}

fn build_in(
    tree: &Tree,
    config_json: &[u8],
    out: &Path,
    options: &Options,
    private: &Path,
    staging: &Path,
) -> Result<Report> {
    let config_path = staging.join("config.json");
    fs::write(&config_path, config_json).map_err(io_at(&config_path))?;
    chown(&config_path, Some(0), Some(0)).map_err(io_at(&config_path))?;
    let rootfs = staging.join("rootfs");
    fs::create_dir(&rootfs).map_err(io_at(&rootfs))?;
    let mut stage = Stage {
        tree,
        written: HashMap::new(),
        devices_skipped: 0,
    };
    stage.directory(ROOT, &rootfs)?;
    chown(staging, Some(0), Some(0)).map_err(io_at(staging))?;
    fs::set_permissions(staging, fs::Permissions::from_mode(0o755)).map_err(io_at(staging))?;

    let measured = measure(tree);
    // The two the layers say nothing of are given the same time as the rest
    // (see [`stamp_times`]).
    let built_at = measured.latest.max(1);
    set_mtime(&config_path, built_at).map_err(io_at(&config_path))?;
    set_mtime(staging, built_at).map_err(io_at(staging))?;
    let inodes = measured.inodes + 3; // the root, config.json and rootfs's parent
    let config_blocks = (config_json.len() as u64).div_ceil(BLOCK) + 1;
    let partial = private.join("image.part");
    let floor = floor_bytes(&measured, config_blocks, inodes);
    if let Some(mib) = options.size_mib
        && mib << 20 < floor
    {
        return Err(Error::Tool(format!(
            "a {mib} MiB disk cannot hold this image: its files and inodes alone need {} MiB",
            floor.div_ceil(1 << 20)
        )));
    }
    let mut size_mib = options
        .size_mib
        .unwrap_or_else(|| estimate_mib(&measured, config_blocks));
    // An estimate that proves too small is grown, a few times; a size the
    // caller gave is theirs to get right.
    let attempts = if options.size_mib.is_some() { 1 } else { 4 };
    for attempt in 1..=attempts {
        let _ = fs::remove_file(&partial);
        let output = Command::new(mke2fs())
            .args([
                "-q",
                "-F",
                "-t",
                "ext4",
                "-b",
                "4096",
                "-m",
                "0",
                "-O",
                "^has_journal",
            ])
            .args(["-L", &options.label])
            .args(["-U", &uuid_from(&options.identity)])
            .arg("-E")
            .arg(format!("hash_seed={}", uuid_from(&options.identity)))
            .args(["-N", &(inodes + inodes / 8 + 64).to_string()])
            // The superblock, and each inode's creation time, are stamped with
            // the time of the build unless told otherwise.
            .env("SOURCE_DATE_EPOCH", built_at.to_string())
            .env("E2FSPROGS_FAKE_TIME", built_at.to_string())
            .arg("-d")
            .arg(staging)
            .arg(&partial)
            .arg(format!("{size_mib}m"))
            .output()
            .map_err(|e| Error::Tool(format!("could not run mke2fs ({e}); install e2fsprogs")))?;
        if output.status.success() {
            stamp_times(&partial, private, built_at, measured.inodes + 2)?;
            fs::rename(&partial, out).map_err(io_at(out))?;
            // (`private` is removed by the caller, with the staging in it.)
            return Ok(Report {
                size_mib,
                inodes,
                devices_skipped: stage.devices_skipped,
            });
        }
        let _ = fs::remove_file(&partial);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // The arithmetic above should have made the disk big enough; if
        // mke2fs says otherwise, its words are the only evidence, so grow
        // the estimate (never a size the caller gave) and say why.
        let too_small = ["space", "allocate", "inode"]
            .iter()
            .any(|w| stderr.contains(w));
        if attempt == attempts || !too_small {
            return Err(Error::Tool(format!(
                "mke2fs failed for a {size_mib} MiB disk: {}",
                stderr.trim()
            )));
        }
        eprintln!(
            "rvpod-oci: mke2fs says a {size_mib} MiB disk is too small ({}); trying a larger one",
            stderr.trim()
        );
        size_mib += size_mib / 4 + 2;
    }
    unreachable!("the last attempt returns")
}

/// Gives every inode of the disk the same change and access time, `time`.
///
/// `mke2fs -d` copies those two from the staging directory, where they are
/// the moment the build wrote each file, and no process can set a change
/// time. Left alone they would make every disk of the same image different,
/// in every block of the inode tables, and so every rebuild's chunks new to
/// whatever has published the last one's. `debugfs` writes them afterwards (and
/// the inodes' checksums with them). `used` is how many inodes there are
/// beyond the reserved ones, which `mke2fs` numbers from 11, and the root
/// (2) is done as well.
fn stamp_times(disk: &Path, private: &Path, time: u64, used: u64) -> Result<()> {
    use std::fmt::Write as _;
    let script = private.join("stamp.debugfs");
    let mut commands = String::new();
    for inode in std::iter::once(2).chain(11..=10 + used) {
        for field in ["ctime", "atime"] {
            let _ = writeln!(commands, "sif <{inode}> {field} @{time}");
        }
    }
    fs::write(&script, commands).map_err(io_at(&script))?;
    let output = Command::new(debugfs())
        .arg("-w")
        .arg("-f")
        .arg(&script)
        .arg(disk)
        .env("E2FSPROGS_FAKE_TIME", time.to_string())
        .output()
        .map_err(|e| Error::Tool(format!("could not run debugfs ({e}); install e2fsprogs")))?;
    // debugfs reports a command that failed on its standard output and still
    // exits 0, so its words are the only evidence.
    let said = String::from_utf8_lossy(&output.stdout);
    let errors: Vec<&str> = said
        .lines()
        .filter(|l| l.contains("sif:") || l.contains("rror"))
        .collect();
    if !output.status.success() || !errors.is_empty() {
        return Err(Error::Tool(format!(
            "debugfs could not set the disk's times: {}{}",
            errors.join("; "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    check_stamped(disk, time, used)
}

/// Asks the disk what [`stamp_times`] did, because the range of inodes it
/// stamps is arithmetic (`mke2fs` numbers the files from 11 on, one after
/// another) and not something it was told: if a different `mke2fs` numbered
/// them otherwise, a missed inode would only show as a disk that differs from
/// one built a second later, long after the build. Here it fails the build.
///
/// The disk's inodes in use (by its own count: the ten the format reserves
/// and the files) must be no more than were stamped, the last of them (taken
/// to be numbered one after another) must be a real inode with the time, and
/// the one after it must be unused. Stamping a few more than there are is
/// harmless, and happens (special files `mke2fs` does not make); stamping
/// fewer is what this is for. The root's inode is checked by its time too.
fn check_stamped(disk: &Path, time: u64, used: u64) -> Result<()> {
    let ask = |command: String| -> Result<String> {
        let output = Command::new(debugfs())
            .arg("-R")
            .arg(command)
            .arg(disk)
            .output()
            .map_err(|e| Error::Tool(format!("could not run debugfs ({e}); install e2fsprogs")))?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let stamped = 10 + used;
    let said = ask("stats".to_owned())?;
    let number = |label: &str| {
        said.lines()
            .find_map(|l| l.strip_prefix(label))
            .and_then(|rest| rest.trim().parse::<u64>().ok())
    };
    let (Some(total), Some(free)) = (number("Inode count:"), number("Free inodes:")) else {
        return Err(Error::Tool(
            "debugfs did not say how many inodes the disk has in use".to_owned(),
        ));
    };
    let in_use = total.saturating_sub(free);
    if in_use > stamped {
        return Err(Error::Tool(format!(
            "the disk has {in_use} inodes in use, and only {stamped} had their times set: mke2fs numbered the files differently from what the build assumes"
        )));
    }
    let hex = format!("0x{:08x}:", time & 0xffff_ffff);
    for inode in [2, in_use] {
        let said = ask(format!("stat <{inode}>"))?;
        let has = |field: &str| {
            said.lines()
                .any(|l| l.trim_start().starts_with(field) && l.contains(&hex))
        };
        if said.contains("bad type") || !has("ctime:") || !has("atime:") {
            return Err(Error::Tool(format!(
                "inode {inode} of the disk does not have the build's time after debugfs set it"
            )));
        }
    }
    if !ask(format!("stat <{}>", in_use + 1))?.contains("bad type") {
        return Err(Error::Tool(format!(
            "inode {} of the disk is in use, past the files counted: mke2fs numbered the files differently from what the build assumes",
            in_use + 1
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::process::Stdio;

    use tar::EntryType::{Directory, Link, Regular, Symlink};

    /// A tree of a few files, a link, a hard link and a setuid binary.
    fn tree() -> Tree {
        let mut builder = tar::Builder::new(Vec::new());
        let mut add = |kind, path: &str, data: &[u8], mode, uid, gid, link: Option<&str>| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(kind);
            h.set_size(data.len() as u64);
            h.set_mode(mode);
            h.set_uid(uid);
            h.set_gid(gid);
            h.set_mtime(1_700_000_000);
            match link {
                Some(target) => builder.append_link(&mut h, path, target).unwrap(),
                None => builder.append_data(&mut h, path, data).unwrap(),
            }
        };
        add(Directory, "etc/", b"", 0o755, 0, 0, None);
        add(Regular, "etc/shadow", b"root:!::\n", 0o640, 0, 42, None);
        add(Regular, "bin/busybox", &[7; 10_000], 0o4755, 0, 0, None);
        add(Link, "bin/sh", b"", 0o755, 0, 0, Some("bin/busybox"));
        add(Symlink, "bin/ash", b"", 0o777, 0, 0, Some("busybox"));
        add(
            Regular,
            "home/app/.profile",
            b"export A=1\n",
            0o600,
            1000,
            1000,
            None,
        );
        add(Directory, "private/", b"", 0o700, 1000, 1000, None);
        let mut tree = Tree::default();
        tree.apply_tar(&builder.into_inner().unwrap()[..]).unwrap();
        tree
    }

    fn have(tool: &str) -> bool {
        Command::new(tool)
            .arg("-V")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
            || Path::new("/usr/sbin").join(tool).exists()
    }

    fn debugfs(image: &Path, command: &str) -> String {
        let tool = if Path::new("/usr/sbin/debugfs").exists() {
            "/usr/sbin/debugfs"
        } else {
            "debugfs"
        };
        let out = Command::new(tool)
            .args(["-R", command])
            .arg(image)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Builds a disk from a synthetic tree and reads ownership, modes and hard
    /// links back out of the image with debugfs. Needs mke2fs and either root
    /// or fakeroot to run under; otherwise it says so and passes, as the
    /// guest tests do without a guest.
    /// A FIFO in a layer does not stop the build (opening it to set its time
    /// would block), a device node is left out and counted, and the time of a
    /// symlink is set. The build runs on a thread with a time limit.
    #[test]
    fn fifos_and_devices_are_staged_without_being_opened() {
        if needs_fakeroot() || !have("mke2fs") || !have("debugfs") {
            eprintln!("skipping: needs mke2fs and debugfs, and root or fakeroot");
            return;
        }
        let mut layer = tar::Builder::new(Vec::new());
        for (kind, path, link) in [
            (tar::EntryType::Fifo, "run/pipe", None),
            (tar::EntryType::Char, "dev/null", None),
            (tar::EntryType::Symlink, "dev/link", Some("null")),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(kind);
            h.set_mode(0o600);
            h.set_uid(0);
            h.set_gid(0);
            h.set_mtime(1_600_000_000);
            h.set_size(0);
            if kind == tar::EntryType::Char {
                h.set_device_major(1).unwrap();
                h.set_device_minor(3).unwrap();
            }
            match link {
                Some(target) => layer.append_link(&mut h, path, target).unwrap(),
                None => layer.append_data(&mut h, path, &b""[..]).unwrap(),
            }
        }
        let mut tree = Tree::default();
        tree.apply_tar(&layer.into_inner().unwrap()[..]).unwrap();
        let dir = std::env::temp_dir().join(format!("rvpod-oci-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let image = dir.join("x.ext4");
        let (done, result) = std::sync::mpsc::channel();
        let target = image.clone();
        std::thread::spawn(move || {
            let report = build(
                &tree,
                b"{}",
                &target,
                &Options {
                    size_mib: None,
                    label: "x".to_owned(),
                    identity: Digest::of(b"x"),
                },
            );
            let _ = done.send(report);
        });
        let report = result
            .recv_timeout(std::time::Duration::from_mins(1))
            .expect("the build hung")
            .unwrap();
        assert_eq!(report.devices_skipped, 1, "the device is left out");
        let device = debugfs(&image, "stat /rootfs/dev/null");
        assert!(!device.contains("Type:"), "no device node: {device}");
        let link = debugfs(&image, "stat /rootfs/dev/link");
        assert!(link.contains("Fast link dest"), "{link}");
        assert!(
            link.contains("2020"),
            "the link has the layer's time: {link}"
        );
        let pipe = debugfs(&image, "stat /rootfs/run/pipe");
        assert!(pipe.contains("Type: FIFO"), "{pipe}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_disk_has_the_owners_modes_and_links_the_layers_say() {
        if needs_fakeroot() || !have("mke2fs") || !have("debugfs") {
            eprintln!(
                "skipping: needs mke2fs and debugfs, and root or fakeroot (run: fakeroot -- cargo test -p rvpod-oci disk)"
            );
            return;
        }
        let dir = std::env::temp_dir().join(format!("rvpod-oci-disk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let image = dir.join("bundle.ext4");
        let report = build(
            &tree(),
            br#"{"ociVersion": "1.0.0"}"#,
            &image,
            &Options {
                size_mib: None,
                label: "rvpod-image".to_owned(),
                identity: Digest::of(b"test"),
            },
        )
        .unwrap();
        println!("built {} MiB, {} inodes", report.size_mib, report.inodes);
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            leftovers,
            ["bundle.ext4"],
            "the staging directory is removed"
        );
        let root = debugfs(&image, "stat /");
        assert!(
            root.contains("Mode:  0755"),
            "the disk's root is 0755: {root}"
        );

        let stat = |path: &str| debugfs(&image, &format!("stat {path}"));
        let field = |text: &str, name: &str| -> String {
            text.split(name)
                .nth(1)
                .and_then(|t| t.split_whitespace().next())
                .unwrap_or("")
                .to_owned()
        };
        let shadow = stat("/rootfs/etc/shadow");
        assert_eq!(field(&shadow, "Mode:"), "0640", "{shadow}");
        assert_eq!(field(&shadow, "User:"), "0", "{shadow}");
        assert_eq!(field(&shadow, "Group:"), "42", "{shadow}");
        let profile = stat("/rootfs/home/app/.profile");
        assert_eq!(
            (
                field(&profile, "User:").as_str(),
                field(&profile, "Group:").as_str()
            ),
            ("1000", "1000"),
            "{profile}"
        );
        let private = stat("/rootfs/private");
        assert_eq!(field(&private, "Mode:"), "0700", "{private}");
        assert_eq!(field(&private, "User:"), "1000", "{private}");
        let busybox = stat("/rootfs/bin/busybox");
        assert_eq!(field(&busybox, "Mode:"), "04755", "{busybox}");
        let sh = stat("/rootfs/bin/sh");
        assert_eq!(
            field(&busybox, "Inode:"),
            field(&sh, "Inode:"),
            "hard links share an inode"
        );
        assert_eq!(field(&busybox, "Links:"), "2", "{busybox}");
        assert!(stat("/rootfs/bin/ash").contains("Fast link dest: \"busybox\""));
        assert!(debugfs(&image, "cat /config.json").contains("ociVersion"));

        let check = Command::new(if Path::new("/usr/sbin/e2fsck").exists() {
            "/usr/sbin/e2fsck"
        } else {
            "e2fsck"
        })
        .args(["-fn"])
        .arg(&image)
        .output()
        .unwrap();
        assert!(
            check.status.success(),
            "{}",
            String::from_utf8_lossy(&check.stdout)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The same tree is the same bytes, however long after and wherever it
    /// is built: what makes a rebuilt image's chunks the ones already
    /// published. (The staging directory's own times differ between builds:
    /// the build clamps them.)
    #[test]
    fn the_same_tree_builds_the_same_disk_bytes() {
        if needs_fakeroot() || !have("mke2fs") {
            eprintln!(
                "skipping: needs mke2fs, and root or fakeroot (run: fakeroot -- cargo test -p rvpod-oci disk)"
            );
            return;
        }
        let dir = std::env::temp_dir().join(format!("rvpod-oci-same-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let options = Options {
            size_mib: None,
            label: "rvpod-image".to_owned(),
            identity: Digest::of(b"test"),
        };
        let mut disks = Vec::new();
        for name in ["first", "second"] {
            let image = dir.join(format!("{name}.ext4"));
            build(&tree(), br#"{"ociVersion": "1.0.0"}"#, &image, &options).unwrap();
            disks.push(fs::read(&image).unwrap());
            // The second build's staging files are made a second later.
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
        assert!(
            disks[0] == disks[1],
            "two builds of one tree differ ({} bytes differ)",
            disks[0]
                .iter()
                .zip(&disks[1])
                .filter(|(a, b)| a != b)
                .count()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_disk_size_that_is_too_small_is_refused_before_mke2fs_runs() {
        if needs_fakeroot() || !have("mke2fs") {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rvpod-oci-small-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut big = tree();
        let mut layer = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(3 << 20);
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        layer
            .append_data(&mut h, "big", std::io::repeat(1).take(3 << 20))
            .unwrap();
        big.apply_tar(&layer.into_inner().unwrap()[..]).unwrap();
        let err = build(
            &big,
            b"{}",
            &dir.join("x.ext4"),
            &Options {
                size_mib: Some(1),
                label: "x".to_owned(),
                identity: Digest::of(b"x"),
            },
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("a 1 MiB disk cannot hold this image"),
            "{err}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_estimate_covers_the_data_and_the_inodes() {
        let m = measure(&tree());
        // 7 files and links (hard link counted once), 5 directories.
        assert_eq!(m.inodes, 1 + 1 + 3 + 1 + 1 + 1 + 1 + 1 + 1 - 1);
        let mib = estimate_mib(&m, 2);
        assert!((4..=8).contains(&mib), "{mib}");
        assert_eq!(uuid_from(&Digest::of(b"x")).len(), 36);
    }

    /// Nothing from an image is reachable by other users while it is staged:
    /// the directory is 0700 whatever the umask, is unique, and a device is
    /// not made in it.
    #[test]
    fn the_staging_directory_is_private_and_holds_no_device() {
        let parent = std::env::temp_dir();
        let a = private_dir(&parent).unwrap();
        let b = private_dir(&parent).unwrap();
        assert_ne!(a.path(), b.path(), "each build has its own");
        for dir in [&a, &b] {
            let mode = fs::metadata(dir.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{mode:o}");
        }
        drop(b);
        if needs_fakeroot() {
            eprintln!("skipping the staging half: needs root or fakeroot");
            return;
        }
        let mut layer = tar::Builder::new(Vec::new());
        for (kind, path, mode) in [
            (tar::EntryType::Regular, "bin/su", 0o4755),
            (tar::EntryType::Char, "dev/mem", 0o666),
            (tar::EntryType::Block, "dev/sda", 0o666),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(kind);
            h.set_mode(mode);
            h.set_uid(0);
            h.set_gid(0);
            h.set_mtime(0);
            h.set_size(0);
            h.set_device_major(1).unwrap();
            h.set_device_minor(1).unwrap();
            layer.append_data(&mut h, path, &b""[..]).unwrap();
        }
        let mut tree = Tree::default();
        tree.apply_tar(&layer.into_inner().unwrap()[..]).unwrap();
        let rootfs = a.path().join("rootfs");
        fs::create_dir(&rootfs).unwrap();
        let mut stage = Stage {
            tree: &tree,
            written: HashMap::new(),
            devices_skipped: 0,
        };
        stage.directory(ROOT, &rootfs).unwrap();
        assert_eq!(stage.devices_skipped, 2);
        assert!(fs::symlink_metadata(rootfs.join("bin/su")).is_ok());
        assert!(fs::symlink_metadata(rootfs.join("dev/mem")).is_err());
        assert!(fs::symlink_metadata(rootfs.join("dev/sda")).is_err());
        // The setuid file is there, and the only way to it is through the
        // private directory.
        let su = fs::metadata(rootfs.join("bin/su"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(su & 0o7777, 0o4755);
        let top = fs::metadata(a.path()).unwrap().permissions().mode();
        assert_eq!(top & 0o077, 0, "nobody else may enter {top:o}");
    }
}
