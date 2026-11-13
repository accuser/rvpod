/**
 * Messages between the page and the worker.
 *
 * Control always goes by `postMessage`. Console bytes go through the rings
 * in `ring.ts` when the page is cross-origin isolated, and through the
 * `input` and `output` messages below when it is not.
 */

/** The root disk: a chunked base image (`rvpod chunk-image`) with a copy-on-write overlay. */
export interface DiskSpec {
  /** The manifest's bytes. Transferred. */
  manifest: ArrayBuffer;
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

/** What the worker needs to start a machine. */
export interface StartMessage {
  type: "start";
  /** The `Image`. Transferred, so the page no longer has it. */
  kernel: ArrayBuffer;
  /** The initramfs, or `undefined` for none. Transferred. */
  initrd?: ArrayBuffer;
  /** The root disk, or `undefined` to boot without one. */
  disk?: DiskSpec;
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
  | { type: "flush" };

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
  | { type: "started"; bootMs: number; disk?: DiskInfo }
  /** From the probe worker: which timed waits the engine can be trusted with. */
  | { type: "waits"; mode: TimedWaits }
  | { type: "stats"; stats: Stats }
  /** Guest output, when there are no rings. */
  | { type: "output"; data: Uint8Array }
  | { type: "exit"; reason: ExitReason; message?: string; stats?: Stats };
