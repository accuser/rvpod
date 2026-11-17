/**
 * The relay protocol's messages, as `rvpod-relay-protocol` encodes them (see
 * that crate's documentation for the whole protocol). One WebSocket message is
 * one protocol message. The wire bytes are pinned by the same hex vectors in
 * both crates' tests.
 */

export const VERSION = 1;
/** The most bytes in one `Data` message. */
export const MAX_DATA = 16 << 10;
/** The credit each direction of a stream starts with. */
export const INITIAL_CREDIT = 64 << 10;
/** The longest message a host may send: a `Data` at its largest. */
export const MAX_MESSAGE = 1 + 4 + MAX_DATA;

export const Refusal = { NotAllowed: 1, Unreachable: 2, Limit: 3, Invalid: 4 } as const;
export type RefusalReason = (typeof Refusal)[keyof typeof Refusal];

export type Message =
  | { type: "hello"; version: number; maxStreams: number }
  | { type: "open"; stream: number; port: number; name: string }
  | { type: "opened"; stream: number }
  | { type: "refused"; stream: number; reason: RefusalReason }
  | { type: "data"; stream: number; bytes: Uint8Array }
  | { type: "credit"; stream: number; bytes: number }
  | { type: "shutdown"; stream: number }
  | { type: "reset"; stream: number };

/** A message that is not one this version would send. */
export class DecodeError extends Error {}

export function encode(message: Message): Uint8Array {
  const out = (length: number) => {
    const bytes = new Uint8Array(length);
    return { bytes, view: new DataView(bytes.buffer) };
  };
  switch (message.type) {
    case "hello": {
      const { bytes, view } = out(9);
      bytes[0] = 0x01;
      view.setUint32(1, message.version, true);
      view.setUint32(5, message.maxStreams, true);
      return bytes;
    }
    case "open": {
      const name = new TextEncoder().encode(message.name).slice(0, 255);
      const { bytes, view } = out(8 + name.length);
      bytes[0] = 0x10;
      view.setUint32(1, message.stream, true);
      view.setUint16(5, message.port, true);
      bytes[7] = name.length;
      bytes.set(name, 8);
      return bytes;
    }
    case "opened": {
      const { bytes, view } = out(5);
      bytes[0] = 0x11;
      view.setUint32(1, message.stream, true);
      return bytes;
    }
    case "refused": {
      const { bytes, view } = out(6);
      bytes[0] = 0x12;
      view.setUint32(1, message.stream, true);
      bytes[5] = message.reason;
      return bytes;
    }
    case "data": {
      const { bytes, view } = out(5 + message.bytes.length);
      bytes[0] = 0x20;
      view.setUint32(1, message.stream, true);
      bytes.set(message.bytes, 5);
      return bytes;
    }
    case "credit": {
      const { bytes, view } = out(9);
      bytes[0] = 0x21;
      view.setUint32(1, message.stream, true);
      view.setUint32(5, message.bytes, true);
      return bytes;
    }
    case "shutdown":
    case "reset": {
      const { bytes, view } = out(5);
      bytes[0] = message.type === "shutdown" ? 0x30 : 0x31;
      view.setUint32(1, message.stream, true);
      return bytes;
    }
  }
}

/** Reads one message from the whole of `bytes`. Throws `DecodeError` for anything this version would not send. */
export function decode(bytes: Uint8Array): Message {
  if (bytes.length === 0) throw new DecodeError("empty message");
  const kind = bytes[0];
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const exactly = (length: number) => {
    if (bytes.length !== length) throw new DecodeError(bytes.length < length ? "message cut short" : "bytes after the last field");
  };
  switch (kind) {
    case 0x01:
      exactly(9);
      return { type: "hello", version: view.getUint32(1, true), maxStreams: view.getUint32(5, true) };
    case 0x10: {
      if (bytes.length < 8) throw new DecodeError("message cut short");
      const length = bytes[7] ?? 0;
      exactly(8 + length);
      let name: string;
      try {
        name = new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(bytes.subarray(8));
      } catch {
        throw new DecodeError("name is not UTF-8");
      }
      return { type: "open", stream: view.getUint32(1, true), port: view.getUint16(5, true), name };
    }
    case 0x11:
      exactly(5);
      return { type: "opened", stream: view.getUint32(1, true) };
    case 0x12: {
      exactly(6);
      const reason = bytes[5] ?? 0;
      if (reason < 1 || reason > 4) throw new DecodeError("unknown refusal reason");
      return { type: "refused", stream: view.getUint32(1, true), reason: reason as RefusalReason };
    }
    case 0x20: {
      if (bytes.length < 5) throw new DecodeError("message cut short");
      const length = bytes.length - 5;
      if (length === 0 || length > MAX_DATA) throw new DecodeError("data of a wrong length");
      return { type: "data", stream: view.getUint32(1, true), bytes: bytes.subarray(5) };
    }
    case 0x21:
      exactly(9);
      return { type: "credit", stream: view.getUint32(1, true), bytes: view.getUint32(5, true) };
    case 0x30:
      exactly(5);
      return { type: "shutdown", stream: view.getUint32(1, true) };
    case 0x31:
      exactly(5);
      return { type: "reset", stream: view.getUint32(1, true) };
    default:
      throw new DecodeError(`unknown message type ${kind}`);
  }
}
