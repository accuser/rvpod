//! The registry's documents: image indexes (OCI) and manifest lists
//! (Docker), manifests, and the image configuration.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::reference::{Digest, Platform};

pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const DOCKER_MANIFEST_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";

/// The `Accept` header of a manifest request: every kind this crate can use.
pub const ACCEPT_MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, \
     application/vnd.docker.distribution.manifest.list.v2+json, \
     application/vnd.oci.image.manifest.v1+json, \
     application/vnd.docker.distribution.manifest.v2+json";

/// A reference from one document to a blob or another document.
#[derive(Clone, Debug, Deserialize)]
pub struct Descriptor {
    #[serde(rename = "mediaType", default)]
    pub media_type: String,
    pub digest: String,
    pub size: u64,
    /// Only in an index's entries.
    pub platform: Option<PlatformEntry>,
}

/// The `platform` of an index entry.
#[derive(Clone, Debug, Deserialize)]
pub struct PlatformEntry {
    pub architecture: String,
    pub os: String,
    pub variant: Option<String>,
}

impl PlatformEntry {
    fn describe(&self) -> String {
        match &self.variant {
            Some(v) => format!("{}/{}/{v}", self.os, self.architecture),
            None => format!("{}/{}", self.os, self.architecture),
        }
    }

    /// An attestation or other non-image entry, which images' indexes carry
    /// beside the real manifests with the platform `unknown/unknown`.
    fn is_placeholder(&self) -> bool {
        self.os == "unknown" || self.architecture == "unknown"
    }
}

/// An image manifest: the config blob and the layers, bottom first.
#[derive(Clone, Debug, Deserialize)]
pub struct Manifest {
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
}

/// An image index or manifest list.
#[derive(Clone, Debug, Deserialize)]
pub struct Index {
    pub manifests: Vec<Descriptor>,
}

/// What a registry sent for a manifest request.
#[derive(Clone, Debug)]
pub enum Document {
    Index(Index),
    Manifest(Manifest),
}

impl Document {
    /// Reads a manifest or an index. The body says which it is (`mediaType`,
    /// or failing that its fields); the `Content-Type` is only a second
    /// opinion for registries that leave `mediaType` out. Docker's old
    /// schema 1 manifests are refused with a message saying so.
    pub fn parse(body: &[u8], content_type: Option<&str>) -> Result<Self> {
        #[derive(Deserialize)]
        struct Probe {
            #[serde(rename = "schemaVersion")]
            schema_version: Option<u32>,
            #[serde(rename = "mediaType")]
            media_type: Option<String>,
            manifests: Option<serde_json::Value>,
            layers: Option<serde_json::Value>,
        }
        let bad = |e: serde_json::Error| Error::Registry(format!("manifest is not valid: {e}"));
        let probe: Probe = serde_json::from_slice(body).map_err(bad)?;
        if probe.schema_version == Some(1) {
            return Err(Error::Registry(
                "the image has a Docker schema 1 manifest, which is not supported".to_owned(),
            ));
        }
        let media_type = probe
            .media_type
            .as_deref()
            .or(content_type)
            .map(|t| t.split(';').next().unwrap_or(t).trim().to_owned());
        let is_index = match media_type.as_deref() {
            Some(OCI_INDEX | DOCKER_MANIFEST_LIST) => true,
            Some(OCI_MANIFEST | DOCKER_MANIFEST) => false,
            _ => probe.manifests.is_some() && probe.layers.is_none(),
        };
        if is_index {
            serde_json::from_slice(body).map(Self::Index).map_err(bad)
        } else {
            serde_json::from_slice(body)
                .map(Self::Manifest)
                .map_err(bad)
        }
    }
}

impl Index {
    /// The entry for `wanted`. Entries for other platforms, and the
    /// `unknown/unknown` ones that attestations use, are passed over; if none
    /// matches, the error lists the platforms the index does have.
    pub fn select(&self, wanted: &Platform) -> Result<&Descriptor> {
        let mut available = Vec::new();
        for entry in &self.manifests {
            let Some(platform) = &entry.platform else {
                continue;
            };
            if platform.is_placeholder() {
                continue;
            }
            if platform.os == wanted.os
                && platform.architecture == wanted.architecture
                && (wanted.variant.is_none() || platform.variant == wanted.variant)
            {
                return Ok(entry);
            }
            let name = platform.describe();
            if !available.contains(&name) {
                available.push(name);
            }
        }
        Err(Error::NoPlatform {
            wanted: wanted.to_string(),
            available,
        })
    }
}

/// The parts of an image configuration blob that a bundle is made from.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ImageConfig {
    #[serde(default)]
    pub architecture: String,
    #[serde(default)]
    pub os: String,
    /// The `config` object: what to run, and how.
    #[serde(default)]
    pub config: RunConfig,
}

/// `config` in the image configuration. Fields may be `null` in the wild,
/// so each is optional.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct RunConfig {
    pub user: Option<String>,
    pub env: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub working_dir: Option<String>,
    /// Kept for the log; nothing in the guest listens yet.
    pub exposed_ports: Option<BTreeMap<String, serde_json::Value>>,
}

impl ImageConfig {
    pub fn parse(body: &[u8]) -> Result<Self> {
        serde_json::from_slice(body)
            .map_err(|e| Error::Registry(format!("image configuration is not valid: {e}")))
    }

    /// The config's own digest-checked identity does not carry its
    /// platform's variant, so this compares the operating system and
    /// architecture only.
    pub fn check_platform(&self, wanted: &Platform) -> Result<()> {
        if self.os == wanted.os && self.architecture == wanted.architecture {
            Ok(())
        } else {
            Err(Error::NoPlatform {
                wanted: wanted.to_string(),
                available: vec![format!("{}/{}", self.os, self.architecture)],
            })
        }
    }
}

/// Parses a descriptor's digest.
pub fn descriptor_digest(descriptor: &Descriptor) -> Result<Digest> {
    Digest::parse(&descriptor.digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = r#"{
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [
            {"mediaType": "application/vnd.oci.image.manifest.v1+json", "size": 1,
             "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
             "platform": {"architecture": "amd64", "os": "linux"}},
            {"mediaType": "application/vnd.oci.image.manifest.v1+json", "size": 2,
             "digest": "sha256:2222222222222222222222222222222222222222222222222222222222222222",
             "platform": {"architecture": "unknown", "os": "unknown"}},
            {"mediaType": "application/vnd.oci.image.manifest.v1+json", "size": 3,
             "digest": "sha256:3333333333333333333333333333333333333333333333333333333333333333",
             "platform": {"architecture": "arm", "os": "linux", "variant": "v7"}},
            {"mediaType": "application/vnd.oci.image.manifest.v1+json", "size": 4,
             "digest": "sha256:4444444444444444444444444444444444444444444444444444444444444444",
             "platform": {"architecture": "riscv64", "os": "linux"}}
        ]
    }"#;

    #[test]
    fn selects_the_riscv64_manifest_from_an_oci_index() {
        let Document::Index(index) = Document::parse(INDEX.as_bytes(), None).unwrap() else {
            panic!("an index");
        };
        let chosen = index.select(&Platform::linux_riscv64()).unwrap();
        assert_eq!(chosen.size, 4);
    }

    #[test]
    fn selects_from_a_docker_manifest_list_told_by_content_type() {
        let list = INDEX.replace(
            "\"mediaType\": \"application/vnd.oci.image.index.v1+json\",",
            "",
        );
        let doc = Document::parse(list.as_bytes(), Some(DOCKER_MANIFEST_LIST)).unwrap();
        let Document::Index(index) = doc else {
            panic!("an index");
        };
        assert_eq!(index.select(&Platform::linux_riscv64()).unwrap().size, 4);
        // With no media type anywhere, the fields decide.
        let doc = Document::parse(list.as_bytes(), None).unwrap();
        assert!(matches!(doc, Document::Index(_)));
        let v7 = Platform::parse("linux/arm/v7").unwrap();
        assert_eq!(index.select(&v7).unwrap().size, 3);
    }

    #[test]
    fn a_missing_platform_lists_the_ones_there() {
        let without = INDEX.replace("riscv64", "s390x");
        let Document::Index(index) = Document::parse(without.as_bytes(), None).unwrap() else {
            panic!("an index");
        };
        let err = index.select(&Platform::linux_riscv64()).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("no linux/riscv64 manifest"), "{text}");
        assert!(
            text.contains("linux/amd64, linux/arm/v7, linux/s390x"),
            "{text}"
        );
        assert!(!text.contains("unknown"), "{text}");
    }

    #[test]
    fn reads_a_manifest_and_refuses_schema_one() {
        let manifest = r#"{"schemaVersion": 2, "mediaType": "application/vnd.docker.distribution.manifest.v2+json",
            "config": {"mediaType": "x", "size": 5, "digest": "sha256:aa"},
            "layers": [{"mediaType": "y", "size": 6, "digest": "sha256:bb"}]}"#;
        let Document::Manifest(m) = Document::parse(manifest.as_bytes(), None).unwrap() else {
            panic!("a manifest");
        };
        assert_eq!(m.layers.len(), 1);
        let err = Document::parse(br#"{"schemaVersion": 1, "fsLayers": []}"#, None).unwrap_err();
        assert!(err.to_string().contains("schema 1"));
    }

    #[test]
    fn reads_an_image_config_with_nulls() {
        let config = ImageConfig::parse(
            br#"{"architecture": "riscv64", "os": "linux",
                 "config": {"Env": ["A=1"], "Cmd": ["python3"], "Entrypoint": null,
                            "WorkingDir": "", "User": "app:app"}}"#,
        )
        .unwrap();
        assert_eq!(
            config.config.cmd.as_deref(),
            Some(&["python3".to_owned()][..])
        );
        assert!(config.config.entrypoint.is_none());
        config.check_platform(&Platform::linux_riscv64()).unwrap();
        assert!(
            config
                .check_platform(&Platform::parse("linux/amd64").unwrap())
                .is_err()
        );
    }
}
