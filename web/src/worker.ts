/**
 * The machine's run loop, in a dedicated Web Worker.
 *
 * The worker owns guest RAM (inside the wasm instance). It runs the
 * interpreter in slices of a few milliseconds and, between slices, yields to
 * its event loop so that control messages (stop, input, wake-ups) are
 * handled. It never blocks: sleeping is `Atomics.waitAsync` or `setTimeout`,
 * not `Atomics.wait`, because a blocked worker cannot hear `stop`.
 *
 * What each slice's outcome means lives in Rust (`rvpod-web`'s `Status`);
 * the numbering here must match it.
 */

import init, { WebVm } from "../pkg/rvpod_web.js";
import type { ExitReason, FromWorker, StartMessage, Stats, ToWorker } from "./protocol.ts";
import { Ring } from "./ring.ts";

/** Mirrors `rvpod_web::Status`. */
const enum Status {
  Slice = 0,
  Waiting = 1,
  Idle = 2,
  Shutdown = 3,
  Reboot = 4,
  Error = 5,
}

/** How long one slice should take, in milliseconds of wall time. */
const TARGET_SLICE_MS = 4;
const MIN_SLICE_STEPS = 20_000;
const MAX_SLICE_STEPS = 4_000_000;
const STATS_INTERVAL_MS = 500;

const scope = self as unknown as DedicatedWorkerGlobalScope;

let stopping = false;
/** Resolves the current sleep early, if the worker is asleep. */
let wake: (() => void) | null = null;
/** Keystrokes that arrived by message. */
const messageInput: Uint8Array[] = [];
let inputRing: Ring | undefined;
let outputRing: Ring | undefined;
/** Guest output not yet delivered: the ring was full. */
let pendingOutput: Uint8Array | undefined;

function post(message: FromWorker, transfer: Transferable[] = []): void {
  scope.postMessage(message, transfer);
}

scope.onmessage = (event: MessageEvent<ToWorker>) => {
  const message = event.data;
  switch (message.type) {
    case "start":
      void start(message);
      break;
    case "stop":
      stopping = true;
      wake?.();
      break;
    case "input":
      messageInput.push(message.data);
      wake?.();
      break;
    case "wake":
      wake?.();
      break;
  }
};

/** Yields to the event loop without the clamping `setTimeout` suffers. */
const yieldChannel = new MessageChannel();
function yieldNow(): Promise<void> {
  return new Promise((resolve) => {
    yieldChannel.port1.onmessage = () => resolve();
    yieldChannel.port2.postMessage(null);
  });
}

function hasInput(): boolean {
  return messageInput.length > 0 || (inputRing?.available() ?? 0) > 0;
}

/** Sleeps for at most `ms` (for ever if `null`), waking early for input or a stop. */
function sleep(ms: number | null): Promise<void> {
  if (stopping || hasInput()) return Promise.resolve();
  return new Promise((resolve) => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let settled = false;
    // Several things can end a sleep (input, the timeout, a stop), and a
    // `waitAsync` promise can outlive it: only the first counts.
    const done = () => {
      if (settled) return;
      settled = true;
      if (timer !== undefined) clearTimeout(timer);
      wake = null;
      inputRing?.setSleeping(false);
      resolve();
    };
    wake = done;
    const waiting = inputRing?.waitForData(ms ?? Infinity);
    if (waiting) {
      void waiting.then(done);
      return;
    }
    if (ms !== null) timer = setTimeout(done, ms);
    if (inputRing) {
      // No `waitAsync` here (Firefox): ask the page for a wake-up message,
      // then look once more in case input landed before the flag was set.
      inputRing.setSleeping(true);
      if (inputRing.available() > 0) done();
    }
  });
}

/** Moves any waiting keystrokes into the guest's console. */
function deliverInput(vm: WebVm): void {
  if (inputRing) {
    const bytes = inputRing.read();
    if (bytes.length > 0) vm.consoleInput(bytes);
  }
  for (const bytes of messageInput.splice(0)) vm.consoleInput(bytes);
}

/** Sends guest output to the page, keeping what does not fit for later. */
function deliverOutput(vm: WebVm): void {
  const fresh = vm.takeOutput();
  if (!outputRing) {
    if (fresh.length > 0) post({ type: "output", data: fresh }, [fresh.buffer]);
    return;
  }
  let bytes = fresh;
  if (pendingOutput) {
    bytes = new Uint8Array(pendingOutput.length + fresh.length);
    bytes.set(pendingOutput);
    bytes.set(fresh, pendingOutput.length);
  }
  const written = bytes.length > 0 ? outputRing.write(bytes) : 0;
  pendingOutput = written < bytes.length ? bytes.subarray(written) : undefined;
}

/** Waits until the page has drained enough output, so a chatty guest cannot outrun it. */
async function drainPendingOutput(vm: WebVm): Promise<void> {
  while (pendingOutput && !stopping) {
    await (outputRing?.waitForSpace(5) ?? new Promise((resolve) => setTimeout(resolve, 2)));
    deliverOutput(vm);
  }
}

async function start(message: StartMessage): Promise<void> {
  const begun = performance.now();
  let vm: WebVm | undefined;
  try {
    if (message.withoutWaitAsync) Reflect.deleteProperty(Atomics, "waitAsync");
    await init({ module_or_path: message.wasmUrl });
    if (message.rings) {
      inputRing = new Ring(message.rings.input);
      outputRing = new Ring(message.rings.output);
    }
    vm = new WebVm(message.ramMiB);
    vm.boot(
      new Uint8Array(message.kernel),
      message.initrd ? new Uint8Array(message.initrd) : new Uint8Array(0),
      message.cmdline,
    );
  } catch (error) {
    post({ type: "exit", reason: "error", message: `could not start: ${String(error)}` });
    return;
  }
  post({ type: "started", bootMs: performance.now() - begun });
  await runLoop(vm);
}

async function runLoop(vm: WebVm): Promise<void> {
  const startedAt = performance.now();
  let busyMs = 0;
  let steps = 100_000;
  let nextStats = startedAt + STATS_INTERVAL_MS;
  let reason: ExitReason = "stopped";
  let message: string | undefined;

  const stats = (): Stats => ({
    instret: vm.instret(),
    wallMs: performance.now() - startedAt,
    busyMs,
    guestSeconds: vm.guestSeconds(),
  });

  while (!stopping) {
    const before = performance.now();
    const status: Status = vm.run(steps);
    const took = performance.now() - before;
    busyMs += took;
    if (status === Status.Slice) {
      // Aim for TARGET_SLICE_MS, changing by at most a factor of two a time
      // so one slow slice (a page fault, a GC) does not swing the size.
      const scale = Math.min(2, Math.max(0.5, TARGET_SLICE_MS / Math.max(took, 0.05)));
      steps = Math.min(MAX_SLICE_STEPS, Math.max(MIN_SLICE_STEPS, Math.round(steps * scale)));
    }

    deliverOutput(vm);
    deliverInput(vm);

    if (status === Status.Waiting) {
      // Sleep to the guest's next timer deadline, or until input arrives;
      // then move the guest clock by the time really waited. Rust caps it
      // at the deadline, so a late wake cannot skip a timer.
      const waitMs = vm.waitMs();
      const waitStart = performance.now();
      await drainPendingOutput(vm);
      await sleep(waitMs);
      const waited = performance.now() - waitStart;
      vm.advanceTime(waited >= waitMs ? waitMs : waited);
      deliverInput(vm);
    } else if (status === Status.Idle) {
      await drainPendingOutput(vm);
      await sleep(null);
      deliverInput(vm);
    } else if (status === Status.Shutdown || status === Status.Reboot) {
      reason = status === Status.Shutdown ? "shutdown" : "reboot";
      break;
    } else if (status === Status.Error) {
      reason = "error";
      message = vm.error();
      break;
    } else {
      await drainPendingOutput(vm);
      await yieldNow();
    }

    const now = performance.now();
    if (now >= nextStats) {
      nextStats = now + STATS_INTERVAL_MS;
      post({ type: "stats", stats: stats() });
    }
  }

  // The last output (the shutdown messages) matters most: give the page a
  // moment to take it.
  deliverOutput(vm);
  const deadline = performance.now() + 1000;
  while (pendingOutput && performance.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 5));
    deliverOutput(vm);
  }
  post({ type: "exit", reason, message, stats: stats() });
  vm.free();
}
