//! Image references (`python:3-alpine`, `ghcr.io/owner/name@sha256:...`),
//! digests and platforms.

use std::fmt;
use std::io::{self, Read};

use sha2::{Digest as _, Sha256};

use crate::error::{Error, Result};

/// A SHA-256 content digest, `sha256:` and 64 lower-case hexadecimal digits.
/// It is the name of a blob in a registry and in the cache, and what the
/// blob's bytes are checked against.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Digest(String);

impl Digest {
    /// Parses `sha256:<64 hex digits>`. Other algorithms are refused, rather
    /// than trusted without a check.
    pub fn parse(text: &str) -> Result<Self> {
        let hex = text
            .strip_prefix("sha256:")
            .ok_or_else(|| Error::Reference(format!("digest {text:?} is not a sha256 digest")))?;
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Error::Reference(format!("digest {text:?} is malformed")));
        }
        Ok(Self(hex.to_owned()))
    }

    /// The digest of `bytes`.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self::from_hash(&Sha256::digest(bytes))
    }

    /// The digest a SHA-256 computation came to.
    #[must_use]
    pub(crate) fn from_hash(hash: &[u8]) -> Self {
        Self(hex(hash))
    }

    /// The 64 hexadecimal digits, which name the blob's cache file.
    #[must_use]
    pub fn hex(&self) -> &str {
        &self.0
    }

    /// The digest of everything `reader` yields, and how many bytes that was.
    pub fn of_reader(reader: &mut impl Read) -> io::Result<(Self, u64)> {
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 << 10];
        let mut total = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                return Ok((Self::from_hash(&hasher.finalize()), total));
            }
            hasher.update(&buf[..n]);
            total += n as u64;
        }
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sha256:{}", self.0)
    }
}

fn hex(bytes: &[u8]) -> String {
    use fmt::Write as _;
    bytes.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// An image name: a registry, a repository in it, and a tag or a digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    /// The registry as written, with Docker Hub's aliases folded into
    /// `docker.io`.
    pub registry: String,
    /// The repository, `library/python` for Docker Hub's `python`.
    pub repository: String,
    /// The tag; `latest` when the reference gave neither tag nor digest.
    pub tag: Option<String>,
    /// The digest the reference pins, if it has one.
    pub digest: Option<Digest>,
}

impl Reference {
    /// Parses a reference the way `docker pull` reads one: a first component
    /// with a dot or a colon (or `localhost`) is a registry, and anything
    /// else is Docker Hub, where a name with no slash is in `library/`.
    pub fn parse(text: &str) -> Result<Self> {
        let bad = |why: &str| Error::Reference(format!("image reference {text:?} {why}"));
        if text.is_empty() || text.contains(char::is_whitespace) {
            return Err(bad("is empty or has whitespace in it"));
        }
        let (name, digest) = match text.split_once('@') {
            Some((name, digest)) => (name, Some(Digest::parse(digest)?)),
            None => (text, None),
        };
        // A colon after the last slash is a tag; one before it is a port.
        let (name, tag) = match name.rsplit_once(':') {
            Some((name, tag)) if !tag.contains('/') => (name, Some(tag)),
            _ => (name, None),
        };
        if let Some(tag) = tag {
            let valid = !tag.is_empty()
                && tag.len() <= 128
                && tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                && !tag.starts_with(['.', '-']);
            if !valid {
                return Err(bad("has an invalid tag"));
            }
        }
        let (registry, repository) = match name.split_once('/') {
            Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" => {
                (first, rest)
            }
            _ => ("docker.io", name),
        };
        let registry = match registry {
            "index.docker.io" | "registry-1.docker.io" | "registry.hub.docker.com" => "docker.io",
            other => other,
        };
        let repository = if registry == "docker.io" && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository.to_owned()
        };
        let component_ok = |c: &str| {
            !c.is_empty()
                && c.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
                && !c.starts_with(['.', '-', '_'])
        };
        if !repository.split('/').all(component_ok) {
            return Err(bad("has an invalid repository name"));
        }
        let tag = match (&digest, tag) {
            (_, Some(tag)) => Some(tag.to_owned()),
            (None, None) => Some("latest".to_owned()),
            (Some(_), None) => None,
        };
        Ok(Self {
            registry: registry.to_owned(),
            repository,
            tag,
            digest,
        })
    }

    /// The host to send API requests to: Docker Hub's registry is not at
    /// its own name.
    #[must_use]
    pub fn api_host(&self) -> &str {
        if self.registry == "docker.io" {
            "registry-1.docker.io"
        } else {
            &self.registry
        }
    }

    /// What goes after `/manifests/` in the request: the digest if the
    /// reference pins one, otherwise the tag.
    #[must_use]
    pub fn manifest_reference(&self) -> String {
        match (&self.digest, &self.tag) {
            (Some(digest), _) => digest.to_string(),
            (None, Some(tag)) => tag.clone(),
            (None, None) => "latest".to_owned(),
        }
    }

    /// A hostname for the container, from the image's name: the last part
    /// of the repository, with anything a hostname cannot hold turned into
    /// a hyphen (`library/python` is `python`).
    #[must_use]
    pub fn hostname(&self) -> String {
        let last = self.repository.rsplit('/').next().unwrap_or("rvpod");
        let mut name: String = last
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        name.truncate(63);
        let name = name.trim_matches('-');
        if name.is_empty() {
            "rvpod".to_owned()
        } else {
            name.to_owned()
        }
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.registry, self.repository)?;
        if let Some(tag) = &self.tag {
            write!(f, ":{tag}")?;
        }
        if let Some(digest) = &self.digest {
            write!(f, "@{digest}")?;
        }
        Ok(())
    }
}

/// An operating system and architecture (and, optionally, a variant), as
/// image indexes name them: `linux/riscv64`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
    pub variant: Option<String>,
}

impl Platform {
    /// The only platform the guest runs.
    #[must_use]
    pub fn linux_riscv64() -> Self {
        Self {
            os: "linux".to_owned(),
            architecture: "riscv64".to_owned(),
            variant: None,
        }
    }

    /// Parses `os/architecture` or `os/architecture/variant`.
    pub fn parse(text: &str) -> Result<Self> {
        let parts: Vec<&str> = text.split('/').collect();
        match parts.as_slice() {
            [os, arch] | [os, arch, _] if !os.is_empty() && !arch.is_empty() => Ok(Self {
                os: (*os).to_owned(),
                architecture: (*arch).to_owned(),
                variant: parts.get(2).map(|v| (*v).to_owned()),
            }),
            _ => Err(Error::Reference(format!(
                "platform {text:?} is not os/architecture"
            ))),
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)?;
        if let Some(variant) = &self.variant {
            write!(f, "/{variant}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_hub_names_get_their_defaults() {
        let r = Reference::parse("python:3-alpine").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "library/python");
        assert_eq!(r.tag.as_deref(), Some("3-alpine"));
        assert_eq!(r.api_host(), "registry-1.docker.io");
        assert_eq!(r.hostname(), "python");
        assert_eq!(r.to_string(), "docker.io/library/python:3-alpine");

        let r = Reference::parse("alpine").unwrap();
        assert_eq!(r.repository, "library/alpine");
        assert_eq!(r.tag.as_deref(), Some("latest"));

        let r = Reference::parse("docker.io/library/alpine:3.20").unwrap();
        assert_eq!(r.repository, "library/alpine");
        let r = Reference::parse("someone/tool").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "someone/tool");
    }

    #[test]
    fn other_registries_digests_and_ports() {
        let d = format!("sha256:{}", "ab".repeat(32));
        let r = Reference::parse(&format!("ghcr.io/owner/some_name@{d}")).unwrap();
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "owner/some_name");
        assert_eq!(r.tag, None);
        assert_eq!(r.manifest_reference(), d);
        assert_eq!(r.hostname(), "some-name");

        let r = Reference::parse("localhost:5000/app:v1").unwrap();
        assert_eq!(r.registry, "localhost:5000");
        assert_eq!(r.repository, "app");
        assert_eq!(r.tag.as_deref(), Some("v1"));
    }

    #[test]
    fn bad_references_are_refused() {
        for bad in [
            "",
            "a b",
            "Python:3",
            "python:",
            "x@sha256:12",
            "x@md5:ab",
            "a//b",
            "-a",
        ] {
            assert!(Reference::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn digests_and_platforms() {
        let d = Digest::of(b"abc");
        assert_eq!(
            d.to_string(),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(Digest::parse(&d.to_string()).unwrap(), d);
        assert!(Digest::parse(&format!("sha256:{}", "A".repeat(64))).is_err());

        let p = Platform::parse("linux/arm/v7").unwrap();
        assert_eq!(p.variant.as_deref(), Some("v7"));
        assert_eq!(p.to_string(), "linux/arm/v7");
        assert!(Platform::parse("riscv64").is_err());
        assert_eq!(Platform::linux_riscv64().to_string(), "linux/riscv64");
    }
}
