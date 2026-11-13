//! The wasm-bindgen interface the Web Worker calls.
//!
//! Counts that can exceed 32 bits (instructions, ticks) cross the boundary
//! as `f64`: JavaScript numbers are exact up to 2^53, which is some years of
//! guest time at the interpreter's speed, and it avoids `BigInt`.

use rvpod_devices::virtio::Entropy;
use wasm_bindgen::prelude::*;

use rvpod_machine::TIMEBASE_HZ;

use crate::{Status, Vm};

#[wasm_bindgen]
extern "C" {
    /// `crypto.getRandomValues`, which a worker has as a global. The glue
    /// copies the guest-side slice in and the result back out.
    #[wasm_bindgen(js_namespace = crypto, js_name = getRandomValues, catch)]
    fn get_random_values(buf: &mut [u8]) -> Result<JsValue, JsValue>;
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
        #[allow(clippy::cast_precision_loss)] // sub-tick precision is irrelevant
        let ticks = self.vm.wait_ticks() as f64;
        ticks * 1000.0 / f64::from(TIMEBASE_HZ)
    }

    /// Moves the guest clock forward by `ms` milliseconds of real waiting,
    /// capped at the deadline the last `Waiting` status reported, so a wake
    /// that comes late never skips past a timer.
    #[wasm_bindgen(js_name = advanceTime)]
    pub fn advance_time(&mut self, ms: f64) {
        let max = self.vm.wait_ticks();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let ticks = (ms.max(0.0) * f64::from(TIMEBASE_HZ) / 1000.0) as u64;
        self.vm.advance_time(ticks.min(max));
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
