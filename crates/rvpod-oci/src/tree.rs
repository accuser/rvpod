//! The root filesystem as a tree in memory, built by applying layers.
//!
//! Layers are never unpacked onto the host. Each entry of each layer is
//! applied to this tree, which is the only place the rules of the OCI image
//! layout live:
//!
//! - **Paths** are checked before anything is done with them: an absolute
//!   path, or one with a `..` in it, is an error ([`Error::UnsafePath`]), and
//!   so is one that goes through a file. Nothing a layer says can name
//!   anything outside the tree, because there is nothing outside it.
//! - **Symlinks** are data. A layer that writes through one (`bin/x`
//!   where `bin` is a link to `usr/bin`) is resolved as a container's
//!   `chroot` would, inside the tree, so an absolute link points at the
//!   tree's own root, never the host's. A link to nowhere is an error.
//! - **Whiteouts**: `.wh.<name>` deletes `<name>`, and `.wh..wh..opq` makes
//!   its directory opaque (every entry from lower layers is deleted).
//!   Both apply only to what lower layers put there, as the specification
//!   requires, whatever the order of the entries in the layer's archive.
//! - **Hard links** share one node, so they are still hard links on the
//!   disk, and deleting one name leaves the others.
//! - **Devices** and FIFOs are kept as what they are (for the disk builder to
//!   try to make). Extended attributes are dropped.
//!
//! The tree is held in memory, so an image's uncompressed size is the
//! builder's memory use; [`Tree::with_limit`] bounds it, so a layer that
//! inflates enormously fails instead of exhausting the host.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read};

use crate::error::{Error, Result};

/// A node's index in the tree.
pub type NodeId = usize;

/// The root directory.
pub const ROOT: NodeId = 0;

/// The most symlinks one path lookup follows, as Linux's own limit.
const MAX_SYMLINKS: u32 = 40;
/// The default limit on the bytes of file contents in a tree: 2 GiB.
const DEFAULT_LIMIT: u64 = 2 << 30;
/// The default limit on the nodes in a tree (every file, directory and
/// link ever made, as the arena never gives a slot back): a million, which
/// is several times the largest base images.
const DEFAULT_MAX_NODES: usize = 1_000_000;
/// The deepest a path in a layer may go, in names. Linux's `PATH_MAX` of
/// 4096 bytes allows no more than 2048, so no real image comes near.
const MAX_DEPTH: usize = 4096;
/// The longest a name may be, as `NAME_MAX`.
const MAX_NAME: usize = 255;
/// The longest a symlink's target may be, as `PATH_MAX`.
const MAX_TARGET: usize = 4096;

/// What every kind of node has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    /// Permission bits, with setuid, setgid and sticky: no file type.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Seconds since the epoch.
    pub mtime: u64,
}

/// What a node is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A directory: its entries by name.
    Dir(BTreeMap<Vec<u8>, NodeId>),
    File(Vec<u8>),
    /// A symbolic link, with its target as written.
    Symlink(Vec<u8>),
    Device {
        block: bool,
        major: u32,
        minor: u32,
    },
    Fifo,
}

/// One inode.
#[derive(Clone, Debug)]
pub struct Node {
    pub meta: Meta,
    pub kind: Kind,
    /// How many directory entries name this node.
    pub links: u32,
}

/// What applying one layer did, for the log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayerStats {
    /// Entries added or replaced.
    pub entries: u64,
    /// Entries removed by whiteouts (an opaque directory counts the
    /// entries it emptied).
    pub whiteouts: u64,
}

/// The root filesystem.
#[derive(Debug)]
pub struct Tree {
    nodes: Vec<Node>,
    /// Bytes of file contents held.
    bytes: u64,
    limit: u64,
    max_nodes: usize,
}

impl Default for Tree {
    fn default() -> Self {
        Self::with_limit(DEFAULT_LIMIT)
    }
}

/// A `.wh.` name's prefix, and the marker that makes a directory opaque.
const WHITEOUT: &[u8] = b".wh.";
const OPAQUE: &[u8] = b".wh..wh..opq";

/// The (directory, name) entries a layer has made so far, which its own
/// whiteouts must not touch.
type Created = HashSet<(NodeId, Vec<u8>)>;

/// Splits a layer's path into names. `.` and empty parts are dropped; `..`
/// and absolute paths are refused, and so are paths deeper than
/// [`MAX_DEPTH`] and names longer than [`MAX_NAME`]. The depth bound is what
/// keeps every walk over the tree (the disk builder's among them) shallow.
fn split(path: &[u8]) -> Result<Vec<Vec<u8>>> {
    let unsafe_path = |why| Error::UnsafePath {
        path: String::from_utf8_lossy(path).into_owned(),
        why,
    };
    if path.first() == Some(&b'/') {
        return Err(unsafe_path("absolute"));
    }
    if path.contains(&0) {
        return Err(unsafe_path("not a path (it has a NUL in it)"));
    }
    let mut names = Vec::new();
    for part in path.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => return Err(unsafe_path("trying to leave the root filesystem (..)")),
            name if name.len() > MAX_NAME => {
                return Err(unsafe_path("a name longer than 255 bytes"));
            }
            name => {
                if names.len() >= MAX_DEPTH {
                    return Err(unsafe_path("deeper than 4096 names"));
                }
                names.push(name.to_vec());
            }
        }
    }
    Ok(names)
}

impl Tree {
    /// An empty tree (a root directory owned by root, mode 755) that may
    /// hold `limit` bytes of file contents.
    #[must_use]
    pub fn with_limit(limit: u64) -> Self {
        Self::with_limits(limit, DEFAULT_MAX_NODES)
    }

    /// An empty tree that may hold `limit` bytes of file contents and
    /// `max_nodes` nodes (files, directories, links; a name removed again
    /// still counts, as its slot is not reused).
    #[must_use]
    pub fn with_limits(limit: u64, max_nodes: usize) -> Self {
        Self {
            nodes: vec![Node {
                meta: Meta {
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                },
                kind: Kind::Dir(BTreeMap::new()),
                links: 1,
            }],
            bytes: 0,
            limit,
            max_nodes,
        }
    }

    #[must_use]
    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id]
    }

    /// Bytes of file contents in the arena (what is still named).
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Looks `path` up in the tree, following symlinks as a container
    /// would (the final one too if `follow_final`), or `None` if it is not
    /// there. `path` is checked like a layer's.
    pub fn lookup(&self, path: &str, follow_final: bool) -> Result<Option<NodeId>> {
        self.walk(
            split(path.trim_start_matches('/').as_bytes())?,
            follow_final,
        )
    }

    /// The contents of the regular file at `path` (through symlinks).
    #[must_use]
    pub fn read_file(&self, path: &str) -> Option<&[u8]> {
        let id = self.lookup(path, true).ok()??;
        match &self.nodes[id].kind {
            Kind::File(data) => Some(data),
            _ => None,
        }
    }

    /// Whether `path` is a directory (through symlinks).
    #[must_use]
    pub fn is_dir(&self, path: &str) -> bool {
        matches!(
            self.lookup(path, true)
                .ok()
                .flatten()
                .map(|id| &self.nodes[id].kind),
            Some(Kind::Dir(_))
        )
    }

    /// Resolves `names` from the root as a chroot would. `Ok(None)` if a
    /// name is missing, or goes through something that is not a directory;
    /// an error only for a loop of symlinks.
    fn walk(&self, names: Vec<Vec<u8>>, follow_final: bool) -> Result<Option<NodeId>> {
        Ok(self
            .walk_from(vec![ROOT], names, follow_final)?
            .and_then(|stack| stack.last().copied()))
    }

    /// [`Self::walk`] from the directory at the top of `stack` (the
    /// directories from the root to it), giving the stack of the result: the
    /// directories from the root to what was found (the node itself on top,
    /// when it is a directory; otherwise its parent's stack is not needed).
    fn walk_from(
        &self,
        mut stack: Vec<NodeId>,
        names: Vec<Vec<u8>>,
        follow_final: bool,
    ) -> Result<Option<Vec<NodeId>>> {
        let mut queue: VecDeque<Vec<u8>> = names.into();
        let mut followed = 0;
        while let Some(name) = queue.pop_front() {
            match name.as_slice() {
                b"" | b"." => continue,
                b".." => {
                    if stack.len() > 1 {
                        stack.pop();
                    }
                    continue;
                }
                _ => {}
            }
            let current = *stack.last().expect("the stack always holds the root");
            let Kind::Dir(children) = &self.nodes[current].kind else {
                return Ok(None);
            };
            let Some(&child) = children.get(&name) else {
                return Ok(None);
            };
            let last = queue.is_empty();
            match &self.nodes[child].kind {
                Kind::Symlink(target) if !last || follow_final => {
                    followed += 1;
                    if followed > MAX_SYMLINKS {
                        return Err(Error::Layer(
                            "too many levels of symbolic links in the image".to_owned(),
                        ));
                    }
                    if target.first() == Some(&b'/') {
                        stack.truncate(1);
                    }
                    for part in target.split(|b| *b == b'/').rev() {
                        queue.push_front(part.to_vec());
                    }
                }
                Kind::Dir(_) => stack.push(child),
                _ if last => {
                    stack.push(child);
                    return Ok(Some(stack));
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(stack))
    }

    /// The directory at `names`, with any that are missing made (mode 755,
    /// root's, dated `mtime`) and recorded in `created`. One pass down the
    /// path, so the cost is the path's length, not its square.
    fn ensure_dir(
        &mut self,
        names: &[Vec<u8>],
        mtime: u64,
        created: &mut Created,
    ) -> Result<NodeId> {
        let mut stack = vec![ROOT];
        for (i, name) in names.iter().enumerate() {
            let here = || String::from_utf8_lossy(&names[..=i].join(&b'/')).into_owned();
            let dir = *stack.last().expect("the stack always holds the root");
            let child = self.dir_mut(dir).get(name).copied();
            match child.map(|id| (id, &self.nodes[id].kind)) {
                None => {
                    let id = self.add(Node {
                        meta: Meta {
                            mode: 0o755,
                            uid: 0,
                            gid: 0,
                            mtime,
                        },
                        kind: Kind::Dir(BTreeMap::new()),
                        links: 1,
                    });
                    self.dir_mut(dir).insert(name.clone(), id);
                    created.insert((dir, name.clone()));
                    stack.push(id);
                }
                Some((id, Kind::Dir(_))) => stack.push(id),
                Some((_, Kind::Symlink(_))) => {
                    // Resolved from here, inside the tree.
                    let resolved =
                        self.walk_from(std::mem::take(&mut stack), vec![name.clone()], true)?;
                    let Some(resolved) = resolved else {
                        return Err(Error::Layer(format!(
                            "{} is a link to nowhere, but a layer puts something under it",
                            here()
                        )));
                    };
                    let top = *resolved.last().expect("a walk's stack holds the root");
                    if !matches!(self.nodes[top].kind, Kind::Dir(_)) {
                        return Err(Error::Layer(format!(
                            "{} is not a directory, but a layer puts something under it",
                            here()
                        )));
                    }
                    stack = resolved;
                }
                Some(_) => {
                    return Err(Error::Layer(format!(
                        "{} is not a directory, but a layer puts something under it",
                        here()
                    )));
                }
            }
        }
        Ok(*stack.last().expect("the stack always holds the root"))
    }

    /// Makes the directory `path` and any missing parents (as the container
    /// runtime would for a working directory), as root's, mode 755.
    pub fn make_dir_all(&mut self, path: &str) -> Result<()> {
        let names = split(path.trim_start_matches('/').as_bytes())?;
        self.ensure_dir(&names, 0, &mut Created::new()).map(drop)
    }

    fn add(&mut self, node: Node) -> NodeId {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn dir_mut(&mut self, id: NodeId) -> &mut BTreeMap<Vec<u8>, NodeId> {
        match &mut self.nodes[id].kind {
            Kind::Dir(children) => children,
            _ => unreachable!("node {id} is a directory"),
        }
    }

    /// Removes the entry `name` of `dir`, and whatever that leaves unnamed.
    /// Returns how many entries went with it.
    fn unlink(&mut self, dir: NodeId, name: &[u8]) -> u64 {
        match self.dir_mut(dir).remove(name) {
            Some(id) => self.release(id),
            None => 0,
        }
    }

    /// Drops one name of `id`, freeing the node if it was the last (and
    /// what only it named, with an explicit stack, not recursion: a tree is
    /// as deep as the image says, within [`MAX_DEPTH`], but this need not
    /// depend on that).
    fn release(&mut self, id: NodeId) -> u64 {
        let mut removed = 0;
        let mut work = vec![id];
        while let Some(id) = work.pop() {
            removed += 1;
            self.nodes[id].links -= 1;
            if self.nodes[id].links == 0 {
                match std::mem::replace(&mut self.nodes[id].kind, Kind::Fifo) {
                    Kind::File(data) => self.bytes -= data.len() as u64,
                    Kind::Dir(children) => work.extend(children.into_values()),
                    _ => {}
                }
            }
        }
        removed
    }

    /// Applies one layer, given as the (possibly compressed) bytes of its
    /// blob: gzip and zstd are recognised by their first bytes.
    pub fn apply_layer(&mut self, blob: impl Read) -> Result<LayerStats> {
        let mut blob = BufReader::new(blob);
        let head = blob
            .fill_buf()
            .map_err(|e| Error::io("reading a layer", e))?;
        if head.starts_with(&[0x1f, 0x8b]) {
            self.apply_tar(flate2::bufread::GzDecoder::new(blob))
        } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
            let decoder = ruzstd::decoding::StreamingDecoder::new(blob)
                .map_err(|e| Error::Layer(format!("zstd layer: {e}")))?;
            self.apply_tar(decoder)
        } else {
            self.apply_tar(blob)
        }
    }

    /// Applies one layer given as an uncompressed tar archive.
    #[allow(clippy::too_many_lines)] // one match over the entry types
    pub fn apply_tar(&mut self, tar: impl Read) -> Result<LayerStats> {
        let mut stats = LayerStats::default();
        let mut created = Created::new();
        let mut archive = tar::Archive::new(tar);
        let entries = archive
            .entries()
            .map_err(|e| Error::Layer(format!("layer is not a tar archive: {e}")))?;
        for entry in entries {
            let mut entry = entry.map_err(|e| Error::Layer(format!("reading a layer: {e}")))?;
            let kind = entry.header().entry_type();
            if matches!(
                kind,
                tar::EntryType::XGlobalHeader | tar::EntryType::XHeader
            ) {
                continue;
            }
            let raw_path = entry.path_bytes().into_owned();
            let names = split(&raw_path)?;
            let layer_err = |what: &str, e: std::io::Error| {
                Error::Layer(format!(
                    "{what} of {}: {e}",
                    String::from_utf8_lossy(&raw_path)
                ))
            };
            let header = entry.header();
            let meta = Meta {
                mode: header.mode().map_err(|e| layer_err("mode", e))? & 0o7777,
                uid: u32::try_from(header.uid().map_err(|e| layer_err("owner", e))?).map_err(
                    |_| {
                        Error::Layer(format!(
                            "owner of {} is too large",
                            String::from_utf8_lossy(&raw_path)
                        ))
                    },
                )?,
                gid: u32::try_from(header.gid().map_err(|e| layer_err("group", e))?).map_err(
                    |_| {
                        Error::Layer(format!(
                            "group of {} is too large",
                            String::from_utf8_lossy(&raw_path)
                        ))
                    },
                )?,
                mtime: header.mtime().map_err(|e| layer_err("time", e))?,
            };

            // Room for this entry and the directories it may make.
            if self.nodes.len() + names.len() > self.max_nodes {
                return Err(Error::Layer(format!(
                    "the image has more than {} files, directories and links (at {})",
                    self.max_nodes,
                    String::from_utf8_lossy(&raw_path)
                )));
            }

            // The root itself: only its directory metadata can change.
            let Some((name, parent_names)) = names.split_last() else {
                if kind == tar::EntryType::Directory {
                    self.nodes[ROOT].meta = meta;
                }
                continue;
            };

            // Whiteouts.
            if name == OPAQUE {
                if let Some(dir) = self.walk(parent_names.to_vec(), true)?
                    && matches!(self.nodes[dir].kind, Kind::Dir(_))
                {
                    let stale: Vec<Vec<u8>> = self
                        .dir_mut(dir)
                        .keys()
                        .filter(|n| !created.contains(&(dir, (*n).clone())))
                        .cloned()
                        .collect();
                    for n in stale {
                        stats.whiteouts += self.unlink(dir, &n);
                    }
                }
                continue;
            }
            if name.starts_with(WHITEOUT) {
                // `.wh..wh.` names are the specification's other markers
                // (aufs bookkeeping); none of them names a file.
                if !name.starts_with(b".wh..wh.") {
                    let target = &name[WHITEOUT.len()..];
                    if let Some(dir) = self.walk(parent_names.to_vec(), true)?
                        && matches!(self.nodes[dir].kind, Kind::Dir(_))
                        && !created.contains(&(dir, target.to_vec()))
                    {
                        stats.whiteouts += self.unlink(dir, target);
                    }
                }
                continue;
            }

            // What the entry is, before anything is changed: a bad entry
            // leaves the tree as it was for this entry.
            let new_kind = match kind {
                tar::EntryType::Regular | tar::EntryType::Continuous => {
                    let size = entry.size();
                    if self.bytes + size > self.limit {
                        return Err(Error::Layer(format!(
                            "the image holds more than {} bytes of files (at {})",
                            self.limit,
                            String::from_utf8_lossy(&raw_path)
                        )));
                    }
                    let mut data =
                        Vec::with_capacity(usize::try_from(size).unwrap_or(0).min(1 << 24));
                    entry
                        .read_to_end(&mut data)
                        .map_err(|e| layer_err("contents", e))?;
                    Some(Kind::File(data))
                }
                tar::EntryType::Directory => Some(Kind::Dir(BTreeMap::new())),
                tar::EntryType::Symlink => {
                    let target = entry
                        .link_name_bytes()
                        .ok_or_else(|| {
                            Error::Layer(format!(
                                "symlink {} has no target",
                                String::from_utf8_lossy(&raw_path)
                            ))
                        })?
                        .into_owned();
                    if target.len() > MAX_TARGET {
                        return Err(Error::Layer(format!(
                            "symlink {} has a target longer than {MAX_TARGET} bytes",
                            String::from_utf8_lossy(&raw_path)
                        )));
                    }
                    Some(Kind::Symlink(target))
                }
                tar::EntryType::Char | tar::EntryType::Block => {
                    let header = entry.header();
                    let number = |n: std::io::Result<Option<u32>>| {
                        n.map_err(|e| layer_err("device number", e))
                            .map(Option::unwrap_or_default)
                    };
                    Some(Kind::Device {
                        block: kind == tar::EntryType::Block,
                        major: number(header.device_major())?,
                        minor: number(header.device_minor())?,
                    })
                }
                tar::EntryType::Fifo => Some(Kind::Fifo),
                tar::EntryType::Link => None,
                other => {
                    return Err(Error::Layer(format!(
                        "{} is a tar entry of a type ({other:?}) that images do not use",
                        String::from_utf8_lossy(&raw_path)
                    )));
                }
            };

            let dir = self.ensure_dir(parent_names, meta.mtime, &mut created)?;
            let id = if let Some(kind) = new_kind {
                // A directory over a directory is merged: it keeps its
                // contents and takes the new metadata.
                if let (Kind::Dir(_), Some(&existing)) = (&kind, self.dir_mut(dir).get(name))
                    && matches!(self.nodes[existing].kind, Kind::Dir(_))
                {
                    self.nodes[existing].meta = meta;
                    created.insert((dir, name.clone()));
                    stats.entries += 1;
                    continue;
                }
                self.unlink(dir, name);
                if let Kind::File(data) = &kind {
                    self.bytes += data.len() as u64;
                }
                self.add(Node {
                    meta: if matches!(kind, Kind::Symlink(_)) {
                        Meta {
                            mode: 0o777,
                            ..meta
                        }
                    } else {
                        meta
                    },
                    kind,
                    links: 1,
                })
            } else {
                // A hard link: another name for a node already in the tree.
                let target_path = entry
                    .link_name_bytes()
                    .ok_or_else(|| {
                        Error::Layer(format!(
                            "hard link {} has no target",
                            String::from_utf8_lossy(&raw_path)
                        ))
                    })?
                    .into_owned();
                let target = self
                    .walk(split(&target_path)?, false)?
                    .filter(|id| !matches!(self.nodes[*id].kind, Kind::Dir(_)))
                    .ok_or_else(|| {
                        Error::Layer(format!(
                            "{} is a hard link to {}, which is not a file in the image",
                            String::from_utf8_lossy(&raw_path),
                            String::from_utf8_lossy(&target_path)
                        ))
                    })?;
                self.unlink(dir, name);
                self.nodes[target].links += 1;
                target
            };
            self.dir_mut(dir).insert(name.clone(), id);
            created.insert((dir, name.clone()));
            stats.entries += 1;
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a tar archive in memory, entry by entry.
    struct Layer(tar::Builder<Vec<u8>>);

    impl Default for Layer {
        fn default() -> Self {
            Self(tar::Builder::new(Vec::new()))
        }
    }

    impl Layer {
        fn header(kind: tar::EntryType, mode: u32, uid: u64, gid: u64) -> tar::Header {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(kind);
            h.set_mode(mode);
            h.set_uid(uid);
            h.set_gid(gid);
            h.set_mtime(1_700_000_000);
            h.set_size(0);
            h
        }

        fn file(mut self, path: &str, data: &[u8], mode: u32, uid: u64, gid: u64) -> Self {
            let mut h = Self::header(tar::EntryType::Regular, mode, uid, gid);
            h.set_size(data.len() as u64);
            self.0.append_data(&mut h, path, data).unwrap();
            self
        }

        fn dir(mut self, path: &str, mode: u32) -> Self {
            let mut h = Self::header(tar::EntryType::Directory, mode, 0, 0);
            self.0.append_data(&mut h, path, &b""[..]).unwrap();
            self
        }

        fn symlink(mut self, path: &str, target: &str) -> Self {
            let mut h = Self::header(tar::EntryType::Symlink, 0o777, 0, 0);
            self.0.append_link(&mut h, path, target).unwrap();
            self
        }

        fn hardlink(mut self, path: &str, target: &str) -> Self {
            let mut h = Self::header(tar::EntryType::Link, 0o644, 0, 0);
            self.0.append_link(&mut h, path, target).unwrap();
            self
        }

        fn device(mut self, path: &str, major: u32, minor: u32) -> Self {
            let mut h = Self::header(tar::EntryType::Char, 0o666, 0, 5);
            h.set_device_major(major).unwrap();
            h.set_device_minor(minor).unwrap();
            self.0.append_data(&mut h, path, &b""[..]).unwrap();
            self
        }

        fn bytes(self) -> Vec<u8> {
            self.0.into_inner().unwrap()
        }
    }

    fn contents<'a>(tree: &'a Tree, path: &str) -> Option<&'a [u8]> {
        tree.read_file(path)
    }

    fn names(tree: &Tree, path: &str) -> Vec<String> {
        let id = tree.lookup(path, true).unwrap().unwrap();
        let Kind::Dir(children) = &tree.node(id).kind else {
            panic!("{path} is not a directory");
        };
        children
            .keys()
            .map(|k| String::from_utf8_lossy(k).into_owned())
            .collect()
    }

    #[test]
    fn a_layer_makes_files_with_the_owners_and_modes_it_says() {
        let mut tree = Tree::default();
        let layer = Layer::default()
            .dir("etc/", 0o755)
            .file("./etc/shadow", b"root:!::\n", 0o640, 0, 42)
            .file("usr/bin/tool", b"#!/bin/sh\n", 0o4755, 1000, 1001)
            .bytes();
        let stats = tree.apply_tar(&layer[..]).unwrap();
        assert_eq!(stats.entries, 3);
        let shadow = tree.lookup("etc/shadow", false).unwrap().unwrap();
        assert_eq!(
            tree.node(shadow).meta,
            Meta {
                mode: 0o640,
                uid: 0,
                gid: 42,
                mtime: 1_700_000_000
            }
        );
        let tool = tree.lookup("/usr/bin/tool", false).unwrap().unwrap();
        let meta = tree.node(tool).meta;
        assert_eq!((meta.mode, meta.uid, meta.gid), (0o4755, 1000, 1001));
        // Directories the layer did not list are made, as root's.
        let usr = tree.lookup("usr", false).unwrap().unwrap();
        assert_eq!(
            (tree.node(usr).meta.mode, tree.node(usr).meta.uid),
            (0o755, 0)
        );
        assert_eq!(tree.bytes(), 9 + 10);
    }

    #[test]
    fn a_later_layer_replaces_and_a_whiteout_deletes() {
        let mut tree = Tree::default();
        tree.apply_tar(
            &Layer::default()
                .file("a", b"one", 0o644, 0, 0)
                .file("b", b"two", 0o644, 0, 0)
                .dir("d", 0o755)
                .file("d/x", b"x", 0o644, 0, 0)
                .bytes()[..],
        )
        .unwrap();
        let stats = tree
            .apply_tar(
                &Layer::default()
                    .file("a", b"ONE!", 0o600, 0, 0)
                    .file(".wh.b", b"", 0o644, 0, 0)
                    .file("d/.wh.x", b"", 0o644, 0, 0)
                    .file(".wh.missing", b"", 0o644, 0, 0)
                    .bytes()[..],
            )
            .unwrap();
        assert_eq!(stats.whiteouts, 2);
        assert_eq!(contents(&tree, "a"), Some(&b"ONE!"[..]));
        assert_eq!(contents(&tree, "b"), None);
        assert!(names(&tree, "d").is_empty());
        assert_eq!(tree.bytes(), 4, "what was replaced and deleted is freed");
    }

    #[test]
    fn a_whiteout_of_a_directory_takes_its_contents_too() {
        let mut tree = Tree::default();
        tree.apply_tar(
            &Layer::default()
                .file("d/sub/x", b"x", 0o644, 0, 0)
                .file("keep", b"k", 0o644, 0, 0)
                .bytes()[..],
        )
        .unwrap();
        tree.apply_tar(&Layer::default().file(".wh.d", b"", 0o644, 0, 0).bytes()[..])
            .unwrap();
        assert_eq!(names(&tree, "."), ["keep"]);
        assert_eq!(tree.bytes(), 1);
    }

    #[test]
    fn an_opaque_directory_hides_lower_layers_but_not_its_own_files() {
        let mut tree = Tree::default();
        tree.apply_tar(
            &Layer::default()
                .file("d/old1", b"1", 0o644, 0, 0)
                .file("d/old2", b"2", 0o644, 0, 0)
                .file("other", b"o", 0o644, 0, 0)
                .bytes()[..],
        )
        .unwrap();
        // The marker comes after the layer's own file: order must not matter.
        let stats = tree
            .apply_tar(
                &Layer::default()
                    .file("d/new", b"n", 0o644, 0, 0)
                    .file("d/.wh..wh..opq", b"", 0o644, 0, 0)
                    .bytes()[..],
            )
            .unwrap();
        assert_eq!(stats.whiteouts, 2);
        assert_eq!(names(&tree, "d"), ["new"]);
        assert_eq!(names(&tree, "."), ["d", "other"]);
        // The marker is not a file.
        assert!(tree.lookup("d/.wh..wh..opq", false).unwrap().is_none());
    }

    #[test]
    fn an_opaque_marker_before_the_layers_own_files_keeps_them_too() {
        let mut tree = Tree::default();
        tree.apply_tar(&Layer::default().file("d/old", b"1", 0o644, 0, 0).bytes()[..])
            .unwrap();
        let stats = tree
            .apply_tar(
                &Layer::default()
                    .file("d/.wh..wh..opq", b"", 0o644, 0, 0)
                    .file("d/new", b"n", 0o644, 0, 0)
                    .bytes()[..],
            )
            .unwrap();
        assert_eq!(stats.whiteouts, 1);
        assert_eq!(names(&tree, "d"), ["new"]);
    }

    #[test]
    fn a_symlink_with_dots_used_as_a_directory_stays_inside_the_root() {
        let mut tree = Tree::default();
        tree.apply_tar(
            &Layer::default()
                .dir("a/b", 0o755)
                .dir("target", 0o755)
                .symlink("a/b/up", "../../../../target")
                .symlink("a/sideways", "../target")
                .bytes()[..],
        )
        .unwrap();
        // `..` past the root is the root, so both land in /target.
        tree.apply_tar(
            &Layer::default()
                .file("a/b/up/one", b"1", 0o644, 0, 0)
                .file("a/sideways/two", b"2", 0o644, 0, 0)
                .file("a/b/up/deeper/three", b"3", 0o644, 0, 0)
                .bytes()[..],
        )
        .unwrap();
        assert_eq!(names(&tree, "target"), ["deeper", "one", "two"]);
        assert_eq!(contents(&tree, "target/deeper/three"), Some(&b"3"[..]));
        // Nothing was made next to the links.
        assert_eq!(names(&tree, "a"), ["b", "sideways"]);
        assert_eq!(names(&tree, "a/b"), ["up"]);
    }

    #[test]
    fn a_whiteout_does_not_touch_a_file_of_its_own_layer() {
        let mut tree = Tree::default();
        tree.apply_tar(
            &Layer::default()
                .file("f", b"mine", 0o644, 0, 0)
                .file(".wh.f", b"", 0o644, 0, 0)
                .bytes()[..],
        )
        .unwrap();
        assert_eq!(contents(&tree, "f"), Some(&b"mine"[..]));
    }

    #[test]
    fn hard_links_share_a_node_and_survive_deleting_a_name() {
        let mut tree = Tree::default();
        tree.apply_tar(
            &Layer::default()
                .file("bin/busybox", b"ELF", 0o755, 0, 0)
                .hardlink("bin/ls", "bin/busybox")
                .hardlink("bin/cat", "./bin/busybox")
                .bytes()[..],
        )
        .unwrap();
        let busybox = tree.lookup("bin/busybox", false).unwrap().unwrap();
        assert_eq!(tree.lookup("bin/ls", false).unwrap(), Some(busybox));
        assert_eq!(tree.node(busybox).links, 3);
        tree.apply_tar(
            &Layer::default()
                .file("bin/.wh.busybox", b"", 0o644, 0, 0)
                .bytes()[..],
        )
        .unwrap();
        assert_eq!(contents(&tree, "bin/ls"), Some(&b"ELF"[..]));
        assert_eq!(
            tree.bytes(),
            3,
            "the contents are kept while a name remains"
        );
        // A later layer's link is to what the tree has by then.
        tree.apply_tar(&Layer::default().hardlink("bin/more", "bin/ls").bytes()[..])
            .unwrap();
        assert_eq!(contents(&tree, "bin/more"), Some(&b"ELF"[..]));
        // A link to nothing, or to a directory, is an error.
        for target in ["bin/nothing", "bin"] {
            let layer = Layer::default().hardlink("bin/bad", target).bytes();
            assert!(Tree::default().apply_tar(&layer[..]).is_err());
            assert!(tree.apply_tar(&layer[..]).is_err());
        }
    }

    #[test]
    fn symlinks_are_resolved_inside_the_tree_never_on_the_host() {
        let mut tree = Tree::default();
        tree.apply_tar(
            &Layer::default()
                .symlink("bin", "usr/bin")
                .symlink("lib", "/usr/lib")
                .symlink("escape", "../../../../etc")
                .file("usr/bin/sh", b"sh", 0o755, 0, 0)
                .dir("usr/lib", 0o755)
                .dir("etc", 0o755)
                .file("etc/passwd", b"root:x:0:0:::\n", 0o644, 0, 0)
                .bytes()[..],
        )
        .unwrap();
        // A later layer writes through the link: the file lands in usr/bin.
        tree.apply_tar(
            &Layer::default()
                .file("bin/tool", b"t", 0o755, 0, 0)
                .file("lib/libc.so", b"c", 0o644, 0, 0)
                .bytes()[..],
        )
        .unwrap();
        assert_eq!(contents(&tree, "usr/bin/tool"), Some(&b"t"[..]));
        assert_eq!(contents(&tree, "usr/lib/libc.so"), Some(&b"c"[..]));
        // `..` past the root stays at the root, like chroot.
        assert_eq!(
            contents(&tree, "escape/passwd"),
            Some(&b"root:x:0:0:::\n"[..])
        );
        // The link itself is still a link.
        let bin = tree.lookup("bin", false).unwrap().unwrap();
        assert_eq!(tree.node(bin).kind, Kind::Symlink(b"usr/bin".to_vec()));
        // A loop is an error, not a hang.
        let looped = Layer::default()
            .symlink("a", "b")
            .symlink("b", "a")
            .file("a/x", b"", 0o644, 0, 0)
            .bytes();
        assert!(Tree::default().apply_tar(&looped[..]).is_err());
        // So is writing under a link to nowhere.
        let dangling = Layer::default()
            .symlink("a", "nowhere")
            .file("a/x", b"", 0o644, 0, 0)
            .bytes();
        assert!(Tree::default().apply_tar(&dangling[..]).is_err());
    }

    #[test]
    fn paths_that_leave_the_root_are_refused() {
        // `tar::Builder` will not write these, so make the headers by hand.
        fn raw(path: &[u8]) -> Vec<u8> {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(1);
            h.set_mode(0o644);
            h.as_old_mut().name[..path.len()].copy_from_slice(path);
            h.set_cksum();
            let mut out = h.as_bytes().to_vec();
            out.extend_from_slice(&[b'x'; 1]);
            out.resize(1024, 0);
            out.extend_from_slice(&[0; 1024]);
            out
        }
        for (path, why) in [
            (&b"../escape"[..], "leave the root"),
            (b"a/../../escape", "leave the root"),
            (b"/etc/passwd", "absolute"),
            (b"a/b/..", "leave the root"),
        ] {
            let err = Tree::default().apply_tar(&raw(path)[..]).unwrap_err();
            assert!(matches!(err, Error::UnsafePath { .. }), "{err}");
            assert!(err.to_string().contains(why), "{err}");
        }
        // A hard link may not point out of the tree either.
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Link);
        h.set_size(0);
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        let mut layer = tar::Builder::new(Vec::new());
        layer.append_link(&mut h, "x", "../../etc/shadow").unwrap();
        let err = Tree::default()
            .apply_tar(&layer.into_inner().unwrap()[..])
            .unwrap_err();
        assert!(matches!(err, Error::UnsafePath { .. }), "{err}");
        // Nor can a file be put under another file.
        let under = Layer::default()
            .file("f", b"", 0o644, 0, 0)
            .file("f/g", b"", 0o644, 0, 0)
            .bytes();
        assert!(Tree::default().apply_tar(&under[..]).is_err());
    }

    #[test]
    fn devices_are_recorded_and_a_directory_over_a_file_replaces_it() {
        let mut tree = Tree::default();
        tree.apply_tar(
            &Layer::default()
                .device("dev/null", 1, 3)
                .file("x", b"file", 0o644, 0, 0)
                .bytes()[..],
        )
        .unwrap();
        let null = tree.lookup("dev/null", false).unwrap().unwrap();
        assert_eq!(
            tree.node(null).kind,
            Kind::Device {
                block: false,
                major: 1,
                minor: 3
            }
        );
        assert_eq!(tree.node(null).meta.gid, 5);
        tree.apply_tar(
            &Layer::default()
                .dir("x", 0o700)
                .file("x/y", b"y", 0o644, 0, 0)
                .bytes()[..],
        )
        .unwrap();
        assert!(tree.is_dir("x"));
        assert_eq!(tree.bytes(), 1);
        // A directory over a directory keeps its contents, with the new mode.
        tree.apply_tar(&Layer::default().dir("x", 0o750).bytes()[..])
            .unwrap();
        assert_eq!(contents(&tree, "x/y"), Some(&b"y"[..]));
        let x = tree.lookup("x", false).unwrap().unwrap();
        assert_eq!(tree.node(x).meta.mode, 0o750);
    }

    #[test]
    fn compressed_layers_are_recognised_and_the_size_is_limited() {
        use std::io::Write;
        let layer = Layer::default()
            .file("big", &[7u8; 1000], 0o644, 0, 0)
            .bytes();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&layer).unwrap();
        let gz = gz.finish().unwrap();
        let mut tree = Tree::default();
        tree.apply_layer(&gz[..]).unwrap();
        assert_eq!(contents(&tree, "big").map(<[u8]>::len), Some(1000));
        // Uncompressed works too, and a small limit stops a layer that inflates.
        Tree::default().apply_layer(&layer[..]).unwrap();
        let err = Tree::with_limit(500).apply_layer(&gz[..]).unwrap_err();
        assert!(err.to_string().contains("more than 500 bytes"), "{err}");
    }

    /// A path of `depth` directories named `d`.
    fn deep_path(depth: usize) -> String {
        vec!["d"; depth].join("/")
    }

    #[test]
    fn paths_names_and_targets_have_limits() {
        // Exactly the depth limit is fine; one more is not.
        let mut tree = Tree::default();
        tree.apply_tar(
            &Layer::default()
                .file(
                    &format!("{}/f", deep_path(MAX_DEPTH - 1)),
                    b"x",
                    0o644,
                    0,
                    0,
                )
                .bytes()[..],
        )
        .unwrap();
        let err = Tree::default()
            .apply_tar(
                &Layer::default()
                    .file(&format!("{}/f", deep_path(MAX_DEPTH)), b"x", 0o644, 0, 0)
                    .bytes()[..],
            )
            .unwrap_err();
        assert!(err.to_string().contains("deeper than 4096"), "{err}");
        // Names.
        let long = "n".repeat(MAX_NAME);
        Tree::default()
            .apply_tar(&Layer::default().file(&long, b"", 0o644, 0, 0).bytes()[..])
            .unwrap();
        let err = Tree::default()
            .apply_tar(
                &Layer::default()
                    .file(&format!("{long}n"), b"", 0o644, 0, 0)
                    .bytes()[..],
            )
            .unwrap_err();
        assert!(err.to_string().contains("longer than 255"), "{err}");
        // Symlink targets.
        Tree::default()
            .apply_tar(
                &Layer::default()
                    .symlink("l", &"t".repeat(MAX_TARGET))
                    .bytes()[..],
            )
            .unwrap();
        let err = Tree::default()
            .apply_tar(
                &Layer::default()
                    .symlink("l", &"t".repeat(MAX_TARGET + 1))
                    .bytes()[..],
            )
            .unwrap_err();
        assert!(err.to_string().contains("target longer than"), "{err}");
    }

    #[test]
    fn the_node_count_is_limited() {
        let mut layer = Layer::default();
        for i in 0..10 {
            layer = layer.file(&format!("f{i}"), b"", 0o644, 0, 0);
        }
        let err = Tree::with_limits(1 << 20, 8)
            .apply_tar(&layer.bytes()[..])
            .unwrap_err();
        assert!(err.to_string().contains("more than 8 files"), "{err}");
        // The directories an entry would make count too.
        let err = Tree::with_limits(1 << 20, 4)
            .apply_tar(&Layer::default().file("a/b/c/d/e", b"", 0o644, 0, 0).bytes()[..])
            .unwrap_err();
        assert!(err.to_string().contains("more than 4 files"), "{err}");
    }

    #[test]
    fn a_deep_tree_is_made_walked_and_released_without_recursion_or_quadratics() {
        let path = deep_path(MAX_DEPTH - 1);
        let mut tree = Tree::default();
        let started = std::time::Instant::now();
        // Every one of these walks the whole path.
        let mut layer = Layer::default();
        for i in 0..8 {
            layer = layer.file(&format!("{path}/f{i}"), b"x", 0o644, 0, 0);
        }
        tree.apply_tar(&layer.bytes()[..]).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert_eq!(tree.bytes(), 8);
        // Deleting the top frees the lot.
        let stats = tree
            .apply_tar(&Layer::default().file(".wh.d", b"", 0o644, 0, 0).bytes()[..])
            .unwrap();
        assert_eq!(stats.whiteouts, (MAX_DEPTH - 1 + 8) as u64);
        assert_eq!(tree.bytes(), 0);
    }
}
