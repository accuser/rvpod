//! Resolving a reference to one platform's manifest, and fetching what it
//! names into the cache.
//!
//! The registry is behind the [`Source`] trait, so this logic (index
//! handling, platform selection, digest checks, the offline cache) is
//! tested against synthetic registries with no network.

use std::io::Read;

use crate::cache::BlobCache;
use crate::error::{Error, Result};
use crate::manifest::{Descriptor, Document, ImageConfig, Manifest};
use crate::reference::{Digest, Platform, Reference};

/// The most a manifest or an index may be. Real ones are a few kilobytes.
pub const MANIFEST_LIMIT: u64 = 4 << 20;
/// The most an image configuration may be.
pub const CONFIG_LIMIT: u64 = 8 << 20;

/// A manifest as the registry sent it.
#[derive(Clone, Debug)]
pub struct RawManifest {
    pub body: Vec<u8>,
    /// The response's `Content-Type`.
    pub content_type: Option<String>,
}

/// Where manifests and blobs come from: a registry, or a stand-in for one.
pub trait Source {
    /// The manifest or index at `reference` (a tag or a digest) in the
    /// repository of `image`. Implementations stop reading at
    /// [`MANIFEST_LIMIT`] bytes.
    fn manifest(&self, image: &Reference, reference: &str) -> Result<RawManifest>;

    /// A reader over the blob `digest` in the repository of `image`. The
    /// bytes are not trusted: the caller hashes them.
    fn blob(&self, image: &Reference, digest: &Digest) -> Result<Box<dyn Read>>;
}

/// A layer of the image, bottom first in [`Resolved::layers`].
#[derive(Clone, Debug)]
pub struct Layer {
    pub digest: Digest,
    pub media_type: String,
    pub size: u64,
}

/// A reference resolved to one platform's manifest.
#[derive(Clone, Debug)]
pub struct Resolved {
    /// The digest of what the reference named: an image index, or the
    /// manifest itself for a single-platform image.
    pub top: Digest,
    /// The digest of the platform's manifest. This pins the image: a build
    /// from the same manifest digest has the same layers.
    pub manifest: Digest,
    pub config: Descriptor,
    pub layers: Vec<Layer>,
}

/// Fetches a manifest (or index), checks it against `expected` if given,
/// and keeps it in the cache under its digest. A tag cannot be checked, but
/// the digest the bytes hash to is the one reported, and the one the next
/// fetch is checked against.
fn fetch_document(
    source: &dyn Source,
    cache: &BlobCache,
    image: &Reference,
    name: &str,
    expected: Option<&Digest>,
) -> Result<(Digest, Document)> {
    if let Some(digest) = expected
        && let Some(file) = cache.open(digest)?
    {
        let mut body = Vec::new();
        file.take(MANIFEST_LIMIT)
            .read_to_end(&mut body)
            .map_err(|e| Error::io(format!("cached manifest {digest}"), e))?;
        return Ok((digest.clone(), Document::parse(&body, None)?));
    }
    let raw = source.manifest(image, name)?;
    let actual = Digest::of(&raw.body);
    if let Some(digest) = expected
        && *digest != actual
    {
        return Err(Error::Digest {
            what: format!("manifest {name}"),
            expected: digest.to_string(),
            actual: actual.to_string(),
        });
    }
    let document = Document::parse(&raw.body, raw.content_type.as_deref())?;
    cache.store(
        &actual,
        &format!("manifest {name}"),
        MANIFEST_LIMIT,
        &mut &raw.body[..],
    )?;
    Ok((actual, document))
}

/// Resolves `image` to the manifest for `platform`: fetches the tag or
/// digest it names and, if that is an index or manifest list, the entry for
/// the platform. Needs the registry for a tag, but not for a reference that
/// pins a digest whose manifests are already in the cache.
pub fn resolve(
    source: &dyn Source,
    cache: &BlobCache,
    image: &Reference,
    platform: &Platform,
) -> Result<Resolved> {
    let (top, document) = fetch_document(
        source,
        cache,
        image,
        &image.manifest_reference(),
        image.digest.as_ref(),
    )?;
    let (manifest_digest, manifest): (Digest, Manifest) = match document {
        Document::Manifest(manifest) => (top.clone(), manifest),
        Document::Index(index) => {
            let entry = index.select(platform)?;
            let digest = Digest::parse(&entry.digest)?;
            match fetch_document(source, cache, image, &digest.to_string(), Some(&digest))? {
                (digest, Document::Manifest(manifest)) => (digest, manifest),
                (_, Document::Index(_)) => {
                    return Err(Error::Registry(
                        "an image index entry is another index".to_owned(),
                    ));
                }
            }
        }
    };
    let layers = manifest
        .layers
        .iter()
        .map(|l| {
            Ok(Layer {
                digest: Digest::parse(&l.digest)?,
                media_type: l.media_type.clone(),
                size: l.size,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Resolved {
        top,
        manifest: manifest_digest,
        config: manifest.config,
        layers,
    })
}

/// Makes sure the blob `digest` is in the cache, downloading it if need be.
/// `what` names it in messages. Returns whether it was downloaded.
fn ensure_blob(
    source: &dyn Source,
    cache: &BlobCache,
    image: &Reference,
    digest: &Digest,
    size: u64,
    what: &str,
) -> Result<bool> {
    if cache.open(digest)?.is_some() {
        return Ok(false);
    }
    let mut reader = source.blob(image, digest)?;
    cache.store(digest, what, size, &mut reader)?;
    Ok(true)
}

/// How much may be downloaded: the sizes are what the manifest declares, and
/// each blob's stream is cut off at its declared size, so these bound the
/// bytes written to the cache as well as asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// The most one compressed layer may be, in bytes.
    pub layer: u64,
    /// The most the layers and configuration may be together, in bytes.
    pub image: u64,
}

impl Default for Caps {
    /// 2 GiB a layer and 4 GiB an image.
    fn default() -> Self {
        Self {
            layer: 2 << 30,
            image: 4 << 30,
        }
    }
}

impl Caps {
    /// Refuses `resolved` if what it declares is over a cap, before any layer
    /// is downloaded.
    fn check(&self, resolved: &Resolved) -> Result<()> {
        let mut total = resolved.config.size;
        for (i, layer) in resolved.layers.iter().enumerate() {
            if layer.size > self.layer {
                return Err(Error::Registry(format!(
                    "layer {} ({}) is {} bytes compressed, over the limit of {} (raise it with --max-layer-mib)",
                    i + 1,
                    layer.digest,
                    layer.size,
                    self.layer
                )));
            }
            total = total.saturating_add(layer.size);
        }
        if total > self.image {
            return Err(Error::Registry(format!(
                "the image is {total} bytes compressed, over the limit of {} (raise it with --max-image-mib)",
                self.image
            )));
        }
        Ok(())
    }
}

/// Everything an image is built from, in the cache and in memory.
#[derive(Clone, Debug)]
pub struct Pulled {
    pub resolved: Resolved,
    pub config: ImageConfig,
}

/// Fetches the config and every layer of `resolved` into the cache (the
/// ones already there are not fetched again), each checked against its
/// digest, and returns the parsed config. Nothing is fetched if the manifest
/// declares more than `caps` allow. `log` hears what is going on.
pub fn fetch(
    source: &dyn Source,
    cache: &BlobCache,
    image: &Reference,
    platform: &Platform,
    resolved: Resolved,
    caps: Caps,
    log: &mut dyn FnMut(String),
) -> Result<Pulled> {
    caps.check(&resolved)?;
    let config_digest = Digest::parse(&resolved.config.digest)?;
    let config_size = resolved.config.size.min(CONFIG_LIMIT);
    ensure_blob(
        source,
        cache,
        image,
        &config_digest,
        config_size,
        "the image configuration",
    )?;
    let file = cache
        .open(&config_digest)?
        .ok_or_else(|| Error::Registry("the cache lost the image configuration".to_owned()))?;
    let mut body = Vec::new();
    file.take(CONFIG_LIMIT)
        .read_to_end(&mut body)
        .map_err(|e| Error::io("the image configuration", e))?;
    let config = ImageConfig::parse(&body)?;
    config.check_platform(platform)?;

    let count = resolved.layers.len();
    for (i, layer) in resolved.layers.iter().enumerate() {
        let what = format!("layer {} of {count} ({})", i + 1, layer.digest);
        if ensure_blob(source, cache, image, &layer.digest, layer.size, &what)? {
            log(format!("fetched {what}, {} bytes", layer.size));
        } else {
            log(format!("{what} is in the cache"));
        }
    }
    Ok(Pulled { resolved, config })
}

#[cfg(all(test, not(target_os = "wasi")))]
pub(crate) mod fake {
    //! A registry in a `HashMap`, for tests here and in the builder's.

    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;

    #[derive(Default)]
    pub struct FakeRegistry {
        pub manifests: HashMap<String, RawManifest>,
        pub blobs: HashMap<String, Vec<u8>>,
        /// Requests made, for checking what an offline build did not ask for.
        pub requests: RefCell<Vec<String>>,
    }

    impl FakeRegistry {
        /// Adds a blob and returns its digest.
        pub fn add_blob(&mut self, bytes: Vec<u8>) -> Digest {
            let digest = Digest::of(&bytes);
            self.blobs.insert(digest.to_string(), bytes);
            digest
        }

        /// Adds a manifest under its digest and a tag.
        pub fn add_manifest(
            &mut self,
            tag: Option<&str>,
            body: String,
            content_type: &str,
        ) -> Digest {
            let digest = Digest::of(body.as_bytes());
            let raw = RawManifest {
                body: body.into_bytes(),
                content_type: Some(content_type.to_owned()),
            };
            self.manifests.insert(digest.to_string(), raw.clone());
            if let Some(tag) = tag {
                self.manifests.insert(tag.to_owned(), raw);
            }
            digest
        }
    }

    impl Source for FakeRegistry {
        fn manifest(&self, _: &Reference, reference: &str) -> Result<RawManifest> {
            self.requests
                .borrow_mut()
                .push(format!("manifest {reference}"));
            self.manifests
                .get(reference)
                .cloned()
                .ok_or_else(|| Error::Http(format!("no manifest {reference}")))
        }

        fn blob(&self, _: &Reference, digest: &Digest) -> Result<Box<dyn Read>> {
            self.requests.borrow_mut().push(format!("blob {digest}"));
            let bytes = self
                .blobs
                .get(&digest.to_string())
                .cloned()
                .ok_or_else(|| Error::Http(format!("no blob {digest}")))?;
            Ok(Box::new(std::io::Cursor::new(bytes)))
        }
    }
}

// Native only, like the cache tests: they need a temporary directory.
#[cfg(all(test, not(target_os = "wasi")))]
mod tests {
    use super::fake::FakeRegistry;
    use super::*;
    use std::fs;

    /// A registry with an index of two platforms; returns it with the
    /// riscv64 manifest's digest and the layer's.
    fn registry() -> (FakeRegistry, Digest, Digest) {
        let mut reg = FakeRegistry::default();
        let layer = reg.add_blob(b"pretend this is a layer".to_vec());
        let config = reg.add_blob(
            br#"{"architecture":"riscv64","os":"linux","config":{"Cmd":["sh"]}}"#.to_vec(),
        );
        let amd_config = reg.add_blob(br#"{"architecture":"amd64","os":"linux"}"#.to_vec());
        let manifest = |config: &Digest| {
            format!(
                r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json",
                 "config":{{"mediaType":"c","digest":"{config}","size":{}}},
                 "layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip",
                             "digest":"{layer}","size":{}}}]}}"#,
                reg.blobs[&config.to_string()].len(),
                reg.blobs[&layer.to_string()].len()
            )
        };
        let riscv = manifest(&config);
        let amd = manifest(&amd_config);
        let riscv = reg.add_manifest(None, riscv, crate::manifest::OCI_MANIFEST);
        let amd = reg.add_manifest(None, amd, crate::manifest::OCI_MANIFEST);
        let index = format!(
            r#"{{"schemaVersion":2,"manifests":[
              {{"mediaType":"m","digest":"{amd}","size":1,"platform":{{"architecture":"amd64","os":"linux"}}}},
              {{"mediaType":"m","digest":"{riscv}","size":1,"platform":{{"architecture":"riscv64","os":"linux"}}}}]}}"#
        );
        reg.add_manifest(Some("latest"), index, crate::manifest::OCI_INDEX);
        (reg, riscv, layer)
    }

    fn scratch(name: &str) -> BlobCache {
        let dir =
            std::env::temp_dir().join(format!("rvpod-oci-pull-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        BlobCache::new(dir)
    }

    #[test]
    fn resolves_a_tag_through_the_index_and_fetches_into_the_cache() {
        let (reg, riscv, layer) = registry();
        let cache = scratch("fetch");
        let image = Reference::parse("example.com/app").unwrap();
        let platform = Platform::linux_riscv64();

        let resolved = resolve(&reg, &cache, &image, &platform).unwrap();
        assert_eq!(resolved.manifest, riscv);
        assert_ne!(
            resolved.top, riscv,
            "the index's digest is not the manifest's"
        );
        assert_eq!(resolved.layers[0].digest, layer);

        let mut log = Vec::new();
        let pulled = fetch(
            &reg,
            &cache,
            &image,
            &platform,
            resolved,
            Caps::default(),
            &mut |m| {
                log.push(m);
            },
        )
        .unwrap();
        assert_eq!(
            pulled.config.config.cmd.as_deref(),
            Some(&["sh".to_owned()][..])
        );
        assert!(log[0].contains("fetched layer 1 of 1"), "{log:?}");
        assert!(cache.open(&layer).unwrap().is_some());
    }

    #[test]
    fn a_second_pull_by_digest_asks_the_registry_for_nothing() {
        let (reg, riscv, layer) = registry();
        let cache = scratch("offline");
        let tagged = Reference::parse("example.com/app").unwrap();
        let platform = Platform::linux_riscv64();
        let resolved = resolve(&reg, &cache, &tagged, &platform).unwrap();
        fetch(
            &reg,
            &cache,
            &tagged,
            &platform,
            resolved.clone(),
            Caps::default(),
            &mut |_| {},
        )
        .unwrap();

        let offline = FakeRegistry::default();
        let pinned = Reference::parse(&format!("example.com/app@{}", resolved.top)).unwrap();
        let again = resolve(&offline, &cache, &pinned, &platform).unwrap();
        assert_eq!(again.manifest, riscv);
        let mut log = Vec::new();
        fetch(
            &offline,
            &cache,
            &pinned,
            &platform,
            again,
            Caps::default(),
            &mut |m| log.push(m),
        )
        .unwrap();
        assert!(
            offline.requests.borrow().is_empty(),
            "{:?}",
            offline.requests
        );
        assert!(log[0].contains("is in the cache"), "{log:?}");
        assert!(cache.open(&layer).unwrap().is_some());
    }

    #[test]
    fn a_layer_that_does_not_match_its_digest_is_refused() {
        let (mut reg, _, layer) = registry();
        reg.blobs
            .insert(layer.to_string(), b"pretend this is a LAYER".to_vec());
        let cache = scratch("tampered");
        let image = Reference::parse("example.com/app").unwrap();
        let platform = Platform::linux_riscv64();
        let resolved = resolve(&reg, &cache, &image, &platform).unwrap();
        let err = fetch(
            &reg,
            &cache,
            &image,
            &platform,
            resolved,
            Caps::default(),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, Error::Digest { .. }), "{err}");
        assert!(
            cache.open(&layer).unwrap().is_none(),
            "nothing unverified is cached"
        );
    }

    #[test]
    fn a_manifest_that_is_not_the_digest_asked_for_is_refused() {
        let (mut reg, riscv, _) = registry();
        let other = reg.manifests[&riscv.to_string()].clone();
        let mut body = other.body.clone();
        body.push(b' ');
        reg.manifests
            .insert(riscv.to_string(), RawManifest { body, ..other });
        let cache = scratch("manifest");
        let image = Reference::parse("example.com/app").unwrap();
        let err = resolve(&reg, &cache, &image, &Platform::linux_riscv64()).unwrap_err();
        assert!(matches!(err, Error::Digest { .. }), "{err}");
    }

    #[test]
    fn an_index_without_riscv64_says_what_it_has() {
        let (reg, _, _) = registry();
        let cache = scratch("platform");
        let image = Reference::parse("example.com/app").unwrap();
        let err = resolve(
            &reg,
            &cache,
            &image,
            &Platform::parse("linux/s390x").unwrap(),
        )
        .unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("no linux/s390x manifest") && text.contains("linux/amd64"),
            "{text}"
        );
    }

    #[test]
    fn a_manifest_over_the_caps_is_refused_before_anything_is_downloaded() {
        let (reg, _, layer) = registry();
        let image = Reference::parse("example.com/app").unwrap();
        let platform = Platform::linux_riscv64();
        let cache = scratch("caps");
        let resolved = resolve(&reg, &cache, &image, &platform).unwrap();
        let size = resolved.layers[0].size;
        let blob_requests = || {
            reg.requests
                .borrow()
                .iter()
                .filter(|r| r.contains("blob"))
                .count()
        };
        let before = blob_requests();
        let tight_layer = Caps {
            layer: size - 1,
            image: u64::MAX,
        };
        let err = fetch(
            &reg,
            &cache,
            &image,
            &platform,
            resolved.clone(),
            tight_layer,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("--max-layer-mib"), "{err}");
        let tight_image = Caps {
            layer: u64::MAX,
            image: size,
        };
        let err = fetch(
            &reg,
            &cache,
            &image,
            &platform,
            resolved.clone(),
            tight_image,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("--max-image-mib"), "{err}");
        assert_eq!(blob_requests(), before, "nothing was asked for");
        assert!(cache.open(&layer).unwrap().is_none());
        // Exactly at the caps is fine.
        let exact = Caps {
            layer: size,
            image: size + resolved.config.size,
        };
        fetch(
            &reg,
            &cache,
            &image,
            &platform,
            resolved,
            exact,
            &mut |_| {},
        )
        .unwrap();
    }

    #[test]
    fn a_blob_longer_than_declared_is_cut_off_and_not_cached() {
        let (mut reg, _, layer) = registry();
        let mut longer = reg.blobs[&layer.to_string()].clone();
        longer.extend(std::iter::repeat_n(0u8, 1 << 20));
        reg.blobs.insert(layer.to_string(), longer);
        let cache = scratch("longer");
        let image = Reference::parse("example.com/app").unwrap();
        let platform = Platform::linux_riscv64();
        let resolved = resolve(&reg, &cache, &image, &platform).unwrap();
        let err = fetch(
            &reg,
            &cache,
            &image,
            &platform,
            resolved,
            Caps::default(),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err}");
        let dir = cache.path(&layer).parent().unwrap().to_owned();
        assert!(
            !fs::read_dir(dir).unwrap().any(|e| {
                e.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(&layer.hex()[..16])
            }),
            "no partial file is left"
        );
    }
}
