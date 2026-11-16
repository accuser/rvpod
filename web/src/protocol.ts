/**
 * Messages between the page and the worker.
 *
 * Control always goes by `postMessage`. Console bytes go through the rings
 * in `ring.ts` when the page is cross-origin isolated, and through the
 * `input` and `output` messages below when it is not.
 */

/** The root disk: a chunked base image (`rvpod chunk-image`) with a copy-on-write overlay. */
export interface DiskSpec {
  /**
   * The manifest's URL, absolute. The worker fetches it, so that it can do so
   * while the module compiles and the snapshot's descriptor is on its way.
   */
  manifestUrl: string;
  /** Where chunks are served from, ending in `/`. A chunk is `<chunkBaseUrl><sha-256 in hex>`. */
  chunkBaseUrl: string;
  /** Which machine's overlay to use: one OPFS directory each. */
  machine: string;
  /** The disk's name, for its file names. */
  name: string;
  /** Delete the machine's overlay before opening, so the disk starts clean. */
  reset?: boolean;
  /** For tests: how long a chunk fetch may take before it is retried. */
  fetchTimeoutMs?: number;
}

/**
 * An image's disk (`rvpod image build`, cut into chunks by `rvpod chunk-image`):
 * the guest's second disk (`/dev/vdb`), read-only. Fetched in chunks like the
 * root disk and cached in OPFS; the guest cannot write it, so it has no overlay
 * of its own (the container's writes are in memory).
 */
export interface ImageDiskSpec {
  /** The manifest's URL, absolute. */
  manifestUrl: string;
  /** Where chunks are served from, ending in `/`. */
  chunkBaseUrl: string;
  /** The disk's name, for its cache's file names. */
  name: string;
  /** For tests: how long a chunk fetch may take before it is retried. */
  fetchTimeoutMs?: number;
}

/** What to run in the image: see `ContainerSpec` in `container.ts`. */
export interface ContainerRequest {
  args?: string[];
  entrypoint?: boolean;
  env?: string[];
  /** The terminal's size, which the container starts with. */
  rows: number;
  cols: number;
}

/**
 * How RAM's frames are proved before a restore changes anything (see
 * `rvpod-snapshot`'s `RamCheck`): decode them all twice, keep the first
 * pass's output up to a budget, or trust the verified file and decode once.
 */
export type RamCheck = "two-pass" | "retain" | "skip";

/** A snapshot to restore instead of booting. */
export interface SnapshotSpec {
  /** Restore at all? `false` is `?snapshot=off`: always cold boot. */
  enabled: boolean;
  /** The descriptor's URL, absolute (`snapshot.json`, which names the snapshot file beside it). */
  descriptorUrl: string;
  /** Defaults to what the measurements chose; see the README. */
  check?: RamCheck;
  /** For `retain`: the budget in MiB. */
  retainMiB?: number;
  /**
   * Which cached snapshot this one replaces in OPFS: one is kept for each
   * group (the Alpine shell's, and each image's). Defaults to `"root"`.
   */
  group?: string;
  /**
   * Set when an earlier worker died while restoring: do not try again, cold
   * boot and say this is why. The page retries once, with a fresh worker,
   * because a wasm instance that has trapped is not used again.
   */
  failedBefore?: string;
}

/**
 * Where the guest's network goes: the relay (see `net.ts`). Absent means the
 * guest has an interface and no network.
 */
export interface NetworkSpec {
  /** `POST` here (same origin) for a token. Absolute. */
  tokenUrl: string;
  /** The relay's WebSocket (`ws:` or `wss:`). Absolute. */
  relayUrl: string;
  /**
   * More allow-list rules, one `name port` per line, for the tests of a
   * development page (see `params.ts`: nothing else may set this).
   */
  extraRules?: string;
}

/**
 * The indicator's states: `off` (turned off), `connecting`, `up`, `failed`
 * (trying again) and `unavailable` (the site has no relay).
 */
export type NetworkState = "off" | "connecting" | "up" | "failed" | "unavailable";

/** What the worker needs to start a machine. */
export interface StartMessage {
  type: "start";
  /**
   * The `Image`: a URL (absolute), which the worker fetches only if it has to
   * boot (a restored machine does not need it), or the bytes, transferred.
   */
  kernel: string | ArrayBuffer;
  /** The initramfs, or `undefined` for none. As `kernel`. */
  initrd?: string | ArrayBuffer;
  /** The root disk, or `undefined` to boot without one. */
  disk?: DiskSpec;
  /** The image disk, attached read-only as the second disk. Only with a disk. */
  image?: ImageDiskSpec;
  /**
   * Run the image's container as soon as the guest's agent is up (after a
   * cold boot's `Ready`, or a restore's reseed). Only with an image. The
   * container's terminal is separate from the serial console, which goes on
   * as before.
   */
  container?: ContainerRequest;
  /** A snapshot to restore if it fits. Only with a disk. */
  snapshot?: SnapshotSpec;
  /** The guest's network. */
  network?: NetworkSpec;
  cmdline: string;
  ramMiB: number;
  /** URL of the wasm-bindgen module's `.wasm` file. */
  wasmUrl: string;
  /** The rings, if the console runs over shared memory. */
  rings?: { input: SharedArrayBuffer; output: SharedArrayBuffer };
  /** For tests: remove `Atomics.waitAsync` in the worker, as in older Firefox. */
  withoutWaitAsync?: boolean;
  /** For tests: panic the machine after a few slices, to check the crash is reported. */
  crashForTesting?: boolean;
  /**
   * For tests: stop with an error straight after a restore has imported the
   * snapshot's overlay, as a page that was closed at that moment would, to
   * check that what it leaves is safe.
   */
  stopAfterRestoreForTesting?: boolean;
  /** For tests: trap in the wasm straight after the restore call, as a bug in it would. */
  trapDuringRestoreForTesting?: boolean;
  /**
   * For tests: after the reseed is sent, make the guest write to its disk, then
   * fail the reseed, to check that those writes are thrown away.
   */
  failReseedForTesting?: boolean;
}

/** Page to worker. */
export type ToWorker =
  | StartMessage
  | { type: "stop" }
  /** Keystrokes, when there are no rings. */
  | { type: "input"; data: Uint8Array }
  /** The page has written `bytes` of `output` messages to its terminal. */
  | { type: "ack"; bytes: number }
  /** The probe worker's verdict on timed `Atomics.waitAsync` (see `probeTimedWaits`). */
  | { type: "probed"; ok: boolean }
  /** Sent to a worker made only to run the probe, which answers with `waits`. */
  | { type: "probe"; withoutWaitAsync?: boolean }
  /** Wake the worker: input has landed in the ring while it was asleep. */
  | { type: "wake" }
  /** The page is being hidden: make the disk durable now, as far as possible. */
  | { type: "flush" }
  /** Run the image's container now (the machine is up with the image disk). */
  | ({ type: "container" } & ContainerRequest)
  /** Keystrokes for the container's terminal. */
  | { type: "session-input"; data: Uint8Array }
  /** The page's terminal has taken `bytes` of the container's output. */
  | { type: "session-ack"; bytes: number }
  | { type: "session-resize"; rows: number; cols: number }
  | { type: "session-signal"; signal: number }
  /** Kill the container (`crun kill`, `SIGKILL`). */
  | { type: "session-kill" };

/** Counters for the disk, in the page's header. */
export interface DiskStats {
  /** Chunks in the cache, fetched in this or an earlier session. */
  chunksCached: number;
  /** Chunks fetched in this session. */
  chunksFetched: number;
  /** Chunks that hold data (the rest are zero and never fetched). */
  chunksTotal: number;
  /** Bytes downloaded for chunks in this session. */
  bytesFetched: number;
  /** Chunk requests waiting or in flight. */
  outstanding: number;
  /** Bytes in the overlay: what the guest has written (and kept). */
  overlayBytes: number;
  /** What the machine has asked of OPFS since the worker started. */
  storage: { flushes: number; flushMs: number; writes: number; writeBytes: number; writeMs: number };
}

/** Counters for the page's MIPS display. */
export interface Stats {
  /** Instructions retired since boot. */
  instret: number;
  /** Wall time since the machine started, in milliseconds. */
  wallMs: number;
  /** Wall time spent inside the interpreter, in milliseconds. */
  busyMs: number;
  /** The guest's own clock, in seconds. */
  guestSeconds: number;
  /** The disk, if the machine has one. */
  disk?: DiskStats;
  /** The image disk, if the machine has one. */
  image?: DiskStats;
}

/**
 * What opening one of the disk's files found: an earlier session's, resumed;
 * none (first use); one made for another base image, discarded; or one that
 * is damaged, discarded.
 */
export type Opening = "resumed" | "created" | "new-image" | "damaged";

/** What opening the disk found. */
export interface DiskInfo {
  /** The guest's overlay. */
  overlay: Opening;
  /** The chunk cache. */
  cache: Opening;
  /** The overlay was deleted on request (`reset`), so this is a clean machine. */
  cleared: boolean;
}

/**
 * Why a machine was cold-booted when a snapshot was on offer, or why there
 * was none: the page shows these, and the tests check them.
 *
 * - `disabled`: asked for (`?snapshot=off`).
 * - `no-disk`: booted from the initramfs, which has no snapshot.
 * - `unavailable`: no snapshot could be fetched.
 * - `identity`: the snapshot is from another build of the emulator.
 * - `disk`: it was taken against another root disk.
 * - `ram`: it was taken with another amount of RAM.
 * - `overlay-in-use`: the disk holds changes the guest made earlier, which a
 *   restore would discard and its RAM would not describe.
 * - `damaged`: it failed its checksum, or would not decode.
 * - `restore-failed`: the restore failed for another reason after the checks
 *   passed; the machine was discarded and a fresh one booted.
 * - `reseed-failed`: the restored guest's agent did not reseed it; likewise.
 */
export type ColdReason =
  | "disabled"
  | "no-disk"
  | "unavailable"
  | "identity"
  | "disk"
  | "ram"
  | "overlay-in-use"
  | "damaged"
  | "restore-failed"
  | "reseed-failed";

/** What a restore cost, in milliseconds unless it says otherwise. */
export interface RestoreTimings {
  /** Fetching the descriptor (parallel with starting the module and opening the disk). */
  descriptorMs: number;
  /** Getting the snapshot's bytes: from the network or from OPFS. */
  fetchMs: number;
  /** Where they came from. */
  source: "network" | "cache";
  /** Checking the bytes' size and SHA-256. */
  verifyMs: number;
  /** Checking the layout and the disk, before RAM. */
  layoutMs: number;
  /** The first pass over RAM's frames (zero when skipped). */
  checkMs: number;
  /** Replacing the disk's overlay. */
  overlayMs: number;
  /** Applying the registers, CSRs and devices. */
  stateMs: number;
  /** Writing RAM. */
  writeMs: number;
  /** The whole `restore` call. */
  restoreMs: number;
  /** From the reseed's request to the agent's answer. */
  reseedMs: number;
  /** The snapshot's size. */
  bytes: number;
  /** How RAM was checked. */
  check: RamCheck;
}

/** What the guest's agent did with the reseed. */
export interface Reseed {
  /** The kernel credited the entropy. */
  credited: boolean;
  /** Its generator reseeded at once. */
  reseeded: boolean;
}

/** How this machine came up, for the page. */
export interface BootReport {
  mode: "restored" | "cold";
  /** For a cold boot, why. */
  reason?: ColdReason;
  /** The reason in words, with detail (a checksum, an identity). */
  detail?: string;
  /** For a restore. */
  restore?: RestoreTimings;
  reseed?: Reseed;
  /** Bytes of WebAssembly memory with the machine made and before, and after, the restore. */
  memory?: { before: number; after: number; ram: number };
  /** What the disk's overlay held when the machine was opened, if it has a disk. */
  overlay?: "empty" | "imported" | "used";
  /** Bytes of overlay a failed restore had put there (or the guest wrote before its reseed), emptied before the cold boot. */
  discardedBytes?: number;
  /** The worker's whole start, from the message to the machine being ready. */
  totalMs: number;
}

/** Why the machine stopped. */
export type ExitReason = "shutdown" | "reboot" | "stopped" | "error";

/**
 * How the worker sleeps to a timer: `waitasync` (`Atomics.waitAsync` with a
 * timeout, which the start-up probe saw keep time) or `fallback`
 * (`setTimeout` and a wake-up message).
 */
export type TimedWaits = "waitasync" | "fallback";

/** Worker to page. */
export type FromWorker =
  | { type: "started"; bootMs: number; disk?: DiskInfo; boot: BootReport }
  /** The guest's agent said something (a cold boot's `Ready`), which the tests watch for. */
  | { type: "agent"; event: "ready" }
  /** The guest's network changed state (see `NetworkState`). */
  | { type: "network"; state: NetworkState; detail?: string }
  /** The container's terminal output, in order; acknowledge it with `session-ack`. */
  | { type: "session-output"; data: Uint8Array }
  /** The container is running. `adopted`: a snapshot had started it. */
  | { type: "session-started"; adopted: boolean }
  /** The container's program ended. */
  | { type: "session-exit"; status: number }
  /** The container could not be run. */
  | { type: "session-failed"; message: string }
  /** From the probe worker: which timed waits the engine can be trusted with. */
  | { type: "waits"; mode: TimedWaits }
  | { type: "stats"; stats: Stats }
  /** The worker has begun restoring a snapshot (and is not yet running the guest). */
  | { type: "stage"; stage: "restoring" }
  /** Guest output, when there are no rings. */
  | { type: "output"; data: Uint8Array }
  | {
      type: "exit";
      reason: ExitReason;
      message?: string;
      stats?: Stats;
      /** The wasm trapped while a snapshot was being restored: the page may retry without one. */
      restoreTrap?: boolean;
    };
