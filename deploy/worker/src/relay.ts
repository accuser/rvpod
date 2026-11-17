/**
 * One relay session: the far end of one guest's WebSocket.
 *
 * The guest's network stack (`rvpod-net`) opens a stream for each TCP
 * connection its guest makes, naming a host and a port. This turns each into a
 * real TCP connection with Cloudflare's `connect()`, and moves bytes both ways
 * under the credit flow control the protocol defines. It knows nothing of
 * WebSockets or of `connect()` itself: it is given a way to send a message
 * and a way to connect, so that the tests can run it against fakes.
 *
 * What it will not do, whatever it is asked:
 *
 * - connect to anything that is not a canonical hostname on the allow-list
 *   and a port that name is allowed (so never an address: `allows` refuses
 *   every address, in every notation);
 * - hold more than `maxStreams` connections open, or open more than
 *   `maxTotalStreams` in a session;
 * - move more than `maxBytes` (both ways together), or stay up more than
 *   `maxSessionMs`, or be silent for more than `idleMs`;
 * - send a guest more than it has been given credit for, or take more from the
 *   guest than it granted: either is a protocol error, which resets the stream.
 *
 * Stream numbers must strictly increase. A message that cannot be decoded, or
 * one that only a relay should send, closes the session.
 */

import { type Rule, RULES, allows } from "./allowlist.ts";
import { DecodeError, INITIAL_CREDIT, MAX_DATA, MAX_MESSAGE, Refusal, VERSION, decode, encode, type Message } from "./protocol.ts";

/** A connection to a far end: the subset of `cloudflare:sockets`'s `Socket` that this uses. */
export interface Upstream {
  readable: ReadableStream<Uint8Array>;
  writable: WritableStream<Uint8Array>;
  /** Settles when the connection is open (or has failed). */
  opened: Promise<unknown>;
  close(): Promise<void> | void;
}

export type Connect = (hostname: string, port: number) => Upstream;

export interface Limits {
  /** Connections open at once. */
  maxStreams: number;
  /** Connections opened in all, in one session. */
  maxTotalStreams: number;
  /** Bytes moved, both directions together. */
  maxBytes: number;
  /** Silence, in milliseconds, after which a session ends. */
  idleMs: number;
  /** A session's length, in milliseconds. */
  maxSessionMs: number;
  /** How long a connection may take to open. */
  connectTimeoutMs: number;
}

export const DEFAULT_LIMITS: Limits = {
  maxStreams: 16,
  maxTotalStreams: 512,
  maxBytes: 1024 * 1024 * 1024,
  idleMs: 120_000,
  maxSessionMs: 3_600_000,
  connectTimeoutMs: 10_000,
};

export interface SessionOptions {
  send(bytes: Uint8Array): void;
  /** Ends the WebSocket, with a close code (1000 to 4999) and a short reason. */
  close(code: number, reason: string): void;
  connect: Connect;
  limits?: Partial<Limits>;
  rules?: readonly Rule[];
  now?: () => number;
}

interface Stream {
  id: number;
  upstream: Upstream | null;
  writer: WritableStreamDefaultWriter<Uint8Array> | null;
  opened: boolean;
  dead: boolean;
  /** Bytes the guest may still send us. */
  guestCredit: number;
  /** Bytes we may still send the guest. */
  ourCredit: number;
  wake: (() => void) | null;
  guestShut: boolean;
  ourShut: boolean;
  /** Writes to the far end, in order. */
  writes: Promise<void>;
}

export class Session {
  private readonly o: SessionOptions;
  private readonly limits: Limits;
  private readonly rules: readonly Rule[];
  private readonly now: () => number;
  private readonly streams = new Map<number, Stream>();
  private lastStream = 0;
  private totalStreams = 0;
  private bytes = 0;
  private readonly startedAt: number;
  private lastActive: number;
  private ended = false;

  constructor(options: SessionOptions) {
    this.o = options;
    this.limits = { ...DEFAULT_LIMITS, ...options.limits };
    this.rules = options.rules ?? RULES;
    this.now = options.now ?? Date.now;
    this.startedAt = this.lastActive = this.now();
  }

  /** The relay speaks first. */
  start(): void {
    this.send({ type: "hello", version: VERSION, maxStreams: this.limits.maxStreams });
  }

  get openStreams(): number {
    return this.streams.size;
  }

  get isEnded(): boolean {
    return this.ended;
  }

  /** Called now and then: ends a session that has been silent or open too long. */
  tick(): void {
    if (this.ended) return;
    const now = this.now();
    if (now - this.startedAt >= this.limits.maxSessionMs) this.end(1000, "session time limit");
    else if (now - this.lastActive >= this.limits.idleMs) this.end(1000, "idle");
  }

  /** The WebSocket has closed or failed: let everything go. */
  closed(): void {
    this.end(null, "");
  }

  /** One WebSocket message. Returns at once: connecting and writing go on in the background. */
  message(data: Uint8Array): void {
    if (this.ended) return;
    this.lastActive = this.now();
    if (data.length > MAX_MESSAGE) return this.end(1009, "message too big");
    let message: Message;
    try {
      message = decode(data);
    } catch (error) {
      return this.end(1002, error instanceof DecodeError ? error.message : "bad message");
    }
    switch (message.type) {
      case "open":
        return this.open(message.stream, message.port, message.name);
      case "data":
        return this.guestData(message.stream, message.bytes);
      case "credit": {
        const stream = this.streams.get(message.stream);
        if (stream && !stream.dead) {
          stream.ourCredit = Math.min(stream.ourCredit + message.bytes, 2 ** 32);
          stream.wake?.();
        }
        return;
      }
      case "shutdown":
        return this.guestShutdown(message.stream);
      case "reset":
        return this.drop(message.stream);
      // Only a relay says these.
      case "hello":
      case "opened":
      case "refused":
        return this.end(1002, "message from the wrong side");
    }
  }

  private send(message: Message): void {
    if (!this.ended) this.o.send(encode(message));
  }

  private count(bytes: number): boolean {
    this.bytes += bytes;
    if (this.bytes > this.limits.maxBytes) {
      this.end(1008, "byte limit");
      return false;
    }
    return true;
  }

  private open(id: number, port: number, name: string): void {
    // Strictly increasing, so that a number never means two connections. Not
    // answered with `Refused`: that would speak for a stream that may exist.
    if (id <= this.lastStream) return this.end(1002, "stream numbers must increase");
    this.lastStream = id;
    const refuse = (reason: (typeof Refusal)[keyof typeof Refusal]) => this.send({ type: "refused", stream: id, reason });
    if (!allows(name, port, this.rules)) return refuse(Refusal.NotAllowed);
    if (this.streams.size >= this.limits.maxStreams || this.totalStreams >= this.limits.maxTotalStreams) {
      return refuse(Refusal.Limit);
    }
    this.totalStreams += 1;
    const stream: Stream = {
      id,
      upstream: null,
      writer: null,
      opened: false,
      dead: false,
      guestCredit: INITIAL_CREDIT,
      ourCredit: INITIAL_CREDIT,
      wake: null,
      guestShut: false,
      ourShut: false,
      writes: Promise.resolve(),
    };
    this.streams.set(id, stream);
    void this.connectStream(stream, name, port);
  }

  private async connectStream(stream: Stream, name: string, port: number): Promise<void> {
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const upstream = this.o.connect(name, port);
      stream.upstream = upstream;
      const timeout = new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new Error("connect timed out")), this.limits.connectTimeoutMs);
      });
      await Promise.race([upstream.opened, timeout]);
    } catch {
      clearTimeout(timer);
      if (!stream.dead) {
        this.send({ type: "refused", stream: stream.id, reason: Refusal.Unreachable });
        this.finish(stream);
      }
      return;
    }
    clearTimeout(timer);
    if (stream.dead || !stream.upstream) return;
    stream.opened = true;
    stream.writer = stream.upstream.writable.getWriter();
    this.send({ type: "opened", stream: stream.id });
    void this.pump(stream, stream.upstream.readable.getReader());
  }

  /** The far end to the guest, as far as the guest has credit for. */
  private async pump(stream: Stream, reader: ReadableStreamDefaultReader<Uint8Array>): Promise<void> {
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done || stream.dead) break;
        for (let at = 0; at < value.length; ) {
          while (stream.ourCredit <= 0 && !stream.dead) {
            await new Promise<void>((resolve) => (stream.wake = resolve));
          }
          if (stream.dead) return;
          const n = Math.min(value.length - at, stream.ourCredit, MAX_DATA);
          stream.ourCredit -= n;
          if (!this.count(n)) return;
          this.send({ type: "data", stream: stream.id, bytes: value.subarray(at, at + n) });
          at += n;
        }
        this.lastActive = this.now();
      }
    } catch {
      if (!stream.dead) {
        this.send({ type: "reset", stream: stream.id });
        this.finish(stream);
      }
      return;
    }
    if (stream.dead) return;
    stream.ourShut = true;
    this.send({ type: "shutdown", stream: stream.id });
    if (stream.guestShut) this.finish(stream);
  }

  private guestData(id: number, bytes: Uint8Array): void {
    const stream = this.streams.get(id);
    if (!stream) return; // a stream that has ended: ignored
    // Data before `Opened`, after `Shutdown`, or beyond the credit granted.
    if (!stream.opened || !stream.writer || stream.guestShut || bytes.length > stream.guestCredit) {
      this.send({ type: "reset", stream: id });
      this.finish(stream);
      return;
    }
    if (!this.count(bytes.length)) return;
    stream.guestCredit -= bytes.length;
    const writer = stream.writer;
    const copy = bytes.slice(); // the message's buffer is not ours to keep
    stream.writes = stream.writes
      .then(() => writer.write(copy))
      .then(() => {
        if (stream.dead) return;
        // Passed on: the guest may send that much again.
        stream.guestCredit += copy.length;
        this.send({ type: "credit", stream: id, bytes: copy.length });
      })
      .catch(() => {
        if (!stream.dead) {
          this.send({ type: "reset", stream: id });
          this.finish(stream);
        }
      });
  }

  private guestShutdown(id: number): void {
    const stream = this.streams.get(id);
    if (!stream || stream.guestShut) return;
    stream.guestShut = true;
    const writer = stream.writer;
    if (writer) {
      stream.writes = stream.writes
        .then(() => writer.close())
        .then(() => {
          if (stream.ourShut) this.finish(stream);
        })
        .catch(() => this.finish(stream));
    }
  }

  /** The guest reset a stream: gone, and not answered. */
  private drop(id: number): void {
    const stream = this.streams.get(id);
    if (stream) this.finish(stream);
  }

  /** Releases a stream: its connection, and its place among the open ones. */
  private finish(stream: Stream): void {
    if (stream.dead) return;
    stream.dead = true;
    this.streams.delete(stream.id);
    stream.wake?.();
    const upstream = stream.upstream;
    if (upstream) {
      try {
        void Promise.resolve(upstream.close()).catch(() => {});
      } catch {
        // already closed
      }
    }
  }

  private end(code: number | null, reason: string): void {
    if (this.ended) return;
    this.ended = true;
    for (const stream of [...this.streams.values()]) this.finish(stream);
    if (code !== null) this.o.close(code, reason);
  }
}
