/**
 * Single-producer, single-consumer byte rings over a `SharedArrayBuffer`.
 *
 * This file is the one place that defines the ring protocol. The console uses
 * two of them when the page is cross-origin isolated: one carries keystrokes
 * from the page to the worker, the other carries guest output back. That
 * avoids a `postMessage` for every keystroke and every burst of output.
 *
 * ## Layout
 *
 * ```
 * byte 0   int32  WRITE     bytes ever written, modulo 2^32 (producer only)
 * byte 4   int32  READ      bytes ever read, modulo 2^32 (consumer only)
 * byte 8   int32  SLEEPING  1 while the consumer waits without Atomics.waitAsync
 * byte 12  int32  reserved
 * byte 16  ...    DATA      `capacity` bytes, a power of two
 * ```
 *
 * The indices count bytes for ever instead of wrapping at the capacity, so
 * "empty" (`WRITE == READ`) and "full" (`WRITE - READ == capacity`) cannot be
 * confused. A byte lives at `DATA[index & (capacity - 1)]`. Each index is
 * written by one side only, with `Atomics.store` after the data it covers,
 * and read by the other with `Atomics.load`, which orders the two.
 *
 * ## Waking the consumer
 *
 * The producer calls `Atomics.notify` on WRITE after every write, which wakes
 * a consumer parked in `Atomics.waitAsync`. A consumer that cannot use
 * `waitAsync` for a timed sleep raises SLEEPING before it sleeps (and checks
 * the ring once more, to close the race); a producer that sees SLEEPING set
 * sends a `postMessage` wake-up. The flag keeps those messages rare: one per
 * sleep, not one per byte.
 *
 * Which engines need that: older Firefox has no `waitAsync` at all, and * WebKit has it but does not honour its timeout (see {@link probeTimedWaits}).
 */

import type { TimedWaits } from "./protocol.ts";

const WRITE = 0;
const READ = 1;
const SLEEPING = 2;
/** Bytes of header before the data. */
export const HEADER_BYTES = 16;

/** The two rings and their sizes, as agreed between the page and the worker. */
export const INPUT_RING_BYTES = 16 * 1024;
export const OUTPUT_RING_BYTES = 256 * 1024;

/**
 * Whether `Atomics.waitAsync` exists (older Firefox has none). Looked up on
 * each call, so a test can remove it to exercise the fallback.
 */
export function hasWaitAsync(): boolean {
  return typeof Atomics.waitAsync === "function";
}

/** The probe's verdict; `undefined` until it has finished. */
let probed: boolean | undefined;

/**
 * Whether `Atomics.waitAsync` may be used for a wait with a timeout. It may
 * only once {@link probeTimedWaits} has seen it keep time: until then, and
 * wherever the probe fails, a timed sleep uses `setTimeout` and a wake-up
 * message instead. An early timed wait is therefore never at risk.
 */
export function timedWaitsWork(): boolean {
  return hasWaitAsync() && probed === true;
}

/** What {@link timedWaitsWork} says, as the page shows it. */
export function timedWaitsMode(): TimedWaits {
  return timedWaitsWork() ? "waitasync" : "fallback";
}

/**
 * Checks that `Atomics.waitAsync` times out when it should. WebKit's does
 * not reliably: a wait with a finite timeout sometimes never settles, or
 * settles seconds late, though `Atomics.notify` always wakes it (Playwright's
 * WebKit 26: a 200 ms wait stayed pending for over a second, and 3 of 20
 * 20 ms waits took 5 s between them). A guest sleeping to its next timer
 * would sleep through it. The failure is intermittent, so one wait proves
 * little. The probe starts 24 waits of 10 ms together, then 8 more one after
 * another; every one must settle within 250 ms and the whole probe within
 * 500 ms. Any miss means the fallback.
 *
 * It must run on an idle event loop: the machine's worker spends its first
 * moments in long synchronous steps (loading the kernel and initramfs), which
 * delay a healthy engine's timers just as much as a broken one's. So the page
 * runs it in a worker of its own, concurrently with the boot (a healthy
 * engine finishes in about 100 ms), and tells the machine's worker the verdict
 * with {@link setProbeResult}.
 */
export async function probeTimedWaits(env: ProbeEnv = {}): Promise<boolean> {
  const waitAsync = env.waitAsync ?? (hasWaitAsync() ? Atomics.waitAsync.bind(Atomics) : undefined);
  const now = env.now ?? (() => performance.now());
  if (!waitAsync) return (probed = false);
  const cell = new Int32Array(new SharedArrayBuffer(8));
  const begun = now();
  const bounded = async (): Promise<boolean> => {
    const result = waitAsync(cell, 0, 0, 10);
    if (!result.async) return false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const late = new Promise<string>((resolve) => {
      timer = setTimeout(() => resolve("late"), 250);
    });
    const outcome = await Promise.race([result.value, late]);
    clearTimeout(timer);
    return outcome === "timed-out";
  };
  try {
    const together = await Promise.all(Array.from({ length: 24 }, bounded));
    let ok = together.every(Boolean);
    for (let i = 0; ok && i < 8; i++) ok = await bounded();
    probed = ok && now() - begun <= 500;
  } catch {
    probed = false;
  }
  return probed;
}

/**
 * What the probe uses, so a test can drive it with a mock `waitAsync` and a
 * clock of its own, with no dependence on real time.
 */
export interface ProbeEnv {
  waitAsync?: typeof Atomics.waitAsync;
  now?: () => number;
}

/** Records a verdict reached elsewhere (the probe runs in a worker of its own). */
export function setProbeResult(ok: boolean): void {
  probed = ok;
}

/** For tests: forget the verdict. */
export function resetProbe(): void {
  probed = undefined;
}

export class Ring {
  readonly buffer: SharedArrayBuffer;
  readonly capacity: number;
  private readonly header: Int32Array;
  private readonly data: Uint8Array;

  /** Makes a new ring. `capacity` must be a power of two. */
  static create(capacity: number): Ring {
    if (capacity < 2 || (capacity & (capacity - 1)) !== 0 || capacity > 2 ** 30) {
      throw new RangeError(`ring capacity must be a power of two, got ${capacity}`);
    }
    return new Ring(new SharedArrayBuffer(HEADER_BYTES + capacity));
  }

  /** Wraps a buffer made by {@link Ring.create}, typically in another thread. */
  constructor(buffer: SharedArrayBuffer) {
    this.buffer = buffer;
    this.capacity = buffer.byteLength - HEADER_BYTES;
    this.header = new Int32Array(buffer, 0, HEADER_BYTES / 4);
    this.data = new Uint8Array(buffer, HEADER_BYTES, this.capacity);
  }

  /** Bytes waiting to be read. */
  available(): number {
    return (Atomics.load(this.header, WRITE) - Atomics.load(this.header, READ)) >>> 0;
  }

  /** Bytes that can be written without overwriting unread data. */
  free(): number {
    return this.capacity - this.available();
  }

  /** Producer: copies in as much of `bytes` as fits and returns how much that was. */
  write(bytes: Uint8Array): number {
    const write = Atomics.load(this.header, WRITE);
    const used = (write - Atomics.load(this.header, READ)) >>> 0;
    const count = Math.min(bytes.length, this.capacity - used);
    if (count === 0) return 0;
    const start = write & (this.capacity - 1);
    const firstPart = Math.min(count, this.capacity - start);
    this.data.set(bytes.subarray(0, firstPart), start);
    this.data.set(bytes.subarray(firstPart, count), 0);
    Atomics.store(this.header, WRITE, (write + count) | 0);
    Atomics.notify(this.header, WRITE);
    return count;
  }

  /** Consumer: takes up to `max` waiting bytes. Returns an empty array if there are none. */
  read(max = this.capacity): Uint8Array {
    const read = Atomics.load(this.header, READ);
    const used = (Atomics.load(this.header, WRITE) - read) >>> 0;
    const count = Math.min(used, max);
    const out = new Uint8Array(count);
    if (count === 0) return out;
    const start = read & (this.capacity - 1);
    const firstPart = Math.min(count, this.capacity - start);
    out.set(this.data.subarray(start, start + firstPart), 0);
    out.set(this.data.subarray(0, count - firstPart), firstPart);
    Atomics.store(this.header, READ, (read + count) | 0);
    Atomics.notify(this.header, READ);
    return out;
  }

  /**
   * Consumer: a promise that settles when data may be waiting, or after
   * `timeoutMs`. Returns `null` where that cannot be done with
   * `Atomics.waitAsync` (see {@link probeTimedWaits}); the caller then sleeps
   * by other means and uses {@link Ring.setSleeping}.
   */
  waitForData(timeoutMs: number): Promise<void> | null {
    if (!(timeoutMs === Infinity ? hasWaitAsync() : timedWaitsWork())) return null;
    const write = Atomics.load(this.header, WRITE);
    if (write !== Atomics.load(this.header, READ)) return Promise.resolve();
    const result = Atomics.waitAsync(this.header, WRITE, write, timeoutMs);
    return result.async ? result.value.then(() => undefined) : Promise.resolve();
  }

  /** Producer: like {@link Ring.waitForData}, but for room to write. */
  waitForSpace(timeoutMs: number): Promise<void> | null {
    if (!(timeoutMs === Infinity ? hasWaitAsync() : timedWaitsWork())) return null;
    const read = Atomics.load(this.header, READ);
    if (this.free() > 0) return Promise.resolve();
    const result = Atomics.waitAsync(this.header, READ, read, timeoutMs);
    return result.async ? result.value.then(() => undefined) : Promise.resolve();
  }

  /** Consumer without `waitAsync`: says it is asleep, so the producer sends a wake-up. */
  setSleeping(sleeping: boolean): void {
    Atomics.store(this.header, SLEEPING, sleeping ? 1 : 0);
  }

  /** Producer: whether the consumer asked for a wake-up message. */
  isSleeping(): boolean {
    return Atomics.load(this.header, SLEEPING) === 1;
  }
}
