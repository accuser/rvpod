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
 * the numbering in `schedule.ts` must match it (a Rust test checks).
 */

import init, { lastPanic, WebVm } from "../pkg/rvpod_web.js";
import { ChunkFetcher } from "./disk.ts";
import { closeFiles, installFiles, openDiskFiles } from "./opfs.ts";
import type {
  DiskInfo,
  ExitReason,
  FromWorker,
  Opening,
  StartMessage,
  Stats,
  ToWorker,
} from "./protocol.ts";
import { probeTimedWaits, Ring, setProbeResult, timedWaitsMode } from "./ring.ts";
import { afterSlice, OutputWindow, Status } from "./schedule.ts";

/** How long one slice should take, in milliseconds of wall time. */
const TARGET_SLICE_MS = 4;
const MIN_SLICE_STEPS = 20_000;
const MAX_SLICE_STEPS = 4_000_000;
const STATS_INTERVAL_MS = 500;
/** Output sent by message and not yet taken by the page, at most (the ring's size). */
const OUTPUT_WINDOW_BYTES = 256 * 1024;
/** Slices to run before the crash test hook panics. */
const CRASH_AFTER_SLICES = 3;

/** The codes `WebVm.attachDisk` returns, two bits each. */
const OPENINGS: Opening[] = ["resumed", "created", "new-image", "damaged"];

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
/** Flow control for output sent by message. */
const outputWindow = new OutputWindow(OUTPUT_WINDOW_BYTES);
let crashForTesting = false;
let exitPosted = false;
/** Fetches the root disk's chunks, if the machine has a disk. */
let fetcher: ChunkFetcher | undefined;
/** Something happened (a chunk arrived) since the last slice began: do not sleep through it. */
let kicked = false;
/** Why the disk stopped the machine, if it did. */
let diskFailure: string | undefined;
/** The machine, for a flush request that arrives between slices. */
let liveVm: WebVm | undefined;
let currentStats: (() => Stats) | undefined;

function post(message: FromWorker, transfer: Transferable[] = []): void {
  scope.postMessage(message, transfer);
}

/** Tells the page the machine is finished. Only the first call counts. */
function postExit(reason: ExitReason, message?: string, stats?: Stats): void {
  if (exitPosted) return;
  exitPosted = true;
  post({ type: "exit", reason, message, stats });
}

// Backstops: whatever escapes, the page must hear about it instead of
// waiting on a worker that has silently died.
scope.onerror = (event) => {
  postExit("error", `the worker failed: ${typeof event === "string" ? event : event.message}`);
};
scope.onunhandledrejection = (event) => {
  postExit("error", `the worker failed: ${String(event.reason)}`);
};

scope.onmessage = (event: MessageEvent<ToWorker>) => {
  const message = event.data;
  switch (message.type) {
    case "start":
      void boot(message).then((vm) => vm && supervise(vm));
      break;
    case "probe":
      // This worker exists only to run the probe on an idle event loop.
      if (message.withoutWaitAsync) Reflect.deleteProperty(Atomics, "waitAsync");
      void probeTimedWaits().then(() => post({ type: "waits", mode: timedWaitsMode() }));
      break;
    case "probed":
      // Until this arrives, timed sleeps use the fallback.
      setProbeResult(message.ok);
      break;
    case "ack":
      outputWindow.acked(message.bytes);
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
    case "flush":
      // Best effort: the page is being hidden and the tab may be closed next.
      try {
        liveVm?.flushDisk();
      } catch {
        // The guest's own flushes are what its data rests on.
      }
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
  if (stopping || hasInput() || kicked) return Promise.resolve();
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
      // No timed `waitAsync` here (older Firefox, or WebKit): ask the page for a wake-up message,
      // then look once more in case input landed before the flag was set.
      inputRing.setSleeping(true);
      if (inputRing.available() > 0) done();
    }
  });
}

/** Moves any waiting keystrokes into the guest's console; says whether there were any. */
function deliverInput(vm: WebVm): boolean {
  let delivered = false;
  if (inputRing) {
    const bytes = inputRing.read();
    if (bytes.length > 0) {
      vm.consoleInput(bytes);
      delivered = true;
    }
  }
  for (const bytes of messageInput.splice(0)) {
    vm.consoleInput(bytes);
    delivered = true;
  }
  return delivered;
}

/**
 * Sends guest output to the page, keeping what the page cannot take yet: the
 * ring is full, or (without a ring) too much is unacknowledged.
 */
function deliverOutput(vm: WebVm): void {
  const fresh = vm.takeOutput();
  let bytes = fresh;
  if (pendingOutput) {
    bytes = new Uint8Array(pendingOutput.length + fresh.length);
    bytes.set(pendingOutput);
    bytes.set(fresh, pendingOutput.length);
  }
  if (bytes.length === 0) return;
  if (outputRing) {
    const written = outputRing.write(bytes);
    pendingOutput = written < bytes.length ? bytes.subarray(written) : undefined;
  } else if (outputWindow.canSend()) {
    outputWindow.sent(bytes.length);
    pendingOutput = undefined;
    post({ type: "output", data: bytes }, [bytes.buffer]);
  } else {
    pendingOutput = bytes;
  }
}

/** Waits until the page has drained enough output, so a chatty guest cannot outrun it. */
async function drainPendingOutput(vm: WebVm): Promise<void> {
  while (pendingOutput && !stopping) {
    await (outputRing?.waitForSpace(5) ?? new Promise((resolve) => setTimeout(resolve, 2)));
    deliverOutput(vm);
  }
}

/**
 * Loads the module and boots the guest. Kept apart from the run loop so the
 * start message, and with it the kernel and initramfs buffers (tens of MB),
 * is out of scope once the guest has them. Returns `undefined` after
 * reporting a failure.
 */
async function boot(message: StartMessage): Promise<WebVm | undefined> {
  const begun = performance.now();
  let vm: WebVm;
  let diskInfo: DiskInfo | undefined;
  try {
    if (message.withoutWaitAsync) Reflect.deleteProperty(Atomics, "waitAsync");
    crashForTesting = message.crashForTesting === true;
    await init({ module_or_path: message.wasmUrl });
    if (message.rings) {
      inputRing = new Ring(message.rings.input);
      outputRing = new Ring(message.rings.output);
    }
    // Every file the disk needs is opened now, before the machine exists:
    // opening is asynchronous, and the machine's disk is synchronous.
    const spec = message.disk;
    const files = spec
      ? (installFiles(), await openDiskFiles(spec.machine, spec.name, spec.reset === true))
      : undefined;
    vm = new WebVm(message.ramMiB);
    if (spec && files) {
      const flags = vm.attachDisk(
        new Uint8Array(spec.manifest),
        files.cacheData,
        files.cacheMap,
        files.overlayData,
        files.overlayMap,
      );
      diskInfo = {
        overlay: OPENINGS[flags & 3] ?? "damaged",
        cache: OPENINGS[(flags >> 2) & 3] ?? "damaged",
        cleared: spec.reset === true,
      };
      fetcher = new ChunkFetcher(vm, spec.chunkBaseUrl, {
        progress: () => {
          kicked = true;
          wake?.();
          // The page's counters follow the fetches, a few times a second.
          if (fetcher?.due(250) && currentStats) post({ type: "stats", stats: currentStats() });
        },
        fatal: (message) => {
          diskFailure ??= message;
          stopping = true;
          wake?.();
        },
      }, spec.fetchTimeoutMs);
    }
    vm.boot(
      new Uint8Array(message.kernel),
      message.initrd ? new Uint8Array(message.initrd) : new Uint8Array(0),
      message.cmdline,
    );
  } catch (error) {
    closeFiles();
    // These two have messages written for the person at the page.
    const plain =
      error instanceof Error && (error.name === "DiskInUseError" || error.name === "StorageUnavailableError");
    const why = plain ? (error as Error).message : String(error);
    postExit("error", `could not start: ${why}`);
    return undefined;
  }
  liveVm = vm;
  post({ type: "started", bootMs: performance.now() - begun, disk: diskInfo });
  return vm;
}

/** The outcome of a run. */
interface Finish {
  reason: ExitReason;
  message?: string;
}

/**
 * Runs the machine and always ends by telling the page. A panic in the wasm
 * (the build aborts on panic, so it arrives as a `RuntimeError`) is caught
 * here and reported as a crash, with whatever output the guest had produced
 * and the last stats.
 */
async function supervise(vm: WebVm): Promise<void> {
  const startedAt = performance.now();
  const progress = { busyMs: 0 };
  const stats = (): Stats => ({
    instret: vm.instret(),
    wallMs: performance.now() - startedAt,
    busyMs: progress.busyMs,
    guestSeconds: vm.guestSeconds(),
    disk: fetcher?.stats(),
  });
  currentStats = stats;
  let finish: Finish;
  try {
    finish = await runLoop(vm, progress, stats);
  } catch (error) {
    let detail = String(error);
    try {
      const panic = lastPanic();
      if (panic) detail = `${panic} (${detail})`;
    } catch {
      // The instance is unusable; the original error will have to do.
    }
    finish = { reason: "error", message: `the machine crashed: ${detail}` };
  }
  if (diskFailure) finish = { reason: "error", message: diskFailure };

  // The last output (the shutdown messages, or what came before a crash)
  // matters most: give the page a moment to take it.
  try {
    deliverOutput(vm);
    const deadline = performance.now() + 1000;
    while (pendingOutput && performance.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 5));
      deliverOutput(vm);
    }
  } catch {
    // After a crash there may be nothing left to take.
  }
  let last: Stats | undefined;
  try {
    last = stats();
  } catch {
    // As above.
  }
  // Whatever the guest wrote is already in the overlay file; this makes it
  // durable, as far as it can be, and releases the files for the next boot.
  fetcher?.close();
  liveVm = undefined;
  if (!diskFailure) {
    try {
      vm.flushDisk();
    } catch {
      // As above.
    }
  }
  try {
    vm.free();
  } catch {
    // As above.
  }
  closeFiles();
  postExit(finish.reason, finish.message, last);
}

async function runLoop(
  vm: WebVm,
  progress: { busyMs: number },
  stats: () => Stats,
): Promise<Finish> {
  let steps = 100_000;
  let slices = 0;
  let nextStats = performance.now() + STATS_INTERVAL_MS;
  let finish: Finish = { reason: "stopped" };

  while (!stopping) {
    if (crashForTesting && ++slices === CRASH_AFTER_SLICES) vm.panicForTesting();
    kicked = false;
    const before = performance.now();
    const status = vm.run(steps);
    const took = performance.now() - before;
    // Chunks the guest's disk requests are waiting for: fetch them. The
    // guest carries on (or idles) meanwhile, and a chunk's arrival wakes us.
    fetcher?.pump();
    const storageError = fetcher ? vm.diskError() : undefined;
    if (storageError) {
      diskFailure ??= `the disk's storage failed: ${storageError}`;
      break;
    }
    progress.busyMs += took;
    if (status === Status.Slice) {
      // Aim for TARGET_SLICE_MS, changing by at most a factor of two a time
      // so one slow slice (a page fault, a GC) does not swing the size.
      const scale = Math.min(2, Math.max(0.5, TARGET_SLICE_MS / Math.max(took, 0.05)));
      steps = Math.min(MAX_SLICE_STEPS, Math.max(MIN_SLICE_STEPS, Math.round(steps * scale)));
    }

    deliverOutput(vm);
    const delivered = deliverInput(vm);

    const waitMs = status === Status.Waiting ? vm.waitMs() : 0;
    const action = afterSlice(status, delivered, waitMs);
    if (action.kind === "stop") {
      finish = { reason: action.reason, message: action.reason === "error" ? vm.error() : undefined };
      break;
    }
    await drainPendingOutput(vm);
    if (action.kind === "sleep") {
      // Sleep to the guest's next timer deadline, or until input arrives;
      // then move the guest clock by the time really waited. Rust rounds it
      // up to whole ticks and caps it at the deadline, so a full wait costs
      // no extra round trip and a late wake cannot skip a timer.
      const waitStart = performance.now();
      await sleep(action.ms);
      if (status === Status.Waiting) vm.advanceTime(performance.now() - waitStart);
      deliverInput(vm);
    } else {
      await yieldNow();
    }

    const now = performance.now();
    if (now >= nextStats) {
      nextStats = now + STATS_INTERVAL_MS;
      post({ type: "stats", stats: stats() });
    }
  }
  return finish;
}
