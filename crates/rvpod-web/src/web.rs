//! The wasm-bindgen interface the Web Worker calls.
//!
//! Counts that can exceed 32 bits (instructions, ticks) cross the boundary
//! as `f64`: JavaScript numbers are exact up to 2^53, which is some years of
//! guest time at the interpreter's speed, and it avoids `BigInt`.

use std::cell::RefCell;

use rvpod_devices::virtio::Entropy;
use rvpod_storage::{ChunkedDisk, DiskFiles, Manifest, Start, Store, StoreError};
use wasm_bindgen::prelude::*;

use rvpod_machine::TIMEBASE_HZ;

use crate::{Status, Vm, ticks_to_ms, wait_ticks_for};

#[wasm_bindgen]
extern "C" {
    /// `crypto.getRandomValues`, which a worker has as a global. The glue
    /// copies the guest-side slice in and the result back out.
    #[wasm_bindgen(js_namespace = crypto, js_name = getRandomValues, catch)]
    fn get_random_values(buf: &mut [u8]) -> Result<JsValue, JsValue>;
}

#[wasm_bindgen]
extern "C" {
    /// `console.error`, for panic messages: the default hook has nowhere to
    /// write on `wasm32-unknown-unknown`, so a panic would be a bare
    /// `unreachable` trap.
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn console_error(message: &str);
}

#[wasm_bindgen]
extern "C" {
    // The worker's table of open `FileSystemSyncAccessHandle`s
    // (`web/src/opfs.ts`), keyed by number. They are opened, asynchronously,
    // before the machine boots; from then on every call here is synchronous.
    // Numbers cross the boundary instead of the handles themselves, so the
    // Rust side holds nothing that is not `Send`.

    /// The file's length in bytes.
    #[wasm_bindgen(js_namespace = rvpodFiles, js_name = size, catch)]
    fn file_size(id: u32) -> Result<f64, JsValue>;
    /// Reads into `buf`; bytes past the end of the file read as zero.
    #[wasm_bindgen(js_namespace = rvpodFiles, js_name = read, catch)]
    fn file_read(id: u32, offset: f64, buf: &mut [u8]) -> Result<(), JsValue>;
    #[wasm_bindgen(js_namespace = rvpodFiles, js_name = write, catch)]
    fn file_write(id: u32, offset: f64, data: &[u8]) -> Result<(), JsValue>;
    #[wasm_bindgen(js_namespace = rvpodFiles, js_name = truncate, catch)]
    fn file_truncate(id: u32, len: f64) -> Result<(), JsValue>;
    #[wasm_bindgen(js_namespace = rvpodFiles, js_name = flush, catch)]
    fn file_flush(id: u32) -> Result<(), JsValue>;
}

/// An OPFS file, by its number in the worker's handle table.
#[derive(Debug)]
struct OpfsFile(u32);

fn failed(error: &JsValue) -> StoreError {
    StoreError(
        error
            .as_string()
            .or_else(|| thrown_message(error))
            .unwrap_or_else(|| "storage failed".into()),
    )
}

/// The `message` of a thrown `Error`, which is what an OPFS failure is.
fn thrown_message(error: &JsValue) -> Option<String> {
    #[wasm_bindgen]
    extern "C" {
        type Thrown;
        #[wasm_bindgen(method, getter)]
        fn message(this: &Thrown) -> Option<String>;
    }
    error.clone().unchecked_into::<Thrown>().message()
}

// Offsets cross as `f64`: exact to 2^53 bytes, far beyond any disk here.
#[allow(clippy::cast_precision_loss)]
impl Store for OpfsFile {
    fn size(&mut self) -> Result<u64, StoreError> {
        // File sizes are whole, non-negative numbers.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        file_size(self.0).map(|n| n as u64).map_err(|e| failed(&e))
    }
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        file_read(self.0, offset as f64, buf).map_err(|e| failed(&e))
    }
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), StoreError> {
        file_write(self.0, offset as f64, data).map_err(|e| failed(&e))
    }
    fn truncate(&mut self, len: u64) -> Result<(), StoreError> {
        file_truncate(self.0, len as f64).map_err(|e| failed(&e))
    }
    fn flush(&mut self) -> Result<(), StoreError> {
        file_flush(self.0).map_err(|e| failed(&e))
    }
}

thread_local! {
    /// The message of the last panic, for the worker to put in its report.
    static LAST_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The last panic's message, if the machine has panicked. After a panic the
/// wasm instance is unusable (the build aborts on panic), but this still
/// answers, so the page can say what happened.
#[wasm_bindgen(js_name = lastPanic)]
#[must_use]
pub fn last_panic() -> Option<String> {
    LAST_PANIC.with(|slot| slot.borrow().clone())
}

/// Entropy from the browser's CSPRNG.
struct WebEntropy;

impl Entropy for WebEntropy {
    fn fill(&mut self, buf: &mut [u8]) -> bool {
        // The API refuses more than 64 KiB at once; virtio-rng asks for far
        // less, but chunk anyway so a change there cannot start failing.
        buf.chunks_mut(65_536)
            .all(|chunk| get_random_values(chunk).is_ok())
    }
}

/// The machine, as the worker sees it.
#[wasm_bindgen]
#[derive(Debug)]
pub struct WebVm {
    vm: Vm,
}

#[wasm_bindgen]
impl WebVm {
    /// Makes a machine with `ram_mib` MiB of RAM and a virtio-rng device.
    ///
    /// # Errors
    /// Returns a message if the device cannot be attached.
    #[wasm_bindgen(constructor)]
    pub fn new(ram_mib: u32) -> Result<WebVm, String> {
        std::panic::set_hook(Box::new(|info| {
            let message = info.to_string();
            console_error(&format!("rvpod: panic: {message}"));
            LAST_PANIC.with(|slot| *slot.borrow_mut() = Some(message));
        }));
        Ok(Self {
            vm: Vm::new(ram_mib, Some(Box::new(WebEntropy)))?,
        })
    }

    /// Loads a Linux `Image` and an optional initramfs. An empty
    /// `initrd` means none.
    ///
    /// # Errors
    /// Returns a message if the kernel is not an `Image` or does not fit.
    pub fn boot(&mut self, kernel: &[u8], initrd: &[u8], cmdline: &str) -> Result<(), String> {
        let initrd = (!initrd.is_empty()).then_some(initrd);
        self.vm.boot(kernel, initrd, cmdline)
    }

    /// Attaches the root disk: the base image described by `manifest` (its
    /// JSON), with its chunk cache and its overlay in four files of the
    /// worker's handle table. Call before [`WebVm::boot`]. Returns what
    /// opening found: the overlay in bits 0-1 and the chunk cache in bits
    /// 2-3, each 0 (resumed), 1 (created), 2 (another base image's, so
    /// discarded) or 3 (damaged, so discarded).
    ///
    /// # Errors
    /// Returns a message if the manifest is malformed or storage fails.
    #[wasm_bindgen(js_name = attachDisk)]
    pub fn attach_disk(
        &mut self,
        manifest: &[u8],
        cache_data: u32,
        cache_map: u32,
        overlay_data: u32,
        overlay_map: u32,
    ) -> Result<u8, String> {
        let manifest = Manifest::parse(manifest).map_err(|e| e.to_string())?;
        let files = DiskFiles {
            cache_data: Box::new(OpfsFile(cache_data)),
            cache_map: Box::new(OpfsFile(cache_map)),
            overlay_data: Box::new(OpfsFile(overlay_data)),
            overlay_map: Box::new(OpfsFile(overlay_map)),
        };
        let (disk, opened) = ChunkedDisk::open(manifest, files).map_err(|e| e.to_string())?;
        self.vm.attach_disk(disk)?;
        let code = |start| match start {
            Start::Resumed => 0,
            Start::Created => 1,
            Start::NewImage => 2,
            Start::Damaged => 3,
        };
        Ok(code(opened.overlay) | code(opened.cache) << 2)
    }

    /// The indices of the base-image chunks to fetch now, each at most once.
    /// The guest's waiting disk requests resume as they are supplied.
    #[wasm_bindgen(js_name = takeWantedChunks)]
    pub fn take_wanted_chunks(&mut self) -> Vec<u32> {
        // Chunk counts are far below 2^32.
        #[allow(clippy::cast_possible_truncation)]
        let indices = self.vm.take_wanted_chunks().into_iter().map(|i| i as u32);
        indices.collect()
    }

    /// Hands over a fetched chunk. Its SHA-256 is checked against the
    /// manifest before it is used or cached.
    ///
    /// # Errors
    /// Returns a message if it does not match, or cannot be cached.
    #[wasm_bindgen(js_name = supplyChunk)]
    pub fn supply_chunk(&mut self, index: u32, bytes: &[u8]) -> Result<(), String> {
        self.vm.supply_chunk(index as usize, bytes)
    }

    /// Releases a chunk that could not be fetched.
    #[wasm_bindgen(js_name = giveUpChunk)]
    pub fn give_up_chunk(&mut self, index: u32) {
        self.vm.give_up_chunk(index as usize);
    }

    /// The name chunk `index` is served under: its SHA-256 in hex.
    #[wasm_bindgen(js_name = chunkName)]
    #[must_use]
    pub fn chunk_name(&self, index: u32) -> Option<String> {
        self.vm.chunk_name(index as usize)
    }

    /// Makes everything durable now, the guest's writes included. A best
    /// effort when the page is hidden; the guest's own flushes are what its
    /// data's safety rests on.
    ///
    /// # Errors
    /// Returns a message if the storage fails.
    #[wasm_bindgen(js_name = flushDisk)]
    pub fn flush_disk(&mut self) -> Result<(), String> {
        self.vm.flush_disk()
    }

    /// Makes the fetched chunks durable: data, then the map that names them.
    ///
    /// # Errors
    /// Returns a message if the storage fails.
    #[wasm_bindgen(js_name = persistDisk)]
    pub fn persist_disk(&mut self) -> Result<(), String> {
        self.vm.persist_disk()
    }

    /// `[chunks cached, chunks fetched this session, chunks with data,
    /// overlay bytes, chunks outstanding]`, or empty without a disk.
    #[wasm_bindgen(js_name = diskStats)]
    #[must_use]
    pub fn disk_stats(&self) -> Vec<f64> {
        #[allow(clippy::cast_precision_loss)] // counts, and bytes below 2^53
        self.vm.disk_stats().map_or_else(Vec::new, |(s, out)| {
            vec![
                s.chunks_cached as f64,
                s.chunks_fetched as f64,
                s.chunks_total as f64,
                s.overlay_bytes as f64,
                out as f64,
            ]
        })
    }

    /// The last storage failure, which the guest saw only as an I/O error.
    #[wasm_bindgen(js_name = diskError)]
    #[must_use]
    pub fn disk_error(&self) -> Option<String> {
        self.vm.disk_error()
    }

    /// Runs at most `max_steps` steps; returns a [`Status`] code.
    pub fn run(&mut self, max_steps: f64) -> u8 {
        // Step budgets are far below 2^53, so the conversion is exact.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let status: Status = self.vm.run(max_steps as u64);
        status as u8
    }

    /// Milliseconds until the guest's next timer deadline, after a
    /// `Waiting` status.
    #[wasm_bindgen(js_name = waitMs)]
    #[must_use]
    pub fn wait_ms(&self) -> f64 {
        ticks_to_ms(self.vm.wait_ticks())
    }

    /// Moves the guest clock forward by `ms` milliseconds of real waiting,
    /// capped at the deadline the last `Waiting` status reported.
    #[wasm_bindgen(js_name = advanceTime)]
    pub fn advance_time(&mut self, ms: f64) {
        let ticks = wait_ticks_for(ms, self.vm.wait_ticks());
        self.vm.advance_time(ticks);
    }

    /// Takes the console output written since the last call.
    #[wasm_bindgen(js_name = takeOutput)]
    pub fn take_output(&mut self) -> Vec<u8> {
        self.vm.take_output()
    }

    /// Queues bytes for the guest's console.
    #[wasm_bindgen(js_name = consoleInput)]
    pub fn console_input(&mut self, bytes: &[u8]) {
        self.vm.console_input(bytes);
    }

    /// Panics on purpose, so the tests can check that the page reports a
    /// crashed machine. It is the real failure path (a panic aborts the wasm
    /// instance with a trap), not a simulation of it.
    ///
    /// # Panics
    /// Always.
    #[wasm_bindgen(js_name = panicForTesting)]
    #[allow(clippy::unused_self)] // a method so the worker can call it on the instance
    pub fn panic_for_testing(&self) {
        panic!("panic requested by the test hook");
    }

    /// Why a slice returned the error status.
    #[must_use]
    pub fn error(&self) -> String {
        self.vm.error().to_owned()
    }

    /// Instructions retired so far.
    #[must_use]
    pub fn instret(&self) -> f64 {
        #[allow(clippy::cast_precision_loss)] // exact below 2^53
        let n = self.vm.instret() as f64;
        n
    }

    /// Guest time in seconds.
    #[wasm_bindgen(js_name = guestSeconds)]
    #[must_use]
    pub fn guest_seconds(&self) -> f64 {
        #[allow(clippy::cast_precision_loss)]
        let t = self.vm.time() as f64;
        t / f64::from(TIMEBASE_HZ)
    }
}
