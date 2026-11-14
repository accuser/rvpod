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
    /// Device nodes that could not be made (see [`build`]).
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
    if let Some(path) = std::env::var_os("MKE2FS") {
        return path.into();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|dir| dir.join("mke2fs"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("mke2fs"))
}

/// How big the tree is, as ext4 will count it.
struct Measure {
    inodes: u64,
    blocks: u64,
}

fn measure(tree: &Tree) -> Measure {
    fn walk(tree: &Tree, id: NodeId, seen: &mut HashSet<NodeId>, m: &mut Measure) {
        let node = tree.node(id);
        if !seen.insert(id) {
            return;
        }
        m.inodes += 1;
        match &node.kind {
            Kind::Dir(children) => {
                // A directory entry is 8 bytes and the name, padded to 4.
                let bytes: u64 = children
                    .keys()
                    .map(|n| (8 + n.len() as u64).div_ceil(4) * 4)
                    .sum();
                m.blocks += bytes.div_ceil(BLOCK).max(1);
                for child in children.values() {
                    walk(tree, *child, seen, m);
                }
            }
            Kind::File(data) => m.blocks += (data.len() as u64).div_ceil(BLOCK),
            // Short targets live in the inode.
            Kind::Symlink(target) if target.len() >= 60 => m.blocks += 1,
            _ => {}
        }
    }
    let mut m = Measure {
        inodes: 0,
        blocks: 0,
    };
    walk(tree, ROOT, &mut HashSet::new(), &mut m);
    m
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

fn io_at(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |e| Error::io(path.display().to_string(), e)
}

impl Stage<'_> {
    /// Makes `path` hold what directory `id` holds, then gives the directory
    /// its owner, mode and time, which goes last so that a mode without write
    /// permission does not stop its own contents being written.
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
            Kind::Device {
                block,
                major,
                minor,
            } => {
                let kind = if *block { libc::S_IFBLK } else { libc::S_IFCHR };
                let dev = libc::makedev(*major, *minor);
                if !mknod(path, kind | (node.meta.mode & 0o7777), dev) {
                    // Without the privilege to make devices (and outside
                    // fakeroot), they are left out: crun makes the container's
                    // own /dev, and images rarely carry any.
                    self.devices_skipped += 1;
                    return Ok(());
                }
            }
            Kind::Fifo => {
                if !mknod(path, libc::S_IFIFO | (node.meta.mode & 0o7777), 0) {
                    self.devices_skipped += 1;
                    return Ok(());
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
/// [`needs_fakeroot`]). The staging directory is removed afterwards.
///
/// Device nodes and FIFOs the process may not make are skipped and counted
/// in the report.
pub fn build(tree: &Tree, config_json: &[u8], out: &Path, options: &Options) -> Result<Report> {
    if needs_fakeroot() {
        return Err(Error::Tool(
            "making files owned by root needs root or fakeroot".to_owned(),
        ));
    }
    let staging = out.with_extension("staging");
    let _ = remove_tree(&staging);
    fs::create_dir_all(&staging).map_err(io_at(&staging))?;
    let result = build_in(tree, config_json, out, options, &staging);
    let cleanup = remove_tree(&staging);
    let report = result?;
    cleanup.map_err(io_at(&staging))?;
    Ok(report)
}

fn remove_tree(path: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn build_in(
    tree: &Tree,
    config_json: &[u8],
    out: &Path,
    options: &Options,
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
    let inodes = measured.inodes + 3; // the root, config.json and rootfs's parent
    let config_blocks = (config_json.len() as u64).div_ceil(BLOCK) + 1;
    let partial = out.with_extension("part");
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
            .arg("-d")
            .arg(staging)
            .arg(&partial)
            .arg(format!("{size_mib}m"))
            .output()
            .map_err(|e| Error::Tool(format!("could not run mke2fs ({e}); install e2fsprogs")))?;
        if output.status.success() {
            fs::rename(&partial, out).map_err(io_at(out))?;
            return Ok(Report {
                size_mib,
                inodes,
                devices_skipped: stage.devices_skipped,
            });
        }
        let _ = fs::remove_file(&partial);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let too_small = ["space", "allocate", "inode"]
            .iter()
            .any(|w| stderr.contains(w));
        if attempt == attempts || !too_small {
            return Err(Error::Tool(format!(
                "mke2fs failed for a {size_mib} MiB disk: {}",
                stderr.trim()
            )));
        }
        size_mib += size_mib / 4 + 2;
    }
    unreachable!("the last attempt returns")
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
    /// A FIFO and a device node in a layer do not stop the build (opening
    /// either to set its time would block, or touch the host), and the time of
    /// a symlink is set. The build runs on a thread with a time limit.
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
        assert_eq!(report.devices_skipped, 0, "root and fakeroot can make them");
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
        assert!(
            !dir.join("bundle.staging").exists(),
            "the staging directory is removed"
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

    #[test]
    fn a_disk_size_that_is_too_small_fails_with_mke2fss_message() {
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
            err.to_string().contains("mke2fs failed for a 1 MiB disk"),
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
}
