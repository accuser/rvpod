//! The crate's error type.

use std::fmt;
use std::io;

/// What went wrong turning an image reference into a disk.
#[derive(Debug)]
pub enum Error {
    /// A reference, digest or platform that does not parse.
    Reference(String),
    /// The registry could not be reached, or answered with an HTTP error.
    Http(String),
    /// The registry answered, but not with anything this crate understands.
    Registry(String),
    /// Bytes whose SHA-256 is not the digest they were named by. Nothing
    /// from such a blob is used.
    Digest {
        what: String,
        expected: String,
        actual: String,
    },
    /// The image index has no manifest for the wanted platform.
    NoPlatform {
        wanted: String,
        available: Vec<String>,
    },
    /// A layer entry whose path would escape the root filesystem, or is
    /// otherwise not a path an image may contain.
    UnsafePath { path: String, why: &'static str },
    /// A layer that cannot be applied.
    Layer(String),
    /// The image configuration, or what the bundle needs of it, is not usable.
    Config(String),
    /// A host tool (`mke2fs`, `fakeroot`) failed or is missing.
    Tool(String),
    /// A file operation failed.
    Io { context: String, source: io::Error },
}

impl Error {
    /// An I/O error with the path or action it happened to.
    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reference(m) | Self::Http(m) | Self::Registry(m) | Self::Layer(m) => {
                f.write_str(m)
            }
            Self::Config(m) => write!(f, "image configuration: {m}"),
            Self::Tool(m) => f.write_str(m),
            Self::Digest {
                what,
                expected,
                actual,
            } => write!(
                f,
                "{what} does not match its digest: expected {expected}, got {actual}"
            ),
            Self::NoPlatform { wanted, available } => write!(
                f,
                "the image has no {wanted} manifest; it has: {}",
                if available.is_empty() {
                    "no platforms".to_owned()
                } else {
                    available.join(", ")
                }
            ),
            Self::UnsafePath { path, why } => write!(f, "layer path {path:?} is {why}"),
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The crate's result type.
pub type Result<T> = std::result::Result<T, Error>;
