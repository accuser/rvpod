//! The host's half of the machine's devices: what backs a disk or the
//! entropy source natively.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

use rvpod_devices::virtio::{Disk, DiskError, Entropy};

/// A disk image file.
#[derive(Debug)]
pub struct FileDisk {
    file: File,
    len: u64,
}

impl FileDisk {
    /// Opens `path`, for writing unless `read_only`.
    ///
    /// # Errors
    /// The path and the operating system's reason.
    pub fn open(path: &str, read_only: bool) -> Result<Self, String> {
        let file = File::options()
            .read(true)
            .write(!read_only)
            .open(path)
            .map_err(|e| format!("{path}: {e}"))?;
        let len = file.metadata().map_err(|e| format!("{path}: {e}"))?.len();
        Ok(Self { file, len })
    }
}

impl Disk for FileDisk {
    fn size(&self) -> u64 {
        self.len
    }

    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DiskError> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| DiskError)?;
        self.file.read_exact(buf).map_err(|_| DiskError)
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DiskError> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| DiskError)?;
        self.file.write_all(data).map_err(|_| DiskError)
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        self.file.sync_data().map_err(|_| DiskError)
    }
}

/// The operating system's entropy, read from `/dev/urandom`.
#[derive(Debug)]
pub struct OsEntropy(File);

impl OsEntropy {
    /// Opens `/dev/urandom`.
    ///
    /// # Errors
    /// The operating system's reason.
    pub fn open() -> std::io::Result<Self> {
        File::open("/dev/urandom").map(Self)
    }
}

impl Entropy for OsEntropy {
    fn fill(&mut self, buf: &mut [u8]) -> bool {
        // A failed read hands the guest nothing rather than stopping the
        // emulator; the guest's driver asks again later.
        self.0.read_exact(buf).is_ok()
    }
}
