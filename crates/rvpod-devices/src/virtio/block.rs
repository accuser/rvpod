//! virtio-blk (virtio 1.2, section 5.2): a disk.
//!
//! The device serves reads, writes, flushes and `GET_ID` from a [`Disk`]
//! the host supplies: a file natively, and storage the browser host
//! provides on the web. Discard and write-zeroes are not offered.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use rvpod_state::Writer;

use super::{BadQueue, Chain, MAX_CHAIN_BYTES, VirtioDevice};

/// Sector size; virtio-blk addresses the disk in 512-byte sectors.
pub const SECTOR: u64 = 512;

/// `VIRTIO_BLK_F_SIZE_MAX`: `size_max` in config space is valid.
pub const F_SIZE_MAX: u64 = 1 << 1;
/// `VIRTIO_BLK_F_SEG_MAX`: `seg_max` in config space is valid.
pub const F_SEG_MAX: u64 = 1 << 2;
/// `VIRTIO_BLK_F_RO`: the disk is read-only.
pub const F_RO: u64 = 1 << 5;
/// `VIRTIO_BLK_F_FLUSH`: the device handles cache flushes.
pub const F_FLUSH: u64 = 1 << 9;

/// The most data segments one request may have: the queue size, less the
/// header and status descriptors.
const SEG_MAX: u32 = super::QUEUE_SIZE_MAX as u32 - 2;
/// The largest data segment. With [`SEG_MAX`] it bounds a request below
/// [`MAX_CHAIN_BYTES`], so a conforming driver never sends one too big.
const SIZE_MAX: u32 = 64 << 10;
const _: () = assert!((SEG_MAX as u64) * (SIZE_MAX as u64) + 17 <= MAX_CHAIN_BYTES);

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;

const S_OK: u8 = 0;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;

/// The length of a `GET_ID` serial number.
const ID_LEN: usize = 20;

/// An I/O failure in a [`Disk`]; the driver sees `VIRTIO_BLK_S_IOERR`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskError;

/// Whether a disk can serve a byte range now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ready {
    /// Everything the range needs is at hand.
    Ready,
    /// Some of it is still on its way (fetched over a network, say). The
    /// disk has noted what it needs; the host supplies it and then kicks
    /// the queue, and the request is tried again.
    Pending,
}

/// Backing storage for a virtio-blk device.
pub trait Disk {
    /// The disk's size in bytes. Only whole sectors are visible.
    fn size(&self) -> u64;
    /// Whether `len` bytes at `offset` can be read (`write` false) or
    /// overwritten (`write` true) without waiting. The device asks before
    /// every read and write, and leaves the request queued while the answer
    /// is [`Ready::Pending`], so [`Disk::read`] and [`Disk::write`] stay
    /// synchronous even when the data arrives asynchronously. A disk that
    /// is always at hand never needs to override this.
    ///
    /// # Errors
    /// [`DiskError`] if the range cannot be served at all.
    fn ensure(&mut self, _offset: u64, _len: u64, _write: bool) -> Result<Ready, DiskError> {
        Ok(Ready::Ready)
    }
    /// Reads `buf.len()` bytes at byte `offset`.
    ///
    /// # Errors
    /// [`DiskError`] if the backing store fails.
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DiskError>;
    /// Writes `data` at byte `offset`.
    ///
    /// # Errors
    /// [`DiskError`] if the backing store fails.
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DiskError>;
    /// Makes earlier writes durable.
    ///
    /// # Errors
    /// [`DiskError`] if the backing store fails.
    fn flush(&mut self) -> Result<(), DiskError> {
        Ok(())
    }
}

/// A disk held in memory, for tests and small scratch disks.
#[derive(Clone, Debug, Default)]
pub struct MemoryDisk(pub Vec<u8>);

impl Disk for MemoryDisk {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DiskError> {
        let start = usize::try_from(offset).map_err(|_| DiskError)?;
        let src = self.0.get(start..start + buf.len()).ok_or(DiskError)?;
        buf.copy_from_slice(src);
        Ok(())
    }
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DiskError> {
        let start = usize::try_from(offset).map_err(|_| DiskError)?;
        let dst = self.0.get_mut(start..start + data.len()).ok_or(DiskError)?;
        dst.copy_from_slice(data);
        Ok(())
    }
}

/// A virtio-blk device.
pub struct Block {
    disk: Box<dyn Disk + Send>,
    read_only: bool,
    /// The serial number `GET_ID` returns.
    id: [u8; ID_LEN],
    /// The last request looked at is waiting for its data (see
    /// [`Ready::Pending`]), so the host has work in flight.
    waiting: bool,
}

impl core::fmt::Debug for Block {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Block")
            .field("size", &self.disk.size())
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

impl Block {
    /// A block device over `disk`; `id` is truncated to 20 bytes.
    #[must_use]
    pub fn new(disk: Box<dyn Disk + Send>, read_only: bool, id: &str) -> Self {
        let mut serial = [0; ID_LEN];
        let n = id.len().min(ID_LEN);
        serial[..n].copy_from_slice(&id.as_bytes()[..n]);
        Self {
            disk,
            read_only,
            id: serial,
            waiting: false,
        }
    }

    fn capacity(&self) -> u64 {
        self.disk.size() / SECTOR
    }

    /// The byte offset of `sector` if `len` bytes from there fit the disk.
    fn range(&self, sector: u64, len: usize) -> Option<u64> {
        let offset = sector.checked_mul(SECTOR)?;
        let end = offset.checked_add(len as u64)?;
        (end <= self.capacity() * SECTOR).then_some(offset)
    }

    /// What the request in `chain` would touch: its type, byte offset and
    /// length, or `None` if it touches no data or cannot be valid (those
    /// are answered, with a status, by [`Block::process`]).
    fn span(&self, chain: &mut Chain<'_>) -> Result<Option<(bool, u64, u64)>, BadQueue> {
        let header = chain.read_prefix(16)?;
        if header.len() < 16 || chain.writable_len() == 0 {
            return Ok(None);
        }
        let kind = u32::from_le_bytes(header[0..4].try_into().unwrap_or_default());
        let sector = u64::from_le_bytes(header[8..16].try_into().unwrap_or_default());
        let (write, len) = match kind {
            T_IN => (false, chain.writable_len() - 1),
            T_OUT if !self.read_only => (true, chain.readable_len() - 16),
            _ => return Ok(None),
        };
        if len > MAX_CHAIN_BYTES {
            return Err(BadQueue);
        }
        // A range outside the disk is an I/O error, not something to wait for.
        Ok(self
            .range(sector, len as usize)
            .filter(|_| len.is_multiple_of(SECTOR))
            .map(|offset| (write, offset, len)))
    }

    /// Carries out one request; `request` is the readable part after the
    /// header, `response` the writable part before the status byte.
    fn execute(&mut self, kind: u32, sector: u64, request: &[u8], response: &mut [u8]) -> u8 {
        let io = |r: Result<(), DiskError>| if r.is_ok() { S_OK } else { S_IOERR };
        // Reads and writes move whole sectors (virtio 1.2, 5.2.6).
        let whole = |len: usize| (len as u64).is_multiple_of(SECTOR);
        match kind {
            T_IN if !whole(response.len()) => S_IOERR,
            T_OUT if !whole(request.len()) => S_IOERR,
            T_IN => match self.range(sector, response.len()) {
                Some(offset) => io(self.disk.read(offset, response)),
                None => S_IOERR,
            },
            T_OUT if self.read_only => S_IOERR,
            T_OUT => match self.range(sector, request.len()) {
                Some(offset) => io(self.disk.write(offset, request)),
                None => S_IOERR,
            },
            T_FLUSH => io(self.disk.flush()),
            T_GET_ID => {
                let n = response.len().min(ID_LEN);
                response[..n].copy_from_slice(&self.id[..n]);
                S_OK
            }
            _ => S_UNSUPP,
        }
    }
}

impl VirtioDevice for Block {
    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }

    fn device_id(&self) -> u32 {
        2
    }

    fn features(&self) -> u64 {
        F_SIZE_MAX | F_SEG_MAX | F_FLUSH | if self.read_only { F_RO } else { 0 }
    }

    fn queues(&self) -> usize {
        1
    }

    fn read_config(&self, offset: u64, len: usize) -> u64 {
        // capacity (u64) at 0, size_max at 8, seg_max at 12.
        let mut config = [0u8; 16];
        config[..8].copy_from_slice(&self.capacity().to_le_bytes());
        config[8..12].copy_from_slice(&SIZE_MAX.to_le_bytes());
        config[12..16].copy_from_slice(&SEG_MAX.to_le_bytes());
        let mut value = [0u8; 8];
        for (i, byte) in value.iter_mut().take(len).enumerate() {
            *byte = config.get(offset as usize + i).copied().unwrap_or(0);
        }
        u64::from_le_bytes(value)
    }

    /// A read or write waits until the disk has everything it touches.
    fn can_process(&mut self, _queue: usize, chain: &mut Chain<'_>) -> Result<bool, BadQueue> {
        let Some((write, offset, len)) = self.span(chain)? else {
            self.waiting = false;
            return Ok(true);
        };
        // A disk that fails here fails the request itself, with a status.
        self.waiting = self.disk.ensure(offset, len, write) == Ok(Ready::Pending);
        Ok(!self.waiting)
    }

    fn reset(&mut self) {
        self.waiting = false;
    }

    /// A disk's capacity, whether it is read-only and its serial number:
    /// what the guest's driver has already read and acted on.
    fn layout(&self, w: &mut Writer) {
        w.u64(self.capacity());
        w.bool(self.read_only);
        w.raw(&self.id);
    }

    fn is_busy(&self) -> bool {
        self.waiting
    }

    fn process(&mut self, _queue: usize, chain: &mut Chain<'_>) -> Result<u32, BadQueue> {
        let readable = chain.read_all()?;
        // Every request ends in a one-byte status the device writes.
        let writable = chain.writable_len();
        if writable == 0 {
            return Ok(0); // nowhere to report anything
        }
        if writable > MAX_CHAIN_BYTES {
            return Err(BadQueue);
        }
        let writable = writable as usize;
        let mut response = vec![0u8; writable];
        let (data, status) = response.split_at_mut(writable - 1);
        status[0] = if readable.len() < 16 {
            S_IOERR // no complete header
        } else {
            let kind = u32::from_le_bytes(readable[0..4].try_into().unwrap_or_default());
            let sector = u64::from_le_bytes(readable[8..16].try_into().unwrap_or_default());
            self.execute(kind, sector, &readable[16..], data)
        };
        // On failure only the status byte matters, but the whole response
        // is written so the used length is the same either way.
        chain.write_all(&response)
    }
}

#[cfg(test)]
mod tests {
    use super::super::queue::{F_NEXT, F_WRITE};
    use super::super::tests::{Ram, bring_up, offer, put_desc, used};
    use super::super::{F_VERSION_1, Mmio};
    use super::*;

    fn disk() -> (Mmio, Ram) {
        let mut data = vec![0u8; 8 * SECTOR as usize];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i / SECTOR as usize) as u8 + 1; // sector n is filled with n + 1
        }
        let block = Block::new(Box::new(MemoryDisk(data)), false, "rvpod-test-disk");
        let mut mmio = Mmio::new(Box::new(block));
        let mut ram = Ram(vec![0; 0x10000]);
        bring_up(
            &mut mmio,
            &mut ram,
            F_VERSION_1 | F_SIZE_MAX | F_SEG_MAX | F_FLUSH,
        );
        (mmio, ram)
    }

    fn header(ram: &mut Ram, kind: u32, sector: u64) {
        ram.0[0x4000..0x4004].copy_from_slice(&kind.to_le_bytes());
        ram.0[0x4008..0x4010].copy_from_slice(&sector.to_le_bytes());
    }

    #[test]
    fn config_reports_capacity_and_limits() {
        let (mut mmio, _) = disk();
        assert_eq!(mmio.read(0x100, 8), 8);
        assert_eq!(mmio.read(0x108, 4), u64::from(SIZE_MAX));
        assert_eq!(mmio.read(0x10c, 4), u64::from(SEG_MAX));
    }

    #[test]
    fn partial_sectors_and_short_headers_fail_with_a_status() {
        let mut block = Block::new(Box::new(MemoryDisk(vec![0; 1024])), false, "t");
        assert_eq!(block.execute(T_IN, 0, &[], &mut [0; 100]), S_IOERR);
        assert_eq!(block.execute(T_OUT, 0, &[0; 100], &mut []), S_IOERR);

        let (mut mmio, mut ram) = disk();
        put_desc(&mut ram, 0, 0x4000, 8, F_NEXT, 1); // half a header
        put_desc(&mut ram, 1, 0x7000, 1, F_WRITE, 0);
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert_eq!(ram.0[0x7000], S_IOERR);
    }

    #[test]
    fn reads_a_sector_across_two_buffers() {
        let (mut mmio, mut ram) = disk();
        header(&mut ram, T_IN, 2);
        put_desc(&mut ram, 0, 0x4000, 16, F_NEXT, 1);
        put_desc(&mut ram, 1, 0x5000, 256, F_WRITE | F_NEXT, 2);
        put_desc(&mut ram, 2, 0x6000, 256, F_WRITE | F_NEXT, 3);
        put_desc(&mut ram, 3, 0x7000, 1, F_WRITE, 0);
        ram.0[0x7000] = 0xff;
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert!(ram.0[0x5000..0x5100].iter().all(|&b| b == 3));
        assert!(ram.0[0x6000..0x6100].iter().all(|&b| b == 3));
        assert_eq!(ram.0[0x7000], S_OK);
        assert_eq!(used(&ram, 0), (1, 0, 513));
    }

    #[test]
    fn writes_then_reads_back() {
        let (mut mmio, mut ram) = disk();
        header(&mut ram, T_OUT, 7);
        ram.0[0x5000..0x5200].fill(0xab);
        put_desc(&mut ram, 0, 0x4000, 16, F_NEXT, 1);
        put_desc(&mut ram, 1, 0x5000, 512, F_NEXT, 2);
        put_desc(&mut ram, 2, 0x7000, 1, F_WRITE, 0);
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert_eq!(ram.0[0x7000], S_OK);

        header(&mut ram, T_IN, 7);
        put_desc(&mut ram, 1, 0x6000, 512, F_WRITE | F_NEXT, 2);
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert!(ram.0[0x6000..0x6200].iter().all(|&b| b == 0xab));
    }

    #[test]
    fn out_of_range_and_read_only_writes_fail() {
        let (mut mmio, mut ram) = disk();
        header(&mut ram, T_IN, 8); // one past the end
        put_desc(&mut ram, 0, 0x4000, 16, F_NEXT, 1);
        put_desc(&mut ram, 1, 0x5000, 512, F_WRITE | F_NEXT, 2);
        put_desc(&mut ram, 2, 0x7000, 1, F_WRITE, 0);
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert_eq!(ram.0[0x7000], S_IOERR);

        let mut block = Block::new(Box::new(MemoryDisk(vec![0; 512])), true, "ro");
        assert_ne!(block.features() & F_RO, 0);
        assert_eq!(block.execute(T_OUT, 0, &[1; 512], &mut []), S_IOERR);
        assert_eq!(block.execute(99, 0, &[], &mut []), S_UNSUPP);
    }

    #[test]
    fn get_id_returns_the_serial() {
        let (mut mmio, mut ram) = disk();
        header(&mut ram, T_GET_ID, 0);
        put_desc(&mut ram, 0, 0x4000, 16, F_NEXT, 1);
        put_desc(&mut ram, 1, 0x5000, 20, F_WRITE | F_NEXT, 2);
        put_desc(&mut ram, 2, 0x7000, 1, F_WRITE, 0);
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);
        assert_eq!(&ram.0[0x5000..0x500f], b"rvpod-test-disk");
        assert_eq!(ram.0[0x7000], S_OK);
    }

    /// A disk that is not ready until the test says so, and notes what it
    /// was asked for.
    struct Slow {
        inner: MemoryDisk,
        arrived: alloc::sync::Arc<core::sync::atomic::AtomicBool>,
        asked: alloc::sync::Arc<core::sync::atomic::AtomicU32>,
    }

    impl Disk for Slow {
        fn size(&self) -> u64 {
            self.inner.size()
        }
        fn ensure(&mut self, _offset: u64, _len: u64, _write: bool) -> Result<Ready, DiskError> {
            use core::sync::atomic::Ordering::SeqCst;
            self.asked.fetch_add(1, SeqCst);
            Ok(if self.arrived.load(SeqCst) {
                Ready::Ready
            } else {
                Ready::Pending
            })
        }
        fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DiskError> {
            self.inner.read(offset, buf)
        }
        fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DiskError> {
            self.inner.write(offset, data)
        }
    }

    #[test]
    fn a_request_waits_in_the_queue_until_its_disk_is_ready() {
        use core::sync::atomic::Ordering::SeqCst;
        let arrived = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
        let asked = alloc::sync::Arc::new(core::sync::atomic::AtomicU32::new(0));
        let mut data = vec![0u8; 8 * SECTOR as usize];
        data[3 * 512..4 * 512].fill(0x5a);
        let block = Block::new(
            Box::new(Slow {
                inner: MemoryDisk(data),
                arrived: arrived.clone(),
                asked: asked.clone(),
            }),
            false,
            "slow",
        );
        let mut mmio = Mmio::new(Box::new(block));
        let mut ram = Ram(vec![0; 0x10000]);
        bring_up(
            &mut mmio,
            &mut ram,
            F_VERSION_1 | F_SIZE_MAX | F_SEG_MAX | F_FLUSH,
        );

        // A read of sector 3, then a flush behind it.
        header(&mut ram, T_IN, 3);
        put_desc(&mut ram, 0, 0x4000, 16, F_NEXT, 1);
        put_desc(&mut ram, 1, 0x5000, 512, F_WRITE | F_NEXT, 2);
        put_desc(&mut ram, 2, 0x7000, 1, F_WRITE, 0);
        ram.0[0x7000] = 0xff;
        offer(&mut ram, 0);
        mmio.write(0x050, 0, &mut ram);

        // Nothing completed: no status, no data, no used entry, no interrupt.
        assert_eq!(ram.0[0x7000], 0xff);
        assert!(ram.0[0x5000..0x5200].iter().all(|&b| b == 0));
        assert_eq!(ram.0[0x3002..0x3004], [0, 0], "used index moved");
        assert!(!mmio.interrupt());
        assert_eq!(asked.load(SeqCst), 1);

        // Another notification while it is still pending changes nothing.
        mmio.write(0x050, 0, &mut ram);
        assert_eq!(ram.0[0x7000], 0xff);
        assert!(!mmio.interrupt());

        // The data arrives and the host kicks the queue: now it completes.
        arrived.store(true, SeqCst);
        mmio.kick(0, &mut ram);
        assert_eq!(ram.0[0x7000], S_OK);
        assert!(ram.0[0x5000..0x5200].iter().all(|&b| b == 0x5a));
        assert_eq!(used(&ram, 0), (1, 0, 513));
        assert!(mmio.interrupt());

        // It completes once only.
        mmio.kick(0, &mut ram);
        assert_eq!(ram.0[0x3002..0x3004], [1, 0]);
    }
}
