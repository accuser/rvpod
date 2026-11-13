/**
 * Messages between the page and the worker.
 *
 * Control always goes by `postMessage`. Console bytes go through the rings
 * in `ring.ts` when the page is cross-origin isolated, and through the
 * `input` and `output` messages below when it is not.
 */

/** What the worker needs to start a machine. */
export interface StartMessage {
  type: "start";
  /** The `Image`. Transferred, so the page no longer has it. */
  kernel: ArrayBuffer;
  /** The initramfs, or `undefined` for none. Transferred. */
  initrd?: ArrayBuffer;
  cmdline: string;
  ramMiB: number;
  /** URL of the wasm-bindgen module's `.wasm` file. */
  wasmUrl: string;
  /** The rings, if the console runs over shared memory. */
  rings?: { input: SharedArrayBuffer; output: SharedArrayBuffer };
  /** For tests: remove `Atomics.waitAsync` in the worker, as in Firefox. */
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
  /** Wake the worker: input has landed in the ring while it was asleep. */
  | { type: "wake" };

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
}

/** Why the machine stopped. */
export type ExitReason = "shutdown" | "reboot" | "stopped" | "error";

/** Worker to page. */
export type FromWorker =
  | { type: "started"; bootMs: number }
  | { type: "stats"; stats: Stats }
  /** Guest output, when there are no rings. */
  | { type: "output"; data: Uint8Array }
  | { type: "exit"; reason: ExitReason; message?: string; stats?: Stats };
