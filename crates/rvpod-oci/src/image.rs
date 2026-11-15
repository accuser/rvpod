//! The whole pipeline, from a reference to a disk: resolve, fetch, unpack,
//! configure, make the disk.

use std::path::Path;

use crate::cache::BlobCache;
use crate::disk::{self, Options as DiskOptions};
use crate::error::{Error, Result};
use crate::pull::{self, Caps, Resolved, Source};
use crate::reference::{Platform, Reference};
use crate::runtime::{self, Limits};
use crate::tree::Tree;

/// What a build is asked for.
#[derive(Clone, Debug)]
pub struct Options {
    pub platform: Platform,
    /// The disk's size in MiB, or `None` to work it out.
    pub size_mib: Option<u64>,
    pub limits: Limits,
    /// How much may be downloaded.
    pub caps: Caps,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            platform: Platform::linux_riscv64(),
            size_mib: None,
            limits: Limits::default(),
            caps: Caps::default(),
        }
    }
}

/// What a build made.
#[derive(Clone, Debug)]
pub struct Built {
    pub resolved: Resolved,
    pub report: disk::Report,
    /// The `config.json` that is on the disk.
    pub config_json: String,
}

/// Resolves `image` to its manifest for `platform`, fetching only manifests.
pub fn resolve(
    source: &dyn Source,
    cache: &BlobCache,
    image: &Reference,
    platform: &Platform,
) -> Result<Resolved> {
    pull::resolve(source, cache, image, platform)
}

/// Everything about an image that is known before its disk is made: the
/// unpacked tree and the `config.json` for it. Between [`prepare`] and
/// [`write`] the tree may still be added to (see [`crate::precompile`]).
#[derive(Debug)]
pub struct Prepared {
    pub resolved: Resolved,
    /// The root filesystem, with every layer applied.
    pub tree: Tree,
    /// The `config.json` that will be on the disk.
    pub config_json: String,
}

/// Resolves, fetches and unpacks `image`, and writes its `config.json`. Every
/// blob is checked against its digest before it is used. `log` hears each
/// step.
pub fn prepare(
    source: &dyn Source,
    cache: &BlobCache,
    image: &Reference,
    options: &Options,
    log: &mut dyn FnMut(String),
) -> Result<Prepared> {
    let resolved = resolve(source, cache, image, &options.platform)?;
    log(format!("resolved {image} for {}", options.platform));
    if resolved.top != resolved.manifest {
        log(format!("index digest {}", resolved.top));
    }
    log(format!("manifest digest {}", resolved.manifest));
    let pulled = pull::fetch(
        source,
        cache,
        image,
        &options.platform,
        resolved,
        options.caps,
        log,
    )?;

    let mut tree = Tree::default();
    for (i, layer) in pulled.resolved.layers.iter().enumerate() {
        // `open` hashes the blob before it hands it over.
        let blob = cache.open(&layer.digest)?.ok_or_else(|| {
            Error::Registry(format!("layer {} is not in the cache", layer.digest))
        })?;
        let stats = tree.apply_layer(blob)?;
        log(format!(
            "applied layer {} of {}: {} entries, {} removed by whiteouts; {} bytes of files so far",
            i + 1,
            pulled.resolved.layers.len(),
            stats.entries,
            stats.whiteouts,
            tree.bytes()
        ));
    }

    // The container's working directory must exist for crun to enter it.
    let workdir = runtime::working_dir(&pulled.config);
    if !tree.is_dir(&workdir) {
        tree.make_dir_all(&workdir)?;
    }
    let hostname = image.hostname();
    let config = runtime::config_json(&pulled.config, &tree, &hostname, &options.limits)?;
    let mut config_json = serde_json::to_string_pretty(&config)
        .map_err(|e| Error::Config(format!("cannot write config.json: {e}")))?;
    config_json.push('\n');
    Ok(Prepared {
        resolved: pulled.resolved,
        tree,
        config_json,
    })
}

/// Writes the disk for a [`Prepared`] image at `out`.
pub fn write(
    prepared: &Prepared,
    out: &Path,
    options: &Options,
    log: &mut dyn FnMut(String),
) -> Result<disk::Report> {
    let report = disk::build(
        &prepared.tree,
        prepared.config_json.as_bytes(),
        out,
        &DiskOptions {
            size_mib: options.size_mib,
            label: "rvpod-image".to_owned(),
            identity: prepared.resolved.manifest.clone(),
        },
    )?;
    log(format!(
        "wrote {}: {} MiB, {} inodes{}",
        out.display(),
        report.size_mib,
        report.inodes,
        if report.devices_skipped > 0 {
            format!(", {} device nodes left out", report.devices_skipped)
        } else {
            String::new()
        }
    ));
    Ok(report)
}

/// Builds the disk for `image` at `out`: [`prepare`], then [`write`].
pub fn build(
    source: &dyn Source,
    cache: &BlobCache,
    image: &Reference,
    out: &Path,
    options: &Options,
    log: &mut dyn FnMut(String),
) -> Result<Built> {
    let prepared = prepare(source, cache, image, options, log)?;
    let report = write(&prepared, out, options, log)?;
    Ok(Built {
        resolved: prepared.resolved,
        report,
        config_json: prepared.config_json,
    })
}

// Needs a temporary directory, which a WASI sandbox has not; and this module
// is native only anyway.
#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::process::Command;

    use super::*;
    use crate::pull::fake::FakeRegistry;

    /// A gzipped layer of `(path, contents)` files, and `(path, target)`
    /// symlinks.
    fn layer(files: &[(&str, &str)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_uid(0);
            h.set_gid(0);
            h.set_mtime(0);
            tar.append_data(&mut h, path, data.as_bytes()).unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar.into_inner().unwrap()).unwrap();
        gz.finish().unwrap()
    }

    /// A whole image in a fake registry, as a tag in an index of two
    /// platforms: whiteouts in its second layer, a user and a command.
    fn registry() -> FakeRegistry {
        let mut reg = FakeRegistry::default();
        let base = reg.add_blob(layer(&[
            (
                "etc/passwd",
                "root:x:0:0:root:/root:/bin/sh\napp:x:1000:1000::/home/app:/bin/sh\n",
            ),
            ("etc/group", "root:x:0:\napp:x:1000:\n"),
            ("srv/old", "old"),
            ("srv/gone/x", "x"),
        ]));
        let top = reg.add_blob(layer(&[
            ("srv/.wh.old", ""),
            ("srv/.wh.gone", ""),
            ("srv/new", "new"),
        ]));
        let config = reg.add_blob(
            br#"{"architecture":"riscv64","os":"linux",
                 "config":{"User":"app","Entrypoint":["/srv/new"],"Cmd":["--serve"],
                           "WorkingDir":"/srv/work","Env":["A=1"]}}"#
                .to_vec(),
        );
        let size = |d: &crate::reference::Digest| reg.blobs[&d.to_string()].len();
        let manifest = format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json",
              "config":{{"mediaType":"c","digest":"{config}","size":{}}},
              "layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{base}","size":{}}},
                        {{"mediaType":"application/vnd.docker.image.rootfs.diff.tar.gzip","digest":"{top}","size":{}}}]}}"#,
            size(&config),
            size(&base),
            size(&top)
        );
        let riscv = reg.add_manifest(None, manifest, crate::manifest::OCI_MANIFEST);
        let index = format!(
            r#"{{"schemaVersion":2,"manifests":[{{"mediaType":"m","digest":"{riscv}","size":1,
                "platform":{{"architecture":"riscv64","os":"linux"}}}}]}}"#
        );
        reg.add_manifest(Some("1.0"), index, crate::manifest::OCI_INDEX);
        reg
    }

    fn debugfs(image: &std::path::Path, command: &str) -> String {
        let tool = if std::path::Path::new("/usr/sbin/debugfs").exists() {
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

    /// The pipeline from a reference to a disk, against a registry in memory:
    /// layers applied in order with their whiteouts, the working directory
    /// made, and a `config.json` for the image's user and command, all read
    /// back from the finished disk. Needs mke2fs, debugfs and root or
    /// fakeroot, and says so and passes without them.
    #[test]
    fn builds_a_disk_from_a_registry() {
        if disk::needs_fakeroot()
            || Command::new("debugfs").arg("-V").output().is_err()
                && !std::path::Path::new("/usr/sbin/debugfs").exists()
        {
            eprintln!(
                "skipping: needs e2fsprogs, and root or fakeroot (run: fakeroot -- cargo test -p rvpod-oci image)"
            );
            return;
        }
        let dir = std::env::temp_dir().join(format!("rvpod-oci-image-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("my-app.ext4");
        let reg = registry();
        let image = Reference::parse("registry.example/team/my_app:1.0").unwrap();
        let mut log = Vec::new();
        let built = build(
            &reg,
            &BlobCache::new(dir.join("cache")),
            &image,
            &out,
            &Options::default(),
            &mut |m| log.push(m),
        )
        .unwrap();
        assert!(
            log.iter().any(|l| l.starts_with("manifest digest sha256:")),
            "{log:?}"
        );
        assert!(
            log.iter().any(|l| l.contains("applied layer 2 of 2")),
            "{log:?}"
        );

        let ls = debugfs(&out, "ls -l /rootfs/srv");
        assert!(ls.contains("new") && ls.contains("work"), "{ls}");
        assert!(!ls.contains("old") && !ls.contains("gone"), "{ls}");
        let config: serde_json::Value =
            serde_json::from_str(&debugfs(&out, "cat /config.json")).unwrap();
        assert_eq!(
            config["process"]["args"],
            serde_json::json!(["/srv/new", "--serve"])
        );
        assert_eq!(
            config["process"]["user"],
            serde_json::json!({"uid": 1000, "gid": 1000})
        );
        assert_eq!(config["process"]["cwd"], "/srv/work");
        assert_eq!(config["hostname"], "my-app");
        assert_eq!(
            serde_json::to_string_pretty(&config).unwrap() + "\n",
            built.config_json
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
