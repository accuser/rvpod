//! Python's bytecode for an image: what to run in the guest to make it, and
//! how to fold what it made back into the image's tree.
//!
//! An image such as `python:3-alpine` ships no `.pyc` files, so every start
//! compiles each module it imports from source, in the emulator, which costs
//! seconds per module. The cure is the one a distribution's package does: run
//! the image's own Python over its library once, at build time, and keep
//! the result. Only the image's own interpreter can write bytecode for that
//! interpreter (the format changes with every release), so the compiling is
//! done in the guest, as a container made from the image, by the `rvpod`
//! binary (`rvpod image build --precompile`). This module is the part that
//! needs no guest:
//!
//! - [`python_dirs`] finds the library directories to compile in the tree;
//! - [`command`] is the command the container runs (Python's `compileall`);
//! - [`fold`] reads the archive the guest made of the files it wrote, and puts
//!   the `.pyc` files, and nothing else, into the tree.
//!
//! The guest runs the container over an overlay, whose upper layer is in
//! memory, and the host reads what is in that layer ([`fold`]); it does not
//! let the guest write the image's disk. The tree is then written to a new
//! disk by the one code path that writes every image disk, so the bytecode
//! is laid out like any other file: sorted, owned by root, with the time of
//! the source it was compiled from, and nothing in it comes from the guest's
//! file system, its clock or the order its processes finished in. The
//! bytecode carries a hash of its source and no timestamp (see [`command`]),
//! so it is the same wherever it was made: used as it is for the standard
//! library, and checked against its source on import for `site-packages`.

use std::collections::BTreeMap;
use std::io::Read;

use crate::error::{Error, Result};
use crate::tree::{Kind, Tree};

/// The directories of Python's libraries in `tree` (`/usr/local/lib/python3.15`,
/// say), which hold the standard library and `site-packages`, as
/// absolute paths. Empty if the image has no Python.
#[must_use]
pub fn python_dirs(tree: &Tree) -> Vec<String> {
    let mut dirs = Vec::new();
    for lib in ["/usr/local/lib", "/usr/lib"] {
        let Ok(Some(id)) = tree.lookup(lib, true) else {
            continue;
        };
        let Kind::Dir(children) = &tree.node(id).kind else {
            continue;
        };
        for (name, &child) in children {
            let name = String::from_utf8_lossy(name);
            let is_python = name.strip_prefix("python3.").is_some_and(|minor| {
                !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit())
            });
            if is_python && matches!(tree.node(child).kind, Kind::Dir(_)) {
                dirs.push(format!("{lib}/{name}"));
            }
        }
    }
    dirs
}

/// What the container runs to compile: Python's own `compileall`, called
/// from `-c` because one `python3 -m compileall` writes bytecode of one
/// kind, and two are wanted.
///
/// - The standard library is compiled with `UNCHECKED_HASH`: the bytecode
///   holds a hash of its source and is never checked against it. Neither a
///   modification time nor the source needs to be right when it is used, so
///   what the build did to the files' times does not matter, and neither does
///   the time on the guest's clock (it has no real one). The library is not
///   written to by a container in the ordinary way, so nothing can make it
///   stale.
/// - `site-packages` is compiled with `CHECKED_HASH`. Python then hashes the
///   source when it imports a module, and recompiles if the bytecode is not
///   for it. That is what a user's `pip install --force-reinstall` or an
///   in-place patch of an installed package needs: with `UNCHECKED_HASH`, the
///   old bytecode would win silently. The hash of a source costs one read of
///   it per import, and the build is as deterministic (the hash is of the
///   source, not of when it was compiled).
///
/// Everything else is `compileall`'s default: quiet but for errors, and one
/// process (the guest has one hart, so workers would add nothing, and a pool
/// costs a start of `multiprocessing`). The exit status is non-zero if
/// anything failed to compile. The directories to compile are its arguments.
const COMPILE: &str = "\
import compileall, os, py_compile, re, sys
mode = py_compile.PycInvalidationMode
site = re.compile('/site-packages/')
ok = True
for lib in sys.argv[1:]:
    ok &= bool(compileall.compile_dir(lib, quiet=1, rx=site, invalidation_mode=mode.UNCHECKED_HASH))
    packages = os.path.join(lib, 'site-packages')
    if os.path.isdir(packages):
        ok &= bool(compileall.compile_dir(packages, quiet=1, invalidation_mode=mode.CHECKED_HASH))
sys.exit(0 if ok else 1)
";

/// The command that compiles `dirs` (see [`COMPILE`]), for the container to
/// run in place of the image's own: the image's `python3` over its library.
#[must_use]
pub fn command(dirs: &[String]) -> Vec<String> {
    ["python3", "-c", COMPILE]
        .into_iter()
        .map(str::to_owned)
        .chain(dirs.iter().cloned())
        .collect()
}

/// The most bytes of one bytecode file that [`fold`] takes. The largest in
/// Python's own library is well under a megabyte; this is for a guest that
/// writes something else and calls it bytecode, which would otherwise be read
/// into memory up to the size of the scratch disk.
const MAX_PYC_BYTES: u64 = 16 << 20;

/// What [`fold`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Folded {
    /// `.pyc` files added to the tree.
    pub files: u64,
    /// Bytes of bytecode.
    pub bytes: u64,
    /// Entries of the archive that were not bytecode of a source file in the
    /// tree, and were left out.
    pub ignored: u64,
}

/// The module a bytecode file is for, as the path of its source: `__pycache__/x.cpython-315.pyc`
/// beside `x.py`. `None` for anything that is not named like one.
fn source_of(path: &str) -> Option<String> {
    let (dir, file) = path.rsplit_once('/')?;
    let parent = dir.strip_suffix("/__pycache__")?;
    let module = file.strip_suffix(".pyc")?;
    let (name, _tag) = module.split_once(".cpython-")?;
    (!name.is_empty()).then(|| format!("{parent}/{name}.py"))
}

/// Reads `archive`, a tar of what the guest's compile run wrote, and adds
/// its `.pyc` files to `tree`.
///
/// Only regular files named `__pycache__/NAME.cpython-TAG.pyc`, beside a
/// `NAME.py` that the tree has, are taken; the guest is not trusted with
/// anything else (a directory's mode, a link, a file elsewhere). Each is added
/// as root's, mode 644, with the modification time of its source, so the tree
/// does not depend on the guest's clock or on who owned what there. The
/// archive's paths go through the tree's own checks.
pub fn fold(tree: &mut Tree, archive: impl Read) -> Result<Folded> {
    let mut folded = Folded::default();
    let mut layer = tar::Builder::new(Vec::new());
    // Sorted, so the layer is the same whatever order the guest listed files in.
    let mut found: BTreeMap<String, (String, Vec<u8>)> = BTreeMap::new();
    let mut reader = tar::Archive::new(archive);
    for entry in reader
        .entries()
        .map_err(|e| Error::Layer(format!("the guest's archive of bytecode: {e}")))?
    {
        let mut entry =
            entry.map_err(|e| Error::Layer(format!("reading the guest's archive: {e}")))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let path = format!("/{}", path.trim_start_matches("./").trim_start_matches('/'));
        // A `..` or `.` in the middle of a path names somewhere else, or the
        // same place twice: no bytecode file the guest wrote has one.
        if path.split('/').any(|part| part == ".." || part == ".") {
            folded.ignored += 1;
            continue;
        }
        if entry.size() > MAX_PYC_BYTES {
            return Err(Error::Layer(format!(
                "{path} in the guest's archive is {} bytes, over the {MAX_PYC_BYTES} that bytecode may be",
                entry.size()
            )));
        }
        let mut data = Vec::new();
        entry
            .read_to_end(&mut data)
            .map_err(|e| Error::Layer(format!("reading {path} from the guest's archive: {e}")))?;
        match source_of(&path) {
            Some(source) if tree.read_file(&source).is_some() && !data.is_empty() => {
                found.insert(path, (source, data));
            }
            _ => folded.ignored += 1,
        }
    }
    for (path, (source, data)) in found {
        let mtime = source_mtime(tree, &source);
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(mtime);
        layer
            .append_data(&mut header, path.trim_start_matches('/'), data.as_slice())
            .map_err(|e| Error::Layer(format!("adding {path}: {e}")))?;
        folded.files += 1;
        folded.bytes += data.len() as u64;
    }
    let layer = layer
        .into_inner()
        .map_err(|e| Error::Layer(format!("building the bytecode layer: {e}")))?;
    tree.apply_tar(layer.as_slice())?;
    Ok(folded)
}

/// The modification time of the file at `path`, or 0.
fn source_mtime(tree: &Tree, path: &str) -> u64 {
    tree.lookup(path, true)
        .ok()
        .flatten()
        .map_or(0, |id| tree.node(id).meta.mtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Meta;

    /// A layer of `(path, contents, mtime)` regular files.
    fn layer(files: &[(&str, &[u8], u64)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, data, mtime) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o600);
            h.set_uid(1234);
            h.set_gid(1234);
            h.set_mtime(*mtime);
            tar.append_data(&mut h, path, *data).unwrap();
        }
        tar.into_inner().unwrap()
    }

    fn tree() -> Tree {
        let mut tree = Tree::default();
        tree.apply_tar(
            layer(&[
                (
                    "usr/local/lib/python3.15/os.py",
                    b"import sys",
                    1_700_000_000,
                ),
                (
                    "usr/local/lib/python3.15/site-packages/pip/__init__.py",
                    b"",
                    5,
                ),
                ("usr/local/lib/python3.15/lib-dynload/x.so", b"elf", 5),
                ("usr/local/lib/python3/x", b"not a library", 5),
                ("usr/lib/python3.x/y.py", b"", 5),
            ])
            .as_slice(),
        )
        .unwrap();
        tree
    }

    #[test]
    fn finds_the_pythons_libraries() {
        assert_eq!(python_dirs(&tree()), vec!["/usr/local/lib/python3.15"]);
        assert!(python_dirs(&Tree::default()).is_empty());
    }

    /// The standard library's bytecode is never checked, and `site-packages`'
    /// always is; the directories are the command's arguments, so that none
    /// of them is parsed as part of the script.
    #[test]
    fn the_command_compiles_each_directory_as_arguments() {
        let dirs = vec!["/usr/local/lib/python3.15".to_owned()];
        let command = command(&dirs);
        assert_eq!(command[..2], ["python3", "-c"]);
        assert_eq!(command[3..], ["/usr/local/lib/python3.15"]);
        assert!(command[2].contains("UNCHECKED_HASH"));
        assert!(command[2].contains("CHECKED_HASH"));
        assert!(!command[2].contains("/usr/local"));
    }

    #[test]
    fn names_the_source_of_a_bytecode_file() {
        assert_eq!(
            source_of("/usr/lib/python3.15/__pycache__/os.cpython-315.pyc").as_deref(),
            Some("/usr/lib/python3.15/os.py")
        );
        assert_eq!(source_of("/a/os.cpython-315.pyc"), None);
        assert_eq!(source_of("/a/__pycache__/os.pyc"), None);
        assert_eq!(source_of("/a/__pycache__/os.cpython-315.txt"), None);
        assert_eq!(source_of("/a/__pycache__/.cpython-315.pyc"), None);
    }

    /// Only bytecode for a source the tree has is taken, as root's and with the
    /// source's time, whatever the archive says of its owner and mode; and
    /// the files of a shuffled archive give the same tree.
    #[test]
    fn folds_bytecode_and_nothing_else() {
        let archive = layer(&[
            (
                "./usr/local/lib/python3.15/__pycache__/os.cpython-315.pyc",
                b"BYTECODE",
                999,
            ),
            (
                "./usr/local/lib/python3.15/site-packages/pip/__pycache__/__init__.cpython-315.pyc",
                b"PIP",
                1,
            ),
            // Not bytecode, or for a source that is not there.
            ("./etc/passwd", b"root::0:0", 1),
            (
                "./usr/local/lib/python3.15/__pycache__/gone.cpython-315.pyc",
                b"X",
                1,
            ),
            (
                "./usr/local/lib/python3.15/__pycache__/os.cpython-315.pyc.tmp",
                b"X",
                1,
            ),
        ]);
        let mut t = tree();
        let folded = fold(&mut t, archive.as_slice()).unwrap();
        assert_eq!(
            folded,
            Folded {
                files: 2,
                bytes: 11,
                ignored: 3
            }
        );
        let path = "/usr/local/lib/python3.15/__pycache__/os.cpython-315.pyc";
        assert_eq!(t.read_file(path), Some(b"BYTECODE".as_slice()));
        let id = t.lookup(path, true).unwrap().unwrap();
        assert_eq!(
            t.node(id).meta,
            Meta {
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime: 1_700_000_000
            }
        );
        let dir = t
            .lookup("/usr/local/lib/python3.15/__pycache__", true)
            .unwrap()
            .unwrap();
        assert_eq!(
            t.node(dir).meta,
            Meta {
                mode: 0o755,
                uid: 0,
                gid: 0,
                // Made for the file, so it has the file's time.
                mtime: 1_700_000_000
            }
        );
        assert_eq!(t.read_file("/etc/passwd"), None);
        assert!(
            t.read_file(
                "/usr/local/lib/python3.15/site-packages/pip/__pycache__/__init__.cpython-315.pyc"
            )
            .is_some()
        );
    }

    /// An entry with a `..` in its path is not taken, whatever it would be
    /// beside, and nothing is written outside the library.
    #[test]
    fn a_path_that_climbs_out_is_ignored() {
        // The builder refuses such a name, so the header is written raw.
        let mut tar = tar::Builder::new(Vec::new());
        for name in [
            "./usr/local/lib/python3.15/../python3.15/__pycache__/os.cpython-315.pyc",
            "./usr/local/lib/python3.15/__pycache__/../../../../../x/__pycache__/os.cpython-315.pyc",
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_mode(0o644);
            let bytes = name.as_bytes();
            h.as_old_mut().name[..bytes.len()].copy_from_slice(bytes);
            h.set_cksum();
            tar.append(&h, &b"X"[..]).unwrap();
        }
        let archive = tar.into_inner().unwrap();
        let mut t = tree();
        let folded = fold(&mut t, archive.as_slice()).unwrap();
        assert_eq!(
            folded,
            Folded {
                files: 0,
                bytes: 0,
                ignored: 2
            }
        );
        assert!(
            t.lookup("/usr/local/lib/python3.15/__pycache__", true)
                .unwrap()
                .is_none()
        );
    }

    /// A "bytecode" file over the cap fails the fold: it is read into memory.
    #[test]
    fn an_oversized_entry_fails_the_fold() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(MAX_PYC_BYTES + 1);
        h.set_mode(0o644);
        h.set_path("usr/local/lib/python3.15/__pycache__/os.cpython-315.pyc")
            .unwrap();
        h.set_cksum();
        // The header says it is big; the archive need not hold it all, as the
        // size is checked before a byte is read.
        tar.append(&h, std::io::repeat(0).take(MAX_PYC_BYTES + 1))
            .unwrap();
        let archive = tar.into_inner().unwrap();
        let error = fold(&mut tree(), archive.as_slice()).unwrap_err();
        assert!(error.to_string().contains("over the"), "{error}");
    }
}
