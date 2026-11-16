//! The wasm-bindgen interface the Web Worker calls.
//!
//! Counts that can exceed 32 bits (instructions, ticks) cross the boundary
//! as `f64`: JavaScript numbers are exact up to 2^53, which is some years of
//! guest time at the interpreter's speed, and it avoids `BigInt`.

use std::cell::RefCell;

use rvpod_agent_protocol::Request;
use rvpod_devices::virtio::Entropy;
use rvpod_snapshot::{Phase, RamCheck};
use rvpod_storage::manifest::to_hex;
use rvpod_storage::{ChunkedDisk, DiskFiles, Manifest, MemoryStore, Start, Store, StoreError};
use wasm_bindgen::prelude::*;

use rvpod_machine::TIMEBASE_HZ;

use crate::overlay_state::OverlayState;
use crate::{AgentEvent, Status, Vm, WhichDisk, ticks_to_ms, wait_ticks_for};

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
    /// `performance.now()`, a worker having it as a global: the restore's
    /// steps are timed where they happen, because [`std::time::Instant`] has
    /// no clock on this target.
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn now() -> f64;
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

/// The emulator identity this module was built with: what a snapshot must
/// carry to be restored here (`rvpod-snapshot`'s `STATE_IDENTITY`). The page
/// compares it with the snapshot's manifest before fetching the snapshot.
#[wasm_bindgen(js_name = stateIdentity)]
#[must_use]
pub fn state_identity() -> String {
    rvpod_snapshot::STATE_IDENTITY.to_owned()
}

/// The machine, as the worker sees it.
#[wasm_bindgen]
#[derive(Debug)]
pub struct WebVm {
    vm: Vm,
    /// What the agent said when it refused a request.
    agent_error: String,
    /// The details of the last [`WebVm::poll_agent`] event that has any:
    /// the request's id, a session, a status, and bytes (output, or a
    /// command's standard output and error).
    last: Last,
}

/// What the last agent event carried, for the getters.
#[derive(Debug, Default)]
struct Last {
    id: u32,
    session: u32,
    status: i32,
    bytes: u32,
    data: Vec<u8>,
    errors: Vec<u8>,
}

fn which(disk: u8) -> WhichDisk {
    if disk == 0 {
        WhichDisk::Root
    } else {
        WhichDisk::Image
    }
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
            agent_error: String::new(),
            last: Last::default(),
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
    /// worker's handle table, and the file that records whether the overlay is
    /// pristine. Call before [`WebVm::boot`] or [`WebVm::restore`]. Returns what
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
        overlay_state: u32,
    ) -> Result<u8, String> {
        let manifest = Manifest::parse(manifest).map_err(|e| e.to_string())?;
        let files = DiskFiles {
            cache_data: Box::new(OpfsFile(cache_data)),
            cache_map: Box::new(OpfsFile(cache_map)),
            overlay_data: Box::new(OpfsFile(overlay_data)),
            overlay_map: Box::new(OpfsFile(overlay_map)),
        };
        let (disk, opened) = ChunkedDisk::open(manifest, files).map_err(|e| e.to_string())?;
        self.vm
            .attach_disk(disk, Box::new(OpfsFile(overlay_state)))?;
        let code = |start| match start {
            Start::Resumed => 0,
            Start::Created => 1,
            Start::NewImage => 2,
            Start::Damaged => 3,
        };
        Ok(code(opened.overlay) | code(opened.cache) << 2)
    }

    /// Attaches an image's disk, read-only, as the second disk: the base
    /// image described by `manifest`, with its chunk cache in two files of the
    /// worker's handle table. Its overlay is in memory (the guest cannot write
    /// to it). Call after [`WebVm::attach_disk`], before [`WebVm::boot`] or
    /// [`WebVm::restore`]. Returns what opening the cache found, as
    /// [`WebVm::attach_disk`] does (bits 0-1).
    ///
    /// # Errors
    /// Returns a message if the manifest is malformed or storage fails.
    #[wasm_bindgen(js_name = attachImageDisk)]
    pub fn attach_image_disk(
        &mut self,
        manifest: &[u8],
        cache_data: u32,
        cache_map: u32,
    ) -> Result<u8, String> {
        let manifest = Manifest::parse(manifest).map_err(|e| e.to_string())?;
        let files = DiskFiles {
            cache_data: Box::new(OpfsFile(cache_data)),
            cache_map: Box::new(OpfsFile(cache_map)),
            overlay_data: Box::new(MemoryStore::new()),
            overlay_map: Box::new(MemoryStore::new()),
        };
        let (disk, opened) = ChunkedDisk::open(manifest, files).map_err(|e| e.to_string())?;
        self.vm.attach_image_disk(disk)?;
        Ok(match opened.cache {
            Start::Resumed => 0,
            Start::Created => 1,
            Start::NewImage => 2,
            Start::Damaged => 3,
        })
    }

    /// The image disk's identity (its manifest's id, in hex).
    #[wasm_bindgen(js_name = imageIdentity)]
    #[must_use]
    pub fn image_identity(&self) -> Option<String> {
        self.vm.image_identity().map(|id| to_hex(&id))
    }

    /// The root disk's identity (its manifest's id, in hex), which a snapshot
    /// names the disk it was taken against by.
    #[wasm_bindgen(js_name = diskIdentity)]
    #[must_use]
    pub fn disk_identity(&self) -> Option<String> {
        self.vm.disk_identity().map(|id| to_hex(&id))
    }

    /// What the overlay holds: 0 nothing, 1 only what a restore put there
    /// (so a snapshot may be restored over it), 2 the guest's own writes (or
    /// blocks of unknown origin: the user's), 255 without a disk.
    #[wasm_bindgen(js_name = overlayState)]
    #[must_use]
    pub fn overlay_state(&self) -> u8 {
        match self.vm.overlay_state() {
            Some(OverlayState::Empty) => 0,
            Some(OverlayState::Imported) => 1,
            Some(OverlayState::Used) => 2,
            None => 255,
        }
    }

    /// Empties an overlay that holds only what a restore put there, so a
    /// cold boot starts from the base image. Refuses the user's.
    ///
    /// # Errors
    /// Returns a message if the overlay is the guest's or storage fails.
    #[wasm_bindgen(js_name = discardImportedOverlay)]
    pub fn discard_imported_overlay(&mut self) -> Result<(), String> {
        self.vm.discard_imported_overlay()
    }

    /// Restores a snapshot instead of booting (see [`Vm::restore`]). `check`
    /// is how RAM is proved first: 0 decode every frame twice, 1 keep what the
    /// first pass decoded up to `retain_mib` MiB, 2 do not decode first (the
    /// caller has verified the file's hash); `scan_ram` clears RAM page by
    /// page although it is fresh (6a's behaviour, for the benchmark). Returns the time each step
    /// finished, in milliseconds since the call began: `[layout checked, RAM
    /// checked, overlay imported, state applied, RAM written]`.
    ///
    /// # Errors
    /// Returns `"<kind>|<message>"`, kind being `identity`, `disk`, `layout`,
    /// `overlay-in-use`, `damaged` or `storage`. If the overlay or the machine
    /// may have been changed the caller must discard this machine and boot a
    /// fresh one.
    pub fn restore(
        &mut self,
        snapshot: &[u8],
        check: u8,
        retain_mib: u32,
        scan_ram: bool,
    ) -> Result<Vec<f64>, String> {
        let how = match check {
            0 => RamCheck::TwoPass,
            1 => RamCheck::Retain((retain_mib as usize) << 20),
            _ => RamCheck::Skip,
        };
        let begun = now();
        let mut marks = Vec::with_capacity(5);
        self.vm
            .restore(snapshot, how, scan_ram, &mut |_: Phase| {
                // Each phase ends a step, and they come in the order the
                // doc comment lists.
                marks.push(now() - begun);
            })
            .map_err(|e| format!("{}|{}", e.kind.name(), e.message))?;
        Ok(marks)
    }

    /// Asks the guest's agent to reseed the kernel's generator with
    /// `entropy` (32 to 512 bytes from the browser's CSPRNG). Run the
    /// machine and call [`WebVm::poll_agent`] until it says `Reseeded`.
    ///
    /// # Errors
    /// Returns a message if the entropy is the wrong size or the channel is full.
    #[wasm_bindgen(js_name = beginReseed)]
    pub fn begin_reseed(&mut self, entropy: &[u8]) -> Result<(), String> {
        self.vm.begin_reseed(entropy)
    }

    /// The next message from the guest's agent: 0 none, 1 `Ready`, 2 `Pong`,
    /// 3 `Reseeded` (bit 4 set if the kernel credited the entropy, bit 5 if
    /// its generator reseeded at once), 4 the agent refused a request (see
    /// [`WebVm::agent_error`]), 5 anything else, 6 `Started`, 7 `Output`,
    /// 8 `InputTaken`, 9 `SessionExited`, 10 a `Run` has ended, 11 `Done`.
    /// The ones with details leave them for [`WebVm::agent_id`],
    /// [`WebVm::agent_session`], [`WebVm::agent_status`],
    /// [`WebVm::agent_bytes`], [`WebVm::agent_data`] and [`WebVm::agent_errors`].
    #[wasm_bindgen(js_name = pollAgent)]
    pub fn poll_agent(&mut self) -> u32 {
        let mut last = Last::default();
        let code = match self.vm.poll_agent() {
            AgentEvent::None => 0,
            AgentEvent::Ready => 1,
            AgentEvent::Pong => 2,
            AgentEvent::Reseeded { credited, reseeded } => {
                3 | u32::from(credited) << 4 | u32::from(reseeded) << 5
            }
            AgentEvent::Failed { id, message } => {
                self.agent_error = message;
                last.id = id;
                4
            }
            AgentEvent::Started { id, session } => {
                last.id = id;
                last.session = session;
                6
            }
            AgentEvent::Output { session, data } => {
                last.session = session;
                last.data = data;
                7
            }
            AgentEvent::InputTaken { session, bytes } => {
                last.session = session;
                last.bytes = bytes;
                8
            }
            AgentEvent::SessionExited { session, status } => {
                last.session = session;
                last.status = status;
                9
            }
            AgentEvent::Exited {
                id,
                status,
                stdout,
                stderr,
            } => {
                last.id = id;
                last.status = status;
                last.data = stdout;
                last.errors = stderr;
                10
            }
            AgentEvent::Done { id } => {
                last.id = id;
                11
            }
            AgentEvent::Other => 5,
        };
        if code != 0 {
            self.last = last;
        }
        code
    }

    /// What the agent said when it refused a request.
    #[wasm_bindgen(js_name = agentError)]
    #[must_use]
    pub fn agent_error(&self) -> String {
        self.agent_error.clone()
    }

    /// The request id of the last event that had one.
    #[wasm_bindgen(js_name = agentId)]
    #[must_use]
    pub fn agent_id(&self) -> u32 {
        self.last.id
    }

    /// The session of the last event that had one.
    #[wasm_bindgen(js_name = agentSession)]
    #[must_use]
    pub fn agent_session(&self) -> u32 {
        self.last.session
    }

    /// The exit status of the last `Run` or session that ended.
    #[wasm_bindgen(js_name = agentStatus)]
    #[must_use]
    pub fn agent_status(&self) -> i32 {
        self.last.status
    }

    /// The bytes of input the agent took, for `InputTaken`.
    #[wasm_bindgen(js_name = agentBytes)]
    #[must_use]
    pub fn agent_bytes(&self) -> u32 {
        self.last.bytes
    }

    /// A session's output, or a command's standard output.
    #[wasm_bindgen(js_name = agentData)]
    #[must_use]
    pub fn agent_data(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.last.data)
    }

    /// A command's standard error.
    #[wasm_bindgen(js_name = agentErrors)]
    #[must_use]
    pub fn agent_errors(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.last.errors)
    }

    /// Turns networking on (see `Vm::net_start`). `extra` is more allow-list
    /// rules, for a development page's tests; `seed` is any number.
    ///
    /// # Errors
    /// A message if `extra` is not rules.
    #[wasm_bindgen(js_name = netStart)]
    pub fn net_start(&mut self, extra: &str, seed: f64, now_ms: f64) -> Result<(), String> {
        self.vm.net_start(extra, seed as u64, now_ms as u64)
    }

    /// The relay's transport is open; its `Hello` is awaited.
    #[wasm_bindgen(js_name = netConnecting)]
    pub fn net_connecting(&mut self) {
        self.vm.net_connecting();
    }

    /// The relay's transport is gone.
    #[wasm_bindgen(js_name = netClosed)]
    pub fn net_closed(&mut self) {
        self.vm.net_closed();
    }

    /// One message from the relay.
    ///
    /// # Errors
    /// A message if the relay broke the protocol: close the transport.
    #[wasm_bindgen(js_name = netMessage)]
    pub fn net_message(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.vm.net_message(bytes)
    }

    /// Runs the stack and moves frames between it and the guest.
    #[wasm_bindgen(js_name = netPump)]
    pub fn net_pump(&mut self, now_ms: f64) -> bool {
        self.vm.net_pump(now_ms as u64)
    }

    /// What the stack has for the relay: each message after a `u32` length.
    #[wasm_bindgen(js_name = netTake)]
    pub fn net_take(&mut self) -> Vec<u8> {
        self.vm.net_take()
    }

    /// 0 with no relay, 1 awaiting its `Hello`, 2 up.
    #[wasm_bindgen(js_name = netState)]
    pub fn net_state(&self) -> u32 {
        self.vm.net_state()
    }

    /// Milliseconds until the stack needs to run again, or -1.
    #[wasm_bindgen(js_name = netPollDelay)]
    #[allow(clippy::cast_precision_loss)] // a delay in milliseconds
    pub fn net_poll_delay(&mut self, now_ms: f64) -> f64 {
        self.vm
            .net_poll_delay(now_ms as u64)
            .map_or(-1.0, |ms| ms as f64)
    }

    /// Runs a command in the guest (`Run`, answered with event 10). `argv`
    /// is the arguments joined by NUL bytes.
    ///
    /// # Errors
    /// Returns a message if the channel is full.
    #[wasm_bindgen(js_name = agentRun)]
    pub fn agent_run(&mut self, id: u32, argv: &str, timeout_ms: u32) -> Result<(), String> {
        self.vm.agent_send(&Request::Run {
            id,
            argv: argv.split('\0').map(str::to_owned).collect(),
            timeout_ms,
        })
    }

    /// Starts the container `name` from the bundle at `bundle` as a session
    /// (`Container`, answered with event 6).
    ///
    /// # Errors
    /// Returns a message if the channel is full.
    #[wasm_bindgen(js_name = agentContainer)]
    pub fn agent_container(
        &mut self,
        id: u32,
        name: &str,
        bundle: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(), String> {
        self.vm.agent_send(&Request::Container {
            id,
            name: name.to_owned(),
            bundle: bundle.to_owned(),
            rows,
            cols,
        })
    }

    /// Types `data` into a session (`Input`; the agent answers with event 8
    /// when it has written it). The caller keeps within the 64 KiB window.
    ///
    /// # Errors
    /// Returns a message if the channel is full.
    #[wasm_bindgen(js_name = agentInput)]
    pub fn agent_input(&mut self, id: u32, session: u32, data: &[u8]) -> Result<(), String> {
        self.vm.agent_send(&Request::Input {
            id,
            session,
            data: data.to_vec(),
        })
    }

    /// Tells the agent the host has taken `bytes` of a session's output.
    ///
    /// # Errors
    /// Returns a message if the channel is full.
    #[wasm_bindgen(js_name = agentOutputTaken)]
    pub fn agent_output_taken(&mut self, session: u32, bytes: u32) -> Result<(), String> {
        self.vm.agent_send(&Request::OutputTaken { session, bytes })
    }

    /// Sets a session's terminal size.
    ///
    /// # Errors
    /// Returns a message if the channel is full.
    #[wasm_bindgen(js_name = agentResize)]
    pub fn agent_resize(
        &mut self,
        id: u32,
        session: u32,
        rows: u16,
        cols: u16,
    ) -> Result<(), String> {
        self.vm.agent_send(&Request::Resize {
            id,
            session,
            rows,
            cols,
        })
    }

    /// Sends signal `signal` to a session's program.
    ///
    /// # Errors
    /// Returns a message if the channel is full.
    #[wasm_bindgen(js_name = agentSignal)]
    pub fn agent_signal(&mut self, id: u32, session: u32, signal: u32) -> Result<(), String> {
        self.vm.agent_send(&Request::Signal {
            id,
            session,
            signal,
        })
    }

    /// Runs `crun kill NAME SIGNAL` (answered with event 10).
    ///
    /// # Errors
    /// Returns a message if the channel is full.
    #[wasm_bindgen(js_name = agentContainerKill)]
    pub fn agent_container_kill(&mut self, id: u32, name: &str, signal: u32) -> Result<(), String> {
        self.vm.agent_send(&Request::ContainerKill {
            id,
            name: name.to_owned(),
            signal,
        })
    }

    /// The indices of the base-image chunks to fetch now, each at most once.
    /// The guest's waiting disk requests resume as they are supplied.
    #[wasm_bindgen(js_name = takeWantedChunks)]
    pub fn take_wanted_chunks(&mut self, disk: u8) -> Vec<u32> {
        // Chunk counts are far below 2^32.
        #[allow(clippy::cast_possible_truncation)]
        let indices = self
            .vm
            .take_wanted_chunks(which(disk))
            .into_iter()
            .map(|i| i as u32);
        indices.collect()
    }

    /// Hands over a fetched chunk. Its SHA-256 is checked against the
    /// manifest before it is used or cached.
    ///
    /// # Errors
    /// Returns a message if it does not match, or cannot be cached.
    #[wasm_bindgen(js_name = supplyChunk)]
    pub fn supply_chunk(&mut self, disk: u8, index: u32, bytes: &[u8]) -> Result<(), String> {
        self.vm.supply_chunk(which(disk), index as usize, bytes)
    }

    /// Releases a chunk that could not be fetched.
    #[wasm_bindgen(js_name = giveUpChunk)]
    pub fn give_up_chunk(&mut self, disk: u8, index: u32) {
        self.vm.give_up_chunk(which(disk), index as usize);
    }

    /// The name chunk `index` is served under: its SHA-256 in hex.
    #[wasm_bindgen(js_name = chunkName)]
    #[must_use]
    pub fn chunk_name(&self, disk: u8, index: u32) -> Option<String> {
        self.vm.chunk_name(which(disk), index as usize)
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
    pub fn persist_disk(&mut self, disk: u8) -> Result<(), String> {
        self.vm.persist_disk(which(disk))
    }

    /// `[chunks cached, chunks fetched this session, chunks with data,
    /// overlay bytes, chunks outstanding]`, or empty without a disk.
    #[wasm_bindgen(js_name = diskStats)]
    #[must_use]
    pub fn disk_stats(&self, disk: u8) -> Vec<f64> {
        #[allow(clippy::cast_precision_loss)] // counts, and bytes below 2^53
        self.vm
            .disk_stats(which(disk))
            .map_or_else(Vec::new, |(s, out)| {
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
