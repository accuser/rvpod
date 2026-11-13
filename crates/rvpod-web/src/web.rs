//! The wasm-bindgen interface the Web Worker calls.
//!
//! Counts that can exceed 32 bits (instructions, ticks) cross the boundary
//! as `f64`: JavaScript numbers are exact up to 2^53, which is some years of
//! guest time at the interpreter's speed, and it avoids `BigInt`.

use std::cell::RefCell;

use rvpod_devices::virtio::Entropy;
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
