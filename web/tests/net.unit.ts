import assert from "node:assert/strict";
import { test } from "node:test";

import { Network, splitMessages, type NetVm } from "../src/net.ts";
import type { NetworkState } from "../src/protocol.ts";

test("messages are split out of what the stack hands over", () => {
  const packed = new Uint8Array([2, 0, 0, 0, 9, 8, 1, 0, 0, 0, 7]);
  assert.deepEqual(splitMessages(packed).map((m) => [...m]), [[9, 8], [7]]);
  assert.deepEqual(splitMessages(new Uint8Array()), []);
  // A length that runs past the end is not a message.
  assert.deepEqual(splitMessages(new Uint8Array([5, 0, 0, 0, 1])), []);
});

class FakeVm implements NetVm {
  calls: string[] = [];
  state = 0;
  taken = new Uint8Array();
  messages: Uint8Array[] = [];
  moved = false;
  netStart(extra: string) {
    this.calls.push(`start ${JSON.stringify(extra)}`);
  }
  netConnecting() {
    this.calls.push("connecting");
  }
  netClosed() {
    this.calls.push("closed");
  }
  netMessage(bytes: Uint8Array) {
    this.messages.push(bytes);
  }
  netPump() {
    return this.moved;
  }
  netTake() {
    const out = this.taken;
    this.taken = new Uint8Array();
    return out;
  }
  netState() {
    return this.state;
  }
  netPollDelay() {
    return -1;
  }
}

class FakeSocket {
  static last: FakeSocket;
  static OPEN = 1;
  readyState = 1;
  binaryType = "";
  sent: Uint8Array[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: unknown }) => void) | null = null;
  onclose: ((e: { code: number; reason: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  url: string;
  protocols: string[];
  constructor(url: string, protocols: string[]) {
    this.url = url;
    this.protocols = protocols;
    FakeSocket.last = this;
  }
  send(data: Uint8Array) {
    this.sent.push(data);
  }
  close() {
    this.readyState = 3;
  }
}

function install(fetchStatus: number) {
  const g = globalThis as Record<string, unknown>;
  const saved = { fetch: g.fetch, WebSocket: g.WebSocket };
  g.fetch = async () => new Response(JSON.stringify({ token: "tok" }), { status: fetchStatus });
  g.WebSocket = FakeSocket;
  return () => Object.assign(g, saved);
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 5));

test("a relay with no key is reported as not available, and not asked again", async () => {
  const restore = install(503);
  try {
    const states: NetworkState[] = [];
    const net = new Network({ tokenUrl: "http://x/relay/token", relayUrl: "ws://x/relay" }, { state: (s) => states.push(s), activity: () => {} });
    net.start(new FakeVm());
    await tick();
    assert.deepEqual(states, ["connecting", "unavailable"]);
    net.stop();
  } finally {
    restore();
  }
});

test("the socket offers the subprotocol and the token; messages go in and out; Hello makes it up", async () => {
  const restore = install(200);
  try {
    const states: NetworkState[] = [];
    let activity = 0;
    const vm = new FakeVm();
    const net = new Network({ tokenUrl: "http://x/relay/token", relayUrl: "ws://x/relay", extraRules: "fetch.test 80" }, { state: (s) => states.push(s), activity: () => activity++ });
    net.start(vm);
    await tick();
    const socket = FakeSocket.last;
    assert.deepEqual(socket.protocols, ["rvpod.relay.1", "tok"]);
    assert.equal(socket.binaryType, "arraybuffer");
    socket.onopen?.();
    assert.deepEqual(vm.calls, ['start "fetch.test 80"', "connecting"]);

    socket.onmessage?.({ data: new Uint8Array([1, 2, 3]).buffer });
    assert.ok(activity >= 2);
    vm.state = 2;
    vm.taken = new Uint8Array([1, 0, 0, 0, 42]);
    assert.equal(net.service(vm), true);
    assert.deepEqual(vm.messages.map((m) => [...m]), [[1, 2, 3]]);
    assert.deepEqual(socket.sent.map((m) => [...m]), [[42]]);
    assert.deepEqual(states, ["connecting", "up"]);

    // The relay goes: the stack is told, and the indicator says it is trying again.
    socket.onclose?.({ code: 1006, reason: "" });
    assert.equal(vm.calls.at(-1), "closed");
    assert.equal(net.state, "failed");
    net.stop();
  } finally {
    restore();
  }
});
