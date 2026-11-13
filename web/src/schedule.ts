/**
 * What the worker does after a slice. A pure function, so it can be tested
 * without a worker or a machine (`tests/schedule.unit.ts`).
 */

/** Mirrors `rvpod_web::Status`; the numbers are part of the interface with Rust. */
export const Status = {
  Slice: 0,
  Waiting: 1,
  Idle: 2,
  Shutdown: 3,
  Reboot: 4,
  Error: 5,
} as const;

export type StatusCode = (typeof Status)[keyof typeof Status];

export type Action =
  /** Run the next slice (after yielding to the event loop). */
  | { kind: "run" }
  /** Sleep for at most `ms` (for ever if `null`), waking early for input. */
  | { kind: "sleep"; ms: number | null }
  /** The machine has finished. */
  | { kind: "stop"; reason: "shutdown" | "reboot" | "error" };

/**
 * Decides the next step.
 *
 * `inputDelivered` says whether keystrokes were moved into the guest's
 * console after this slice. If so the guest has a pending interrupt, so
 * sleeping would be wrong: a sleep only wakes for input that arrives
 * *later*, and the guest would not see this keystroke until the next one
 * (or, for `Waiting`, the timer deadline).
 */
export function afterSlice(status: number, inputDelivered: boolean, waitMs: number): Action {
  switch (status) {
    case Status.Waiting:
      return inputDelivered ? { kind: "run" } : { kind: "sleep", ms: waitMs };
    case Status.Idle:
      return inputDelivered ? { kind: "run" } : { kind: "sleep", ms: null };
    case Status.Shutdown:
      return { kind: "stop", reason: "shutdown" };
    case Status.Reboot:
      return { kind: "stop", reason: "reboot" };
    case Status.Error:
      return { kind: "stop", reason: "error" };
    default:
      return { kind: "run" };
  }
}

/**
 * Flow control for guest output sent by `postMessage` (the page is not
 * cross-origin isolated, so there is no ring to fill up). The worker counts
 * bytes sent and not yet acknowledged; the page acknowledges each chunk once
 * its terminal has taken it. Above `limit` the worker holds output back and
 * pauses the guest, as it does when the output ring is full.
 */
export class OutputWindow {
  unacked = 0;
  readonly limit: number;

  // Not a parameter property: Node's type stripping (used by the unit tests)
  // cannot erase those.
  constructor(limit: number) {
    this.limit = limit;
  }

  /** Whether another chunk may be sent. */
  canSend(): boolean {
    return this.unacked < this.limit;
  }

  sent(bytes: number): void {
    this.unacked += bytes;
  }

  acked(bytes: number): void {
    this.unacked = Math.max(0, this.unacked - bytes);
  }
}
