//! rvpod in the browser.
//!
//! The page runs the machine in a dedicated Web Worker, which owns guest
//! RAM. This crate is the thin layer between that worker and
//! [`rvpod_machine::Machine`]: it builds and boots the machine, runs it in
//! slices and reports how each slice ended. The worker's TypeScript
//! (`web/src/worker.ts`) decides *when* to run: it sizes slices to a few
//! milliseconds, sleeps through [`Status::Waiting`], moves console bytes
//! through ring buffers and yields to its event loop between slices. Keeping
//! the machine logic here and the scheduling there means the Rust side is
//! the single source of truth for what the hart does, and the JS side never
//! needs to know what an `Outcome` means beyond the codes below.
//!
//! [`Vm`] is plain Rust and builds (and is tested) on every target. The
//! wasm-bindgen wrapper around it, `WebVm`, exists only for
//! `wasm32-unknown-unknown`: WASI targets are `wasm32` too, so the gate also
//! requires there to be no operating system.

use rvpod_devices::virtio::{Entropy, Rng};
use rvpod_machine::{LinuxImage, Machine, Outcome, Reset, TIMEBASE_HZ};

/// How a slice of the machine ended, as a small code the worker can switch on.
///
/// The discriminants are part of the interface with `web/src/schedule.ts`
/// (`Status` there). A test below checks that the two agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    /// The slice used its whole step budget. Run again.
    Slice = 0,
    /// The guest is in `WFI` and the next timer deadline is
    /// [`Vm::wait_ticks`] away. Wait that long (or for input), then call
    /// [`Vm::advance_time`].
    Waiting = 1,
    /// The guest is in `WFI` and only console input can wake it.
    Idle = 2,
    /// The guest shut down.
    Shutdown = 3,
    /// The guest asked to reboot. The page treats this as a stop: the
    /// machine does not restart itself.
    Reboot = 4,
    /// Something went wrong; see [`Vm::error`].
    Error = 5,
}

/// Converts guest ticks to milliseconds of real time.
#[must_use]
pub fn ticks_to_ms(ticks: u64) -> f64 {
    #[allow(clippy::cast_precision_loss)] // sub-tick precision is irrelevant
    let ticks = ticks as f64;
    ticks * 1000.0 / f64::from(TIMEBASE_HZ)
}

/// Converts `ms` of real waiting into guest ticks, never more than `max`.
///
/// Rounds up: a wait that lasted the whole of [`ticks_to_ms`]`(max)` must
/// come back as exactly `max`. Truncating would give `max - 1` and cost
/// an extra `Waiting { ticks: 1 }` round trip on every wait. The cap stops
/// the rounding, and a late wake, from skipping past a timer.
#[must_use]
pub fn wait_ticks_for(ms: f64, max: u64) -> u64 {
    // Saturating casts: a negative or NaN wait is no wait at all.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ticks = (ms.max(0.0) * f64::from(TIMEBASE_HZ) / 1000.0).ceil() as u64;
    ticks.min(max)
}

/// A booted (or bootable) machine and the last slice's details.
pub struct Vm {
    machine: Machine,
    wait_ticks: u64,
    error: String,
}

impl core::fmt::Debug for Vm {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Vm")
            .field("instret", &self.machine.hart.instret)
            .finish_non_exhaustive()
    }
}

impl Vm {
    /// Makes a machine with `ram_mib` MiB of RAM and, if `entropy` is given,
    /// a virtio-rng device fed from it.
    ///
    /// # Errors
    /// Returns a message if the device cannot be attached.
    pub fn new(ram_mib: u32, entropy: Option<Box<dyn Entropy + Send>>) -> Result<Self, String> {
        let mut machine = Machine::new((ram_mib as usize) << 20);
        // Sleep through idle time instead of skipping it, as the native
        // runner does: an idle guest then costs no host CPU, and its clock
        // keeps pace with the wall clock.
        machine.pace_idle = true;
        if let Some(source) = entropy {
            machine
                .add_virtio(Box::new(Rng::new(source)))
                .map_err(|e| e.to_string())?;
        }
        Ok(Self {
            machine,
            wait_ticks: 0,
            error: String::new(),
        })
    }

    /// Loads the kernel (and initramfs, if any) and points the hart at it.
    ///
    /// # Errors
    /// Returns a message if the kernel is not a Linux `Image` or does not fit.
    pub fn boot(
        &mut self,
        kernel: &[u8],
        initrd: Option<&[u8]>,
        cmdline: &str,
    ) -> Result<(), String> {
        self.machine
            .boot_linux(&LinuxImage {
                kernel,
                initrd,
                cmdline,
            })
            .map_err(|e| format!("cannot boot the kernel: {e}"))
    }

    /// Runs for at most `max_steps` steps and says how that ended.
    pub fn run(&mut self, max_steps: u64) -> Status {
        let outcome = self.machine.run(max_steps, |_| {});
        self.classify(outcome)
    }

    /// Turns an [`Outcome`] into a [`Status`], recording the wait or the
    /// error for the getters.
    fn classify(&mut self, outcome: Outcome) -> Status {
        match outcome {
            Outcome::StepLimit => Status::Slice,
            Outcome::Idle => Status::Idle,
            Outcome::Waiting { ticks } => {
                self.wait_ticks = ticks;
                Status::Waiting
            }
            Outcome::Reset(Reset::Shutdown) => Status::Shutdown,
            Outcome::Reset(Reset::ColdReboot | Reset::WarmReboot) => Status::Reboot,
            other => {
                self.error = format!("stopped: {other:?} at pc {:#018x}", self.machine.hart.pc);
                Status::Error
            }
        }
    }

    /// Ticks until the guest's next timer deadline, after [`Status::Waiting`].
    #[must_use]
    pub fn wait_ticks(&self) -> u64 {
        self.wait_ticks
    }

    /// Why the last slice returned [`Status::Error`] (or a boot failed).
    #[must_use]
    pub fn error(&self) -> &str {
        &self.error
    }

    /// Moves the guest clock forward by `ticks` after the host waited.
    pub fn advance_time(&mut self, ticks: u64) {
        self.machine.advance_time(ticks);
    }

    /// Takes what the guest has written to its console since the last call.
    pub fn take_output(&mut self) -> Vec<u8> {
        self.machine.console_output()
    }

    /// Queues bytes for the guest to read from its console.
    pub fn console_input(&mut self, bytes: &[u8]) {
        self.machine.console_input(bytes);
    }

    /// Instructions retired so far.
    #[must_use]
    pub fn instret(&self) -> u64 {
        self.machine.hart.instret
    }

    /// The guest clock, in ticks of [`rvpod_machine::TIMEBASE_HZ`].
    #[must_use]
    pub fn time(&self) -> u64 {
        self.machine.time()
    }
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod web;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_map_to_statuses() {
        let mut vm = Vm::new(1, None).unwrap();
        assert_eq!(vm.classify(Outcome::StepLimit), Status::Slice);
        assert_eq!(vm.classify(Outcome::Idle), Status::Idle);
        assert_eq!(
            vm.classify(Outcome::Waiting { ticks: 1234 }),
            Status::Waiting
        );
        assert_eq!(vm.wait_ticks(), 1234);
        assert_eq!(
            vm.classify(Outcome::Reset(Reset::Shutdown)),
            Status::Shutdown
        );
        assert_eq!(
            vm.classify(Outcome::Reset(Reset::WarmReboot)),
            Status::Reboot
        );
        assert_eq!(vm.classify(Outcome::Exited { code: 0 }), Status::Error);
        assert!(vm.error().contains("pc 0x"));
    }

    #[test]
    fn refuses_something_that_is_not_a_kernel() {
        let mut vm = Vm::new(1, None).unwrap();
        assert!(vm.boot(&[0; 16], None, "").is_err());
    }

    /// The TypeScript copy of the status codes must match these.
    #[test]
    fn status_codes_match_the_typescript_table() {
        let source = include_str!("../../../web/src/schedule.ts");
        // Exhaustive, so adding a variant forces this table to grow.
        let name = |status: Status| match status {
            Status::Slice => "Slice",
            Status::Waiting => "Waiting",
            Status::Idle => "Idle",
            Status::Shutdown => "Shutdown",
            Status::Reboot => "Reboot",
            Status::Error => "Error",
        };
        for status in [
            Status::Slice,
            Status::Waiting,
            Status::Idle,
            Status::Shutdown,
            Status::Reboot,
            Status::Error,
        ] {
            let entry = format!("  {}: {},", name(status), status as u8);
            assert!(
                source.contains(&entry),
                "web/src/schedule.ts lacks `{}`",
                entry.trim()
            );
        }
    }

    #[test]
    fn a_full_wait_advances_exactly_the_deadline() {
        // Whatever the tick count, waiting its whole duration yields all of it.
        for ticks in [1, 2, 3, 99, 12_345, 99_999, 1_000_001, 123_456_789] {
            assert_eq!(wait_ticks_for(ticks_to_ms(ticks), ticks), ticks, "{ticks}");
        }
    }

    #[test]
    fn waits_are_capped_and_never_negative() {
        assert_eq!(wait_ticks_for(1e9, 500), 500);
        assert_eq!(wait_ticks_for(0.0, 500), 0);
        assert_eq!(wait_ticks_for(-3.0, 500), 0);
        assert_eq!(wait_ticks_for(f64::NAN, 500), 0);
        // A short wake advances by about the time waited, rounded up.
        assert_eq!(wait_ticks_for(0.0001, 500), 1);
        assert_eq!(wait_ticks_for(1.0, 1_000_000), 10_000);
    }

    #[test]
    fn timebase_is_ten_megahertz() {
        // The worker converts ticks to milliseconds with this figure.
        assert_eq!(TIMEBASE_HZ, 10_000_000);
    }
}
