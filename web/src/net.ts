/**
 * The guest's network, as the worker sees it: the WebSocket to the relay, and
 * the glue between it and the machine's network stack (`rvpod-net`, in the
 * wasm).
 *
 * The stack ends the guest's TCP connections and says what the relay should
 * open, as protocol messages (`rvpod-relay-protocol`); this carries them over
 * one WebSocket to the Worker's `/relay`, and brings the relay's messages
 * back. TLS runs in the guest, so what crosses is ciphertext. Nothing here
 * decides what the guest may reach: the stack's allow-list and the relay's do.
 *
 * Networking is best effort. A relay that cannot be reached (no key
 * configured, the network down, a token refused) leaves the machine running
 * without it: the guest's lookups fail at once, as with networking off, and
 * the page's indicator says why. A relay that goes away is reconnected, with a
 * growing wait, because a session lasts an hour at most.
 */

import type { NetworkSpec, NetworkState } from "./protocol.ts";

/** The subprotocol the relay selects; the token is offered beside it. */
export const SUBPROTOCOL = "rvpod.relay.1";

/** What the manager needs of the machine. */
export interface NetVm {
  netStart(extra: string, seed: number, nowMs: number): void;
  netConnecting(): void;
  netClosed(): void;
  netMessage(bytes: Uint8Array): void;
  netPump(nowMs: number): boolean;
  netTake(): Uint8Array;
  netState(): number;
  netPollDelay(nowMs: number): number;
}

export interface NetEvents {
  /** The indicator's state changed. */
  state(state: NetworkState, detail?: string): void;
  /** Something arrived or changed: the machine should run, not sleep. */
  activity(): void;
}

/** Splits what `netTake` returns (each message after a little-endian `u32` length). */
export function splitMessages(packed: Uint8Array): Uint8Array[] {
  const out: Uint8Array[] = [];
  const view = new DataView(packed.buffer, packed.byteOffset, packed.byteLength);
  for (let at = 0; at + 4 <= packed.length; ) {
    const length = view.getUint32(at, true);
    at += 4;
    if (at + length > packed.length) break;
    out.push(packed.subarray(at, at + length));
    at += length;
  }
  return out;
}

const MIN_RETRY_MS = 2000;
const MAX_RETRY_MS = 60_000;

export class Network {
  private socket: WebSocket | undefined;
  private inbox: Uint8Array[] = [];
  private current: NetworkState = "off";
  private retryMs = MIN_RETRY_MS;
  private timer: ReturnType<typeof setTimeout> | undefined;
  private stopped = false;
  private vm: NetVm | undefined;

  private readonly spec: NetworkSpec;
  private readonly events: NetEvents;

  constructor(spec: NetworkSpec, events: NetEvents) {
    this.spec = spec;
    this.events = events;
  }

  /** Turns the machine's network on and starts connecting. */
  start(vm: NetVm): void {
    this.vm = vm;
    vm.netStart(this.spec.extraRules ?? "", Math.floor(Math.random() * 2 ** 52), performance.now());
    this.set("connecting");
    void this.connect();
  }

  stop(): void {
    this.stopped = true;
    if (this.timer !== undefined) clearTimeout(this.timer);
    try {
      this.socket?.close(1000, "stopped");
    } catch {
      // already closed
    }
    this.socket = undefined;
  }

  get state(): NetworkState {
    return this.current;
  }

  private set(state: NetworkState, detail?: string): void {
    if (state === this.current && detail === undefined) return;
    this.current = state;
    this.events.state(state, detail);
  }

  private async connect(): Promise<void> {
    if (this.stopped) return;
    let token: string;
    try {
      const response = await fetch(this.spec.tokenUrl, { method: "POST", cache: "no-store", credentials: "same-origin" });
      if (response.status === 503 || response.status === 404) {
        // The relay is not there, or has no key: not worth asking again.
        this.set("unavailable", "the relay is not available on this site");
        return;
      }
      if (!response.ok) throw new Error(`the relay's token answered ${response.status}`);
      token = ((await response.json()) as { token: string }).token;
    } catch (error) {
      this.retry(String(error instanceof Error ? error.message : error));
      return;
    }
    if (this.stopped) return;
    let socket: WebSocket;
    try {
      socket = new WebSocket(this.spec.relayUrl, [SUBPROTOCOL, token]);
    } catch (error) {
      this.retry(String(error instanceof Error ? error.message : error));
      return;
    }
    socket.binaryType = "arraybuffer";
    this.socket = socket;
    let opened = false;
    socket.onopen = () => {
      opened = true;
      this.inbox = [];
      this.vm?.netConnecting();
      this.events.activity();
    };
    socket.onmessage = (event: MessageEvent) => {
      if (event.data instanceof ArrayBuffer) {
        this.inbox.push(new Uint8Array(event.data));
        this.events.activity();
      }
    };
    socket.onclose = (event: CloseEvent) => {
      if (this.socket !== socket) return;
      this.socket = undefined;
      this.vm?.netClosed();
      this.events.activity();
      if (this.stopped) return;
      this.retry(opened ? `the relay closed the connection (${event.code} ${event.reason})`.trim() : "could not reach the relay");
    };
    socket.onerror = () => {
      // `onclose` follows and says what to do.
    };
  }

  private retry(detail: string): void {
    if (this.stopped) return;
    this.set("failed", detail);
    const wait = this.retryMs;
    this.retryMs = Math.min(this.retryMs * 2, MAX_RETRY_MS);
    this.timer = setTimeout(() => void this.connect(), wait);
  }

  /**
   * Runs between slices of the guest: gives the stack what has come from the
   * relay, runs it, sends what it has to say. Returns whether the guest may
   * have work (a frame moved or a message was handled), so the caller runs it
   * rather than sleeps.
   */
  service(vm: NetVm): boolean {
    let busy = false;
    for (const message of this.inbox.splice(0)) {
      busy = true;
      try {
        vm.netMessage(message);
      } catch (error) {
        // The relay broke the protocol (the stack has reset everything): drop the transport.
        this.socket?.close(1002, "protocol error");
        this.set("failed", `the relay broke the protocol: ${String(error)}`);
        break;
      }
    }
    if (vm.netPump(performance.now())) busy = true;
    const out = splitMessages(vm.netTake());
    const socket = this.socket;
    if (socket && socket.readyState === WebSocket.OPEN) {
      for (const message of out) socket.send(new Uint8Array(message));
    }
    const up = vm.netState() === 2;
    if (up && this.current !== "up") {
      this.retryMs = MIN_RETRY_MS;
      this.set("up");
    }
    return busy || out.length > 0;
  }

  /** Milliseconds until the stack needs to run again, or `undefined`. */
  pollDelay(vm: NetVm): number | undefined {
    const delay = vm.netPollDelay(performance.now());
    return delay >= 0 ? delay : undefined;
  }
}
