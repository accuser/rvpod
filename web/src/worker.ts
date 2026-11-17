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

import { Network } from "./net.ts";
import init, { lastPanic, stateIdentity, WebVm } from "../pkg/rvpod_web.js";
import {
  type Adopted,
  type AgentLink,
  type AgentMessage,
  ChannelFull,
  ContainerRun,
  type ContainerSpec,
} from "./container.ts";
import { ChunkFetcher } from "./disk.ts";
import { cachedSnapshot, cacheSnapshot, closeFiles, installFiles, openDiskFiles, openImageFiles } from "./opfs.ts";
import type { DiskFileIds } from "./opfs.ts";
import type {
  BootReport,
  ColdReason,
  ContainerRequest,
  DiskInfo,
  DiskSpec,
  ExitReason,
  FromWorker,
  Opening,
  RamCheck,
  RestoreTimings,
  Reseed,
  SnapshotSpec,
  StartMessage,
  Stats,
  ToWorker,
} from "./protocol.ts";
import { probeTimedWaits, Ring, setProbeResult, timedWaitsMode } from "./ring.ts";
import { afterSlice, OutputWindow, Status } from "./schedule.ts";
import {
  coldNote,
  type Descriptor,
  hex,
  type Machine,
  parseDescriptor,
  ramCheckCode,
  reasonOfKind,
  refusal,
} from "./snapshot.ts";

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
let stopAfterRestore = false;
let trapDuringRestore = false;
let failReseed = false;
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
/** A cold-booted guest's agent has not said `Ready` yet: keep its channel read until it does. */
let watchAgent = false;
/** Fetches the image disk's chunks, if the machine has one. */
let imageFetcher: ChunkFetcher | undefined;
/** The agent is up and answering: a cold boot's `Ready` has come, or a restore's reseed has. */
let agentLive = false;
/** The container asked for, waiting for the agent. */
let wantedContainer: ContainerRequest | undefined;
/** A container the snapshot had started, until a run takes it over. */
let adopted: Adopted | undefined;
/**
 * What the agent said while no run was there to hear it (a restored machine's
 * container is running before the page has asked for it). The agent counts
 * the output it has sent and the page has not acknowledged, so dropping it
 * would leave its window short for good. Kept for the run, in order, with a
 * limit well above what a window of output or a session's few messages make.
 */
const unclaimed: AgentMessage[] = [];
const UNCLAIMED_LIMIT = 4096;
/** The container's conversation with the agent. */
let run: ContainerRun | undefined;
/** Something was sent to the agent since the last slice: the guest must run before it sleeps. */
let agentActivity = false;
/** The guest's network, if it has one. */
let network: Network | undefined;
/** The guest's clock is set (once, when the agent is up), because TLS needs the date. */
let clockSet = false;
/** The agent request id the clock's `date` uses (the container's are from 100). */
const CLOCK_ID = 2;

function post(message: FromWorker, transfer: Transferable[] = []): void {
  scope.postMessage(message, transfer);
}

/** Tells the page the machine is finished. Only the first call counts. */
function postExit(reason: ExitReason, message?: string, stats?: Stats, restoreTrap?: boolean): void {
  if (exitPosted) return;
  exitPosted = true;
  post({ type: "exit", reason, message, stats, restoreTrap });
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
    case "container":
      wantedContainer = message;
      wake?.();
      break;
    case "session-input":
      guard(() => run?.write(message.data));
      break;
    case "session-ack":
      guard(() => run?.acknowledge(message.bytes));
      break;
    case "session-resize":
      guard(() => run?.resize(message.rows, message.cols));
      break;
    case "session-signal":
      guard(() => run?.signal(message.signal));
      break;
    case "session-kill":
      guard(() => run?.kill());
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

/**
 * Does something that talks to the agent, and makes sure the guest gets to
 * run before the worker next sleeps. A failure (the channel is full) ends the
 * container with the reason.
 */
function guard(act: () => void): void {
  try {
    act();
  } catch (error) {
    post({ type: "session-failed", message: String(error instanceof Error ? error.message : error) });
  }
  agentActivity = true;
  wake?.();
}

/** The agent's requests, as the container's conversation sends them. */
function agentLink(vm: WebVm): AgentLink {
  // A full channel is the guest being slow to read, not a failed container:
  // the run keeps what it was sending and tries again (`ContainerRun.retry`).
  // The Rust side sends a request whole or not at all, so trying again is safe.
  const send = (act: () => void): void => {
    try {
      act();
    } catch (error) {
      const message = String(error instanceof Error ? error.message : error);
      throw message.includes("channel is full") ? new ChannelFull(message) : error;
    }
  };
  return {
    run: (id, argv, timeoutMs) => send(() => vm.agentRun(id, argv.join("\0"), timeoutMs)),
    container: (id, name, bundle, rows, cols) => send(() => vm.agentContainer(id, name, bundle, rows, cols)),
    input: (id, session, data) => send(() => vm.agentInput(id, session, data)),
    outputTaken: (session, bytes) => send(() => vm.agentOutputTaken(session, bytes)),
    resize: (id, session, rows, cols) => send(() => vm.agentResize(id, session, rows, cols)),
    signal: (id, session, signal) => send(() => vm.agentSignal(id, session, signal)),
    containerKill: (id, name, signal) => send(() => vm.agentContainerKill(id, name, signal)),
  };
}

/** Starts the container asked for, if the agent is up. */
function startContainerIfWanted(vm: WebVm): void {
  if (!wantedContainer || !agentLive) return;
  const request = wantedContainer;
  wantedContainer = undefined;
  if (run && !run.finished) {
    post({ type: "session-failed", message: "a container is already running" });
    return;
  }
  const spec: ContainerSpec = { args: request.args, entrypoint: request.entrypoint, env: request.env };
  const taken = adopted;
  adopted = undefined;
  run = new ContainerRun(
    agentLink(vm),
    spec,
    {
      output: (data) => post({ type: "session-output", data }, [data.buffer]),
      exited: (status) => post({ type: "session-exit", status }),
      failed: (message) => post({ type: "session-failed", message }),
      started: () => post({ type: "session-started", adopted: taken !== undefined && !isCustomSpec(spec) }),
    },
    taken,
  );
  guard(() => run?.begin(request.rows, request.cols));
  // What the agent said before there was a run to say it to, in order.
  for (const message of unclaimed.splice(0)) guard(() => run?.handle(message));
}

function isCustomSpec(spec: ContainerSpec): boolean {
  return (spec.args?.length ?? 0) > 0 || (spec.env?.length ?? 0) > 0 || spec.entrypoint === true;
}

/** Reads everything the agent has said, and gives the container its messages. */
function serveAgent(vm: WebVm): void {
  for (let code = vm.pollAgent(); code !== 0; code = vm.pollAgent()) {
    if (code === 1) {
      watchAgent = false;
      agentLive = true;
      post({ type: "agent", event: "ready" });
      continue;
    }
    let message: AgentMessage | undefined;
    switch (code) {
      case 4:
        message = { kind: "failed", id: vm.agentId(), message: vm.agentError() };
        break;
      case 6:
        message = { kind: "started", id: vm.agentId(), session: vm.agentSession() };
        break;
      case 7:
        message = { kind: "output", session: vm.agentSession(), data: vm.agentData() };
        break;
      case 8:
        message = { kind: "inputTaken", session: vm.agentSession(), bytes: vm.agentBytes() };
        break;
      case 9:
        message = { kind: "sessionExited", session: vm.agentSession(), status: vm.agentStatus() };
        break;
      case 10:
        message = {
          kind: "exited",
          id: vm.agentId(),
          status: vm.agentStatus(),
          stdout: vm.agentData(),
          stderr: vm.agentErrors(),
        };
        break;
      case 11:
        message = { kind: "done", id: vm.agentId() };
        break;
    }
    if (!message) continue;
    // The answer to the clock's `date` is the worker's own business.
    if ("id" in message && message.id === CLOCK_ID) continue;
    if (run) guard(() => run?.handle(message));
    else if (unclaimed.length < UNCLAIMED_LIMIT) unclaimed.push(message);
  }
  // The channel had no room for something the run sent: now that the guest has
  // run, there may be.
  if (run?.blocked) guard(() => run?.retry());
}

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
  if (stopping || hasInput() || kicked || agentActivity) return Promise.resolve();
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
  let fresh = vm.takeOutput();
  if (hostNotes.length > 0) {
    // The worker's own notes (how the machine came up) go first, in the
    // same stream as the guest's output, so the two cannot arrive out of order.
    const joined = new Uint8Array(hostNotes.length + fresh.length);
    joined.set(hostNotes);
    joined.set(fresh, hostNotes.length);
    fresh = joined;
    hostNotes = new Uint8Array(0);
  }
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

/** The overlay states `WebVm.overlayState` returns. */
const OVERLAY_STATES = ["empty", "imported", "used"] as const;

/** Why a start could not go on and the page must be told (not a reason to cold boot). */
class StartFailure extends Error {}

/**
 * The wasm trapped (or JavaScript threw) while a snapshot was being restored
 * or the guest reseeded. Unlike an `Err` from Rust, this leaves the module's
 * state unknown, so the worker is abandoned and the page starts another.
 */
class RestoreTrap extends Error {}

/** A reason to boot cold, found while trying to restore. */
class ColdBoot extends Error {
  constructor(
    readonly reason: ColdReason,
    readonly detail: string,
    /**
     * The restore began, so the machine and the overlay may be half done:
     * the machine is discarded and a fresh one booted. False for a reason
     * found before anything was touched.
     */
    readonly discard = false,
  ) {
    super(detail);
  }
}

/** Fetches `url` with a short patience, for the small things a start waits for. */
async function fetchBytes(url: string, what: string): Promise<Uint8Array> {
  const response = await fetch(url, { signal: AbortSignal.timeout(30_000) });
  if (!response.ok) throw new Error(`${what}: HTTP ${response.status}`);
  return new Uint8Array(await response.arrayBuffer());
}

async function sourceBytes(source: string | ArrayBuffer): Promise<Uint8Array> {
  return typeof source === "string" ? fetchBytes(source, source) : new Uint8Array(source);
}

/** Text the worker puts in the terminal's stream, in order with the guest's own output. */
let hostNotes = new Uint8Array(0);
function hostNote(text: string): void {
  const bytes = new TextEncoder().encode(`\x1b[2mrvpod: ${text}\x1b[0m\r\n`);
  const joined = new Uint8Array(hostNotes.length + bytes.length);
  joined.set(hostNotes);
  joined.set(bytes, hostNotes.length);
  hostNotes = joined;
}

/** Everything a machine needs that is fetched or opened before it can exist. */
interface Prepared {
  files?: DiskFileIds;
  manifest?: Uint8Array;
  /** The image disk's cache files and manifest, if the machine has an image disk. */
  image?: { files: { cacheData: number; cacheMap: number }; manifest: Uint8Array };
  /** The descriptor's text, or why there is none. */
  descriptor?: { value?: Descriptor; why?: string; ms: number };
}

/**
 * Starts everything that can go in parallel: the module (already awaited by
 * the caller), the root disk's files and manifest, and the snapshot's
 * descriptor. Opening the disk's files is what a reset deletes, so it must
 * not wait on anything that could fail.
 */
async function prepare(message: StartMessage): Promise<Prepared> {
  const spec = message.disk;
  if (!spec) return {};
  installFiles();
  const wantsSnapshot = message.snapshot?.enabled === true;
  const descriptor = wantsSnapshot ? loadDescriptor(message.snapshot as SnapshotSpec) : undefined;
  const imageSpec = message.image;
  const [files, manifest, loaded] = await Promise.all([
    openDiskFiles(spec.machine, spec.name, spec.reset === true),
    fetchBytes(spec.manifestUrl, "the disk's manifest"),
    descriptor,
  ]);
  let image: Prepared["image"];
  if (imageSpec) {
    // After the root disk's files: opening is serial per machine, and a
    // locked machine is reported once, by the first.
    const [imageFiles, imageManifest] = await Promise.all([
      openImageFiles(spec.machine, imageSpec.name),
      fetchBytes(imageSpec.manifestUrl, "the image disk's manifest"),
    ]);
    image = { files: imageFiles, manifest: imageManifest };
  }
  return { files, manifest, descriptor: loaded, image };
}

async function loadDescriptor(spec: SnapshotSpec): Promise<NonNullable<Prepared["descriptor"]>> {
  const begun = performance.now();
  try {
    const text = new TextDecoder().decode(await fetchBytes(spec.descriptorUrl, "the snapshot's descriptor"));
    return { value: parseDescriptor(text), ms: performance.now() - begun };
  } catch (error) {
    return { why: String(error instanceof Error ? error.message : error), ms: performance.now() - begun };
  }
}

/**
 * Loads the module and starts the guest, from a snapshot if one fits and
 * from the kernel if not. Kept apart from the run loop so the start message
 * (and with it any kernel and initramfs buffers, tens of MB) is out of scope
 * once the guest has them. Returns `undefined` after reporting a failure.
 */
async function boot(message: StartMessage): Promise<WebVm | undefined> {
  const begun = performance.now();
  let vm: WebVm | undefined;
  let diskInfo: DiskInfo | undefined;
  let report: BootReport;
  try {
    if (message.withoutWaitAsync) Reflect.deleteProperty(Atomics, "waitAsync");
    crashForTesting = message.crashForTesting === true;
    stopAfterRestore = message.stopAfterRestoreForTesting === true;
    trapDuringRestore = message.trapDuringRestoreForTesting === true;
    failReseed = message.failReseedForTesting === true;
    const wasm = await init({ module_or_path: message.wasmUrl });
    if (message.rings) {
      inputRing = new Ring(message.rings.input);
      outputRing = new Ring(message.rings.output);
    }
    // Every file the disk needs is opened now, before the machine exists:
    // opening is asynchronous, and the machine's disk is synchronous.
    const spec = message.disk;
    const prepared = await prepare(message);
    const make = (): WebVm => {
      const fresh = new WebVm(message.ramMiB);
      if (spec && prepared.files && prepared.manifest) {
        const f = prepared.files;
        const flags = fresh.attachDisk(prepared.manifest, f.cacheData, f.cacheMap, f.overlayData, f.overlayMap, f.overlayState);
        diskInfo ??= {
          overlay: OPENINGS[flags & 3] ?? "damaged",
          cache: OPENINGS[(flags >> 2) & 3] ?? "damaged",
          cleared: spec.reset === true,
        };
        // The second disk, after the first: the layout is the snapshot builder's.
        if (prepared.image) fresh.attachImageDisk(prepared.image.manifest, prepared.image.files.cacheData, prepared.image.files.cacheMap);
      }
      return fresh;
    };
    vm = make();
    if (spec && prepared.manifest) startFetcher(vm, message);
    const found = spec ? OVERLAY_STATES[vm.overlayState()] : undefined;
    const memory = () => (wasm as { memory: WebAssembly.Memory }).memory.buffer.byteLength;
    const ram = message.ramMiB * 1024 * 1024;

    let cold: ColdBoot | undefined;
    let discardedBytes: number | undefined;
    let restored: { timings: RestoreTimings; reseed: Reseed; memory: BootReport["memory"] } | undefined;
    const snapshot = message.snapshot;
    // A boot that will not try a snapshot starts fetching its kernel now.
    const early = !spec || !snapshot?.enabled || snapshot.failedBefore ? sourceBytes(message.kernel) : undefined;
    if (!spec) cold = new ColdBoot("no-disk", "no root disk, so no snapshot");
    else if (snapshot?.failedBefore) {
      cold = new ColdBoot("restore-failed", snapshot.failedBefore);
    } else if (snapshot?.enabled === false) cold = new ColdBoot("disabled", "snapshots are turned off");
    else if (!snapshot) cold = new ColdBoot("unavailable", "no snapshot is published for this image");
    else {
      try {
        restored = await restoreSnapshot(vm, snapshot, prepared, message.ramMiB, memory, ram);
      } catch (error) {
        if (!(error instanceof ColdBoot)) throw error;
        cold = error;
        if (error.discard) {
          // The overlay and the machine may be half restored: discard both.
          // The overlay is the host's (a restore only starts over one that
          // is), so the fresh machine empties it below and boots from the
          // base image. Never a half restore.
          fetcher?.close();
          fetcher = undefined;
          imageFetcher?.close();
          imageFetcher = undefined;
          vm.free();
          vm = make();
          startFetcher(vm, message);
        }
      }
    }

    if (message.container) wantedContainer = message.container;
    if (restored) {
      agentLive = true;
      report = {
        mode: "restored",
        restore: restored.timings,
        reseed: restored.reseed,
        memory: restored.memory,
        totalMs: 0,
      };
      hostNote("restored from a snapshot; no cold boot");
    } else if (cold) {
      // A cold boot starts from the base image: an overlay that holds only
      // what a restore put there (the page died after importing, or the
      // restore failed) is emptied first. The guest's own is never touched.
      if (spec && vm.overlayState() === 1) {
        discardedBytes = currentOverlayBytes(vm);
        vm.discardImportedOverlay();
      }
      const kernel = await (early ?? sourceBytes(message.kernel));
      const initrd = message.initrd ? await sourceBytes(message.initrd) : new Uint8Array(0);
      vm.boot(kernel, initrd, message.cmdline);
      watchAgent = true;
      report = { mode: "cold", reason: cold.reason, detail: cold.detail, discardedBytes, totalMs: 0 };
      if (cold.reason !== "disabled" && cold.reason !== "no-disk") hostNote(coldNote(cold.reason, cold.detail));
    } else {
      throw new Error("no way to start the machine");
    }
    report.overlay = found;
    report.totalMs = performance.now() - begun;
  } catch (error) {
    closeFiles();
    // These two have messages written for the person at the page.
    const plain =
      error instanceof Error && (error.name === "DiskInUseError" || error.name === "StorageUnavailableError");
    const why = plain ? (error as Error).message : String(error);
    postExit("error", `could not start: ${why}`, undefined, error instanceof RestoreTrap);
    return undefined;
  }
  liveVm = vm;
  startNetwork(vm, message);
  post({ type: "started", bootMs: performance.now() - begun, disk: diskInfo, boot: report });
  return vm;
}

/**
 * Turns the guest's network on, if the page asked: the stack gets the
 * allow-list and the WebSocket to the relay is opened. Never fatal: without
 * it the guest simply has no network, and the page's indicator says why.
 */
function startNetwork(vm: WebVm, message: StartMessage): void {
  if (!message.network) {
    post({ type: "network", state: "off" });
    return;
  }
  try {
    network = new Network(message.network, {
      state: (state, detail) => post({ type: "network", state, detail }),
      activity: () => {
        kicked = true;
        wake?.();
      },
    });
    network.start(vm);
  } catch (error) {
    network = undefined;
    post({ type: "network", state: "failed", detail: String(error instanceof Error ? error.message : error) });
  }
}

/** Sets the guest's calendar to ours, once its agent is up (a guest has no clock of its own). */
function setClockOnce(vm: WebVm): void {
  if (!network || !agentLive || clockSet) return;
  clockSet = true;
  try {
    vm.agentRun(CLOCK_ID, ["date", "-u", "-s", `@${Math.floor(Date.now() / 1000)}`].join("\0"), 10_000);
    agentActivity = true;
  } catch {
    // A full channel: the clock is wrong, which only TLS minds. Try again next slice.
    clockSet = false;
  }
}

/** Starts fetching the root disk's chunks (and the image disk's, if any) for `vm`. */
function startFetcher(vm: WebVm, message: StartMessage): void {
  const spec = message.disk as DiskSpec;
  fetcher = new ChunkFetcher(
    vm,
    spec.chunkBaseUrl,
    {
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
    },
    spec.fetchTimeoutMs,
  );
  const image = message.image;
  if (image) {
    imageFetcher = new ChunkFetcher(
      vm,
      image.chunkBaseUrl,
      {
        progress: () => {
          kicked = true;
          wake?.();
        },
        fatal: (reason) => {
          diskFailure ??= reason;
          stopping = true;
          wake?.();
        },
      },
      image.fetchTimeoutMs,
      1,
    );
  }
}

/** The default way to check RAM, chosen by measurement (see the README). */
const DEFAULT_RAM_CHECK: RamCheck = "skip";
const DEFAULT_RETAIN_MIB = 32;
/** How long the guest has to answer a reseed, in wall time. */
const RESEED_TIMEOUT_MS = 20_000;

/**
 * Restores the snapshot into `vm`, reseeds the guest, and runs it until its
 * agent has answered; the guest has had nothing else said to it. Throws
 * [`ColdBoot`] with the reason if the snapshot cannot or could not be used.
 */
async function restoreSnapshot(
  vm: WebVm,
  spec: SnapshotSpec,
  prepared: Prepared,
  ramMiB: number,
  memory: () => number,
  ram: number,
): Promise<{ timings: RestoreTimings; reseed: Reseed; memory: BootReport["memory"] }> {
  const loaded = prepared.descriptor;
  if (!loaded?.value) throw new ColdBoot("unavailable", loaded?.why ?? "no descriptor");
  const descriptor = loaded.value;
  const state = vm.overlayState();
  const machine: Machine = {
    identity: stateIdentity(),
    diskId: vm.diskIdentity() ?? "",
    imageId: vm.imageIdentity() ?? undefined,
    ramMiB,
    overlay: OVERLAY_STATES[state] ?? "used",
  };
  const refused = refusal(descriptor, machine);
  if (refused) throw new ColdBoot(refused.reason, refused.detail);

  // The snapshot itself: OPFS if it is there (and still hashes right), else
  // the network, kept for next time.
  const fetchBegun = performance.now();
  let bytes: Uint8Array | undefined;
  let source: RestoreTimings["source"] = "cache";
  let verifyMs = 0;
  const verify = async (candidate: Uint8Array): Promise<boolean> => {
    const t = performance.now();
    const ok =
      candidate.length === descriptor.bytes &&
      hex(await crypto.subtle.digest("SHA-256", candidate as BufferSource)) === descriptor.sha256;
    verifyMs += performance.now() - t;
    return ok;
  };
  const group = spec.group ?? "root";
  const cached = await cachedSnapshot(descriptor.sha256, group);
  if (cached && (await verify(cached))) bytes = cached;
  if (!bytes) {
    source = "network";
    const url = new URL(descriptor.file, spec.descriptorUrl).href;
    let fetched: Uint8Array;
    try {
      fetched = await fetchBytes(url, "the snapshot");
    } catch (error) {
      throw new ColdBoot("unavailable", String(error instanceof Error ? error.message : error));
    }
    if (!(await verify(fetched))) {
      throw new ColdBoot(
        "damaged",
        `the snapshot's size or SHA-256 does not match its descriptor (${fetched.length} bytes, expected ${descriptor.bytes})`,
      );
    }
    bytes = fetched;
    // Kept for the next load, off the critical path of this one.
    void cacheSnapshot(descriptor.sha256, fetched, group);
  }
  const fetchMs = performance.now() - fetchBegun - verifyMs;

  const check = spec.check ?? DEFAULT_RAM_CHECK;
  const before = memory();
  const callBegun = performance.now();
  let marks: number[];
  // From here the machine and the overlay change; if this worker dies the
  // page starts another that does not try again.
  post({ type: "stage", stage: "restoring" });
  try {
    marks = Array.from(vm.restore(bytes, ramCheckCode(check), spec.retainMiB ?? DEFAULT_RETAIN_MIB, check === "two-pass"));
    if (trapDuringRestore) vm.panicForTesting();
  } catch (error) {
    // Rust's errors arrive as strings. An `Error` is a trap (the build aborts
    // on panic) or a bug: the module cannot be trusted with another machine.
    if (error instanceof Error) throw new RestoreTrap(error.message);
    const [kind, ...rest] = String(error instanceof Error ? error.message : error).split("|");
    // Whatever the reason, the restore had begun: the machine and the
    // overlay are discarded and a fresh machine boots.
    throw new ColdBoot(reasonOfKind(kind ?? ""), rest.join("|") || String(kind), true);
  }
  const restoreMs = performance.now() - callBegun;
  if (stopAfterRestore) throw new StartFailure("stopped after the restore, as the test asked");
  const [layout = 0, checked = 0, imported = 0, applied = 0, written = 0] = marks;

  // Reseed before anything else talks to the guest: the saved kernel
  // randomness is the same for every restore of this snapshot.
  const reseedBegun = performance.now();
  const entropy = crypto.getRandomValues(new Uint8Array(64));
  let reseed: Reseed | undefined;
  try {
    vm.beginReseed(entropy);
    reseed = await runUntilReseeded(vm);
  } catch (error) {
    if (error instanceof Error && error.name === "RuntimeError") throw new RestoreTrap(error.message);
    throw new ColdBoot("reseed-failed", String(error instanceof Error ? error.message : error), true);
  }
  const reseedMs = performance.now() - reseedBegun;
  // A container the snapshot was taken with running is the page's to adopt:
  // it is in the guest, at the session the descriptor names.
  if (descriptor.container) adopted = descriptor.container;
  // The prompt the shell printed was in the console when the snapshot was
  // taken, and is not in this terminal. A newline makes the shell print a
  // fresh one, itself, so the page shows what the guest says and nothing is
  // invented.
  messageInput.unshift(new Uint8Array([13]));

  return {
    timings: {
      descriptorMs: loaded.ms,
      fetchMs,
      source,
      verifyMs,
      layoutMs: layout,
      checkMs: checked - layout,
      overlayMs: imported - checked,
      stateMs: applied - imported,
      writeMs: written - applied,
      restoreMs,
      reseedMs,
      bytes: bytes.length,
      check,
    },
    reseed,
    memory: { before, after: memory(), ram },
  };
}

/** Bytes the overlay holds now. */
function currentOverlayBytes(vm: WebVm): number {
  return vm.diskStats(0)[3] ?? 0;
}

/**
 * Runs the restored guest until its agent has answered the reseed, serving
 * its disk meanwhile. Nothing is delivered to the guest's console, and no
 * input is read, until this returns: the page cannot type into a guest that
 * has not been reseeded.
 */
async function runUntilReseeded(vm: WebVm): Promise<Reseed> {
  const deadline = performance.now() + RESEED_TIMEOUT_MS;
  let steps = 200_000;
  let typed = false;
  while (performance.now() < deadline) {
    const status = vm.run(steps);
    fetcher?.pump();
    imageFetcher?.pump();
    const storageError = fetcher ? vm.diskError() : undefined;
    if (storageError) throw new Error(`the disk's storage failed: ${storageError}`);
    if (diskFailure) throw new Error(diskFailure);
    // The agent is read before a stop is judged: what a guest said just before
    // it stopped is in the channel (the device keeps it across the reset).
    for (;;) {
      const event = vm.pollAgent();
      if (event === 0) break;
      if ((event & 15) === 3 && !failReseed) return { credited: (event & 16) !== 0, reseeded: (event & 32) !== 0 };
      if (event === 4) throw new Error(`the guest's agent refused the reseed: ${vm.agentError()}`);
      // A `Ready` or a `Pong` here would be the agent talking out of turn;
      // ignored, and the wait goes on.
    }
    if (status === Status.Error || status === Status.Shutdown || status === Status.Reboot) {
      throw new Error(`the guest stopped (${vm.error() || status})`);
    }
    if (failReseed) {
      // The test's guest writes to its disk while it is being reseeded (a
      // journal commit would), and then the reseed fails.
      if (!typed) {
        vm.consoleInput(new TextEncoder().encode("echo host-phase > /host-phase; sync\r"));
        typed = true;
      }
      if ((vm.diskStats(0)[3] ?? 0) > 0) throw new Error("the reseed failed, as the test asked");
    }
    if (status === Status.Waiting) {
      const waitStart = performance.now();
      await new Promise((resolve) => setTimeout(resolve, Math.min(vm.waitMs(), 50)));
      vm.advanceTime(performance.now() - waitStart);
    } else if (status === Status.Idle) {
      await new Promise((resolve) => setTimeout(resolve, 5));
    } else {
      await yieldNow();
    }
  }
  throw new Error(`the guest's agent did not answer within ${RESEED_TIMEOUT_MS / 1000} s`);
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
    image: imageFetcher?.stats(),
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
  imageFetcher?.close();
  liveVm = undefined;
  network?.stop();
  network = undefined;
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
    imageFetcher?.pump();
    const storageError = fetcher ? vm.diskError() : undefined;
    if (storageError) {
      diskFailure ??= `the disk's storage failed: ${storageError}`;
      break;
    }
    progress.busyMs += took;
    if (watchAgent || agentLive) serveAgent(vm);
    setClockOnce(vm);
    // The network: what the relay said goes in, what the guest sent goes out.
    // A frame that moved may need the guest to run, so it counts as activity.
    let netMoved = false;
    try {
      netMoved = network?.service(vm) ?? false;
    } catch (error) {
      console.error("rvpod: the network failed:", error);
      network?.stop();
      network = undefined;
      post({ type: "network", state: "failed", detail: String(error instanceof Error ? error.message : error) });
    }
    startContainerIfWanted(vm);
    if (status === Status.Slice) {
      // Aim for TARGET_SLICE_MS, changing by at most a factor of two a time
      // so one slow slice (a page fault, a GC) does not swing the size.
      const scale = Math.min(2, Math.max(0.5, TARGET_SLICE_MS / Math.max(took, 0.05)));
      steps = Math.min(MAX_SLICE_STEPS, Math.max(MIN_SLICE_STEPS, Math.round(steps * scale)));
    }

    deliverOutput(vm);
    const delivered = deliverInput(vm) || agentActivity || netMoved;
    agentActivity = false;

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
      // The stack has timers of its own (TCP retransmission, say).
      const netDelay = network?.pollDelay(vm);
      await sleep(netDelay === undefined ? action.ms : Math.min(action.ms ?? Infinity, netDelay));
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
