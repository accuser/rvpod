import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { RULES, allows, isCanonicalName } from "../src/allowlist.ts";
import { DecodeError, MAX_DATA, Refusal, decode, encode, type Message } from "../src/protocol.ts";
import { Session, type Upstream } from "../src/relay.ts";
import { relayRoute, SUBPROTOCOL, type RelayDeps, type WebSocketLike } from "../src/relay-route.ts";
import { handle, type Env } from "../src/index.ts";
import { issueToken, verifyToken } from "../src/token.ts";

const hex = (bytes: Uint8Array) => [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");
const unhex = (text: string) => Uint8Array.from(text.match(/../g) ?? [], (h) => parseInt(h, 16));

// ---- The allow-list ------------------------------------------------------

test("the Worker's allow-list is the Rust crates' allowlist.txt, rule for rule", () => {
  const text = readFileSync(new URL("../../../crates/rvpod-relay-protocol/allowlist.txt", import.meta.url), "utf8");
  const parsed = text
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line !== "" && !line.startsWith("#"))
    .map((line) => {
      const [pattern, ports, ...extra] = line.split(/\s+/);
      assert.equal(extra.length, 0, line);
      return { pattern: pattern ?? "", ports: (ports ?? "").split(",").map(Number) };
    });
  assert.deepEqual([...RULES], parsed);
});

test("what the allow-list lets through, and nothing else", () => {
  for (const name of ["pypi.org", "files.pythonhosted.org", "github.com", "dl-cdn.alpinelinux.org"]) {
    assert.ok(allows(name, 443), name);
    assert.ok(!allows(name, 80), `${name}:80`);
    assert.ok(!allows(name, 22), `${name}:22`);
  }
  const refused = [
    "registry-1.docker.io",
    "docker.io",
    "ghcr.io",
    "evil.github.com",
    "github.com.evil.org",
    "notgithub.com",
    "pypi.org.",
    "PyPI.org",
    "127.0.0.1",
    "1.1.1.1",
    "0x7f.1",
    "127.1",
    "2130706433",
    "[::1]",
    "::1",
    "localhost",
    "pypi.org:443",
    " pypi.org",
    "pypi.org\n",
    "pypi.org\u0000.evil.org",
    "",
  ];
  for (const name of refused) assert.ok(!allows(name, 443), JSON.stringify(name));
});

test("suffix rules match below the suffix only", () => {
  const rules = [{ pattern: ".example.com", ports: [443] }];
  assert.ok(allows("a.example.com", 443, rules));
  assert.ok(allows("a.b.example.com", 443, rules));
  assert.ok(!allows("example.com", 443, rules));
  assert.ok(!allows("notexample.com", 443, rules));
});

test("canonical names: the same cases as rvpod-relay-protocol's", () => {
  for (const ok of ["pypi.org", "a-b.example.co.uk", "x1.io"]) assert.ok(isCanonicalName(ok), ok);
  for (const bad of ["", "localhost", "-a.org", "a-.org", "a..org", ".org", "a.org.", "a_b.org", "a.0x7f", "1.2.3.4", "a.123", "é.org", `${"a".repeat(64)}.org`, `${"a.".repeat(127)}org`]) {
    assert.ok(!isCanonicalName(bad), JSON.stringify(bad));
  }
});

// ---- The wire format -----------------------------------------------------

/** The same vectors as `the_wire_format_is_fixed` in rvpod-relay-protocol's tests. */
const VECTORS: [Message, string][] = [
  [{ type: "hello", version: 1, maxStreams: 16 }, "010100000010000000"],
  [{ type: "open", stream: 7, port: 443, name: "pypi.org" }, "1007000000bb0108707970692e6f7267"],
  [{ type: "opened", stream: 7 }, "1107000000"],
  [{ type: "refused", stream: 7, reason: Refusal.NotAllowed }, "120700000001"],
  [{ type: "data", stream: 7, bytes: new Uint8Array([1, 2, 3]) }, "2007000000010203"],
  [{ type: "credit", stream: 7, bytes: 65536 }, "210700000000000100"],
  [{ type: "shutdown", stream: 7 }, "3007000000"],
  [{ type: "reset", stream: 7 }, "3107000000"],
];

test("the wire format is fixed (shared vectors)", () => {
  for (const [message, expected] of VECTORS) {
    assert.equal(hex(encode(message)), expected, message.type);
    assert.deepEqual(decode(unhex(expected)), message);
  }
});

test("damaged messages are refused", () => {
  assert.throws(() => decode(new Uint8Array()), DecodeError);
  assert.throws(() => decode(new Uint8Array([0x99])), DecodeError);
  for (const [message, expected] of VECTORS) {
    if (message.type === "data") continue;
    const bytes = unhex(expected);
    assert.throws(() => decode(bytes.subarray(0, bytes.length - 1)), DecodeError, message.type);
    assert.throws(() => decode(new Uint8Array([...bytes, 0])), DecodeError, message.type);
  }
  assert.throws(() => decode(new Uint8Array([0x20, 1, 0, 0, 0])), DecodeError, "empty data");
  assert.throws(() => decode(new Uint8Array(5 + MAX_DATA + 1).fill(0, 1).with(0, 0x20)), DecodeError, "big data");
  assert.ok(decode(new Uint8Array(5 + MAX_DATA).fill(0, 1).with(0, 0x20)));
  assert.throws(() => decode(new Uint8Array([0x12, 1, 0, 0, 0, 9])), DecodeError);
  assert.throws(() => decode(new Uint8Array([0x10, 1, 0, 0, 0, 0xbb, 1, 2, 0xff, 0xfe])), DecodeError);
  assert.throws(() => decode(new Uint8Array([0x10, 1, 0, 0, 0, 0xbb, 1, 9, 97])), DecodeError);
});

// ---- Tokens --------------------------------------------------------------

const KEY = "test-key-not-a-real-one";

test("a token is good for its address, until it expires, and for nobody else", async () => {
  const t0 = 1_800_000_000_000;
  const { token, expires } = await issueToken(KEY, "203.0.113.7", t0);
  assert.equal(expires, t0 / 1000 + 3600);
  assert.match(token, /^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/);
  assert.ok(!token.includes("203.0.113.7"));
  assert.ok(await verifyToken(KEY, token, "203.0.113.7", t0 + 1000));
  assert.ok(!(await verifyToken(KEY, token, "203.0.113.8", t0 + 1000)), "another address");
  assert.ok(!(await verifyToken(KEY, token, "203.0.113.7", t0 + 3600_000)), "expired");
  assert.ok(!(await verifyToken("another-key", token, "203.0.113.7", t0)), "another key");
});

test("damaged tokens are refused", async () => {
  const t0 = 1_800_000_000_000;
  const { token } = await issueToken(KEY, "1.2.3.4", t0);
  const [payload = "", mac = ""] = token.split(".");
  const forged = Buffer.from(JSON.stringify({ v: 1, exp: 9_999_999_999, ip: "x" })).toString("base64url");
  for (const bad of ["", ".", "a.b.c", `${payload}`, `${payload}.`, `.${mac}`, `${forged}.${mac}`, `${payload}.${mac.slice(0, -2)}`, `${payload}x.${mac}`, "x".repeat(600), "é.é"]) {
    assert.ok(!(await verifyToken(KEY, bad, "1.2.3.4", t0)), bad.slice(0, 20));
  }
});

// ---- A session, against a fake far end -----------------------------------

class FakeUpstream implements Upstream {
  received: number[] = [];
  closed = false;
  writerClosed = false;
  toGuest!: ReadableStreamDefaultController<Uint8Array>;
  readable = new ReadableStream<Uint8Array>({ start: (c) => void (this.toGuest = c) });
  writable = new WritableStream<Uint8Array>({
    write: (chunk) => void this.received.push(...chunk),
    close: () => void (this.writerClosed = true),
  });
  opened: Promise<unknown>;
  open!: () => void;
  fail!: (e: Error) => void;
  host: string;
  port: number;
  constructor(host: string, port: number, immediate: boolean) {
    this.host = host;
    this.port = port;
    this.opened = new Promise((resolve, reject) => {
      this.open = () => resolve(undefined);
      this.fail = reject;
    });
    if (immediate) this.open();
  }
  close() {
    this.closed = true;
  }
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 5));

function rig(options: { limits?: Partial<import("../src/relay.ts").Limits>; immediate?: boolean; now?: () => number } = {}) {
  const sent: Message[] = [];
  const closes: [number, string][] = [];
  const upstreams: FakeUpstream[] = [];
  const session = new Session({
    send: (bytes) => void sent.push(decode(bytes)),
    close: (code, reason) => void closes.push([code, reason]),
    connect: (host, port) => {
      const up = new FakeUpstream(host, port, options.immediate ?? true);
      upstreams.push(up);
      return up;
    },
    limits: options.limits,
    now: options.now,
  });
  const feed = (m: Message) => session.message(encode(m));
  const open = async (stream: number, name = "pypi.org", port = 443) => {
    feed({ type: "open", stream, port, name });
    await tick();
  };
  return { session, sent, closes, upstreams, feed, open };
}

test("the relay speaks first, and says how many streams it allows", () => {
  const { session, sent } = rig();
  session.start();
  assert.deepEqual(sent, [{ type: "hello", version: 1, maxStreams: 16 }]);
});

test("an allowed name opens, bytes go both ways, and credit is returned", async () => {
  const { sent, feed, open, upstreams } = rig();
  await open(1);
  assert.deepEqual(sent, [{ type: "opened", stream: 1 }]);
  assert.deepEqual([upstreams[0]?.host, upstreams[0]?.port], ["pypi.org", 443]);

  feed({ type: "data", stream: 1, bytes: new Uint8Array([1, 2, 3]) });
  await tick();
  assert.deepEqual(upstreams[0]?.received, [1, 2, 3]);
  assert.deepEqual(sent.at(-1), { type: "credit", stream: 1, bytes: 3 });

  upstreams[0]?.toGuest.enqueue(new Uint8Array([9, 8]));
  await tick();
  assert.deepEqual(sent.at(-1), { type: "data", stream: 1, bytes: new Uint8Array([9, 8]) });
});

test("everything not on the list is refused, and nothing is connected to", async () => {
  const { sent, open, upstreams, session } = rig();
  const cases: [string, number][] = [
    ["example.org", 443],
    ["registry-1.docker.io", 443],
    ["127.0.0.1", 443],
    ["93.184.216.34", 443],
    ["0x7f.1", 443],
    ["localhost", 443],
    ["PYPI.ORG", 443],
    ["pypi.org", 80],
    ["pypi.org", 22],
    ["github.com.evil.org", 443],
    ["", 443],
  ];
  let id = 0;
  for (const [name, port] of cases) await open(++id, name, port);
  assert.equal(upstreams.length, 0);
  assert.equal(session.openStreams, 0);
  assert.deepEqual(
    sent,
    cases.map((_, i) => ({ type: "refused", stream: i + 1, reason: Refusal.NotAllowed })),
  );
});

test("stream numbers must increase: going back closes the session", async () => {
  const { feed, open, closes, session, sent } = rig();
  await open(5);
  await open(6);
  feed({ type: "open", stream: 6, port: 443, name: "pypi.org" });
  assert.deepEqual(closes, [[1002, "stream numbers must increase"]]);
  assert.ok(session.isEnded);
  // And nothing more is done once it has ended.
  const before = sent.length;
  feed({ type: "open", stream: 9, port: 443, name: "pypi.org" });
  await tick();
  assert.equal(sent.length, before);
});

test("at most the allowed streams are open at once, and the rest are refused as over the limit", async () => {
  const { open, sent, upstreams, feed } = rig({ limits: { maxStreams: 2 } });
  await open(1);
  await open(2);
  await open(3);
  assert.deepEqual(sent.at(-1), { type: "refused", stream: 3, reason: Refusal.Limit });
  assert.equal(upstreams.length, 2);
  feed({ type: "reset", stream: 1 });
  await open(4);
  assert.deepEqual(sent.at(-1), { type: "opened", stream: 4 });
  assert.ok(upstreams[0]?.closed);
});

test("a session opens at most its total of streams", async () => {
  const { open, sent } = rig({ limits: { maxTotalStreams: 2 } });
  await open(1);
  await open(2);
  await open(3);
  assert.deepEqual(sent.at(-1), { type: "refused", stream: 3, reason: Refusal.Limit });
});

test("a connection that fails or is slow is refused as unreachable", async () => {
  const slow = rig({ immediate: false, limits: { connectTimeoutMs: 20 } });
  slow.feed({ type: "open", stream: 1, port: 443, name: "pypi.org" });
  await new Promise((r) => setTimeout(r, 60));
  assert.deepEqual(slow.sent, [{ type: "refused", stream: 1, reason: Refusal.Unreachable }]);
  assert.ok(slow.upstreams[0]?.closed);

  const failing = rig({ immediate: false });
  failing.feed({ type: "open", stream: 1, port: 443, name: "pypi.org" });
  failing.upstreams[0]?.fail(new Error("refused"));
  await tick();
  assert.deepEqual(failing.sent, [{ type: "refused", stream: 1, reason: Refusal.Unreachable }]);
});

test("the guest sending beyond its credit, or before Opened, has its stream reset", async () => {
  const early = rig({ immediate: false });
  early.feed({ type: "open", stream: 1, port: 443, name: "pypi.org" });
  early.feed({ type: "data", stream: 1, bytes: new Uint8Array([1]) });
  await tick();
  assert.deepEqual(early.sent, [{ type: "reset", stream: 1 }]);

  const { open, feed, sent, upstreams } = rig();
  await open(1);
  // Stall the far end so no credit is returned, then overspend the window.
  const chunk = new Uint8Array(MAX_DATA);
  for (let i = 0; i < 4; i++) feed({ type: "data", stream: 1, bytes: chunk });
  feed({ type: "data", stream: 1, bytes: new Uint8Array([1]) });
  await tick();
  assert.ok(sent.some((m) => m.type === "reset" && m.stream === 1));
  assert.ok(upstreams[0]?.closed);
});

test("the relay sends no more than the guest granted, and goes on when it grants more", async () => {
  const { open, feed, sent, upstreams } = rig();
  await open(1);
  const big = new Uint8Array(70_000).fill(5);
  upstreams[0]?.toGuest.enqueue(big);
  await tick();
  const sentBytes = () => sent.filter((m) => m.type === "data").reduce((n, m) => n + (m.type === "data" ? m.bytes.length : 0), 0);
  assert.equal(sentBytes(), 65536);
  assert.ok(sent.every((m) => m.type !== "data" || m.bytes.length <= MAX_DATA));
  feed({ type: "credit", stream: 1, bytes: 10_000 });
  await tick();
  assert.equal(sentBytes(), 70_000);
});

test("half-close both ways, then the stream is gone", async () => {
  const { open, feed, sent, upstreams, session } = rig();
  await open(1);
  feed({ type: "shutdown", stream: 1 });
  await tick();
  assert.ok(upstreams[0]?.writerClosed);
  upstreams[0]?.toGuest.close();
  await tick();
  assert.deepEqual(sent.at(-1), { type: "shutdown", stream: 1 });
  assert.equal(session.openStreams, 0);
});

test("messages for streams that do not exist are ignored; messages only a relay sends end the session", async () => {
  const { feed, sent, closes } = rig();
  feed({ type: "data", stream: 99, bytes: new Uint8Array([1]) });
  feed({ type: "credit", stream: 99, bytes: 5 });
  feed({ type: "shutdown", stream: 99 });
  feed({ type: "reset", stream: 99 });
  await tick();
  assert.deepEqual(sent, []);
  assert.deepEqual(closes, []);
  feed({ type: "opened", stream: 1 });
  assert.equal(closes[0]?.[0], 1002);
});

test("garbage closes the session; so does a message that is too big", () => {
  const a = rig();
  a.session.message(new Uint8Array([0x99, 1, 2]));
  assert.equal(a.closes[0]?.[0], 1002);
  const b = rig();
  b.session.message(new Uint8Array(20_000));
  assert.equal(b.closes[0]?.[0], 1009);
});

test("the byte limit ends the session", async () => {
  const { open, feed, closes, upstreams } = rig({ limits: { maxBytes: 100 } });
  await open(1);
  feed({ type: "data", stream: 1, bytes: new Uint8Array(60) });
  feed({ type: "data", stream: 1, bytes: new Uint8Array(60) });
  assert.deepEqual(closes, [[1008, "byte limit"]]);
  await tick();
  assert.ok(upstreams[0]?.closed);
});

test("an idle session ends, and so does one that has been open too long", () => {
  let now = 0;
  const idle = rig({ now: () => now, limits: { idleMs: 1000, maxSessionMs: 10_000 } });
  now = 999;
  idle.session.tick();
  assert.deepEqual(idle.closes, []);
  now = 1000;
  idle.session.tick();
  assert.deepEqual(idle.closes, [[1000, "idle"]]);

  now = 0;
  const long = rig({ now: () => now, limits: { idleMs: 1000, maxSessionMs: 10_000 } });
  for (now = 500; now <= 10_000; now += 500) long.feed({ type: "credit", stream: 1, bytes: 1 }); // never idle
  long.session.tick();
  assert.deepEqual(long.closes, [[1000, "session time limit"]]);
});

test("when the WebSocket goes, every connection is closed", async () => {
  const { open, upstreams, session, closes } = rig();
  await open(1);
  await open(2);
  session.closed();
  assert.ok(upstreams.every((u) => u.closed));
  assert.deepEqual(closes, []);
});

// ---- The routes ----------------------------------------------------------

class FakeSocket implements WebSocketLike {
  listeners: Record<string, ((event: { data: unknown }) => void)[]> = {};
  sent: Uint8Array[] = [];
  closed: [number | undefined, string | undefined] | null = null;
  addEventListener(type: string, listener: (event: { data: unknown }) => void) {
    (this.listeners[type] ??= []).push(listener);
  }
  send(data: ArrayBuffer | Uint8Array) {
    this.sent.push(data instanceof Uint8Array ? data : new Uint8Array(data));
  }
  close(code?: number, reason?: string) {
    this.closed = [code, reason];
  }
  emit(type: string, data?: unknown) {
    for (const l of this.listeners[type] ?? []) l({ data });
  }
}

function deps() {
  const socket = new FakeSocket();
  const connects: [string, number][] = [];
  const accepted: string[] = [];
  const d: RelayDeps = {
    connect: (host, port) => {
      connects.push([host, port]);
      return new FakeUpstream(host, port, true);
    },
    accept: (_request, protocol) => {
      accepted.push(protocol);
      return { response: new Response(null, { status: 200, headers: { "Sec-WebSocket-Protocol": protocol } }), socket };
    },
    setInterval: () => 0,
    clearInterval: () => {},
  };
  return { d, socket, connects, accepted };
}

const ORIGIN = "https://rvpod.test";
const env = { RELAY_TOKEN_KEY: KEY };
const ip = { "CF-Connecting-IP": "203.0.113.7" };

async function token(): Promise<string> {
  const { d } = deps();
  const response = await relayRoute(new Request(`${ORIGIN}/relay/token`, { method: "POST", headers: { Origin: ORIGIN, ...ip } }), env, d);
  assert.equal(response?.status, 200);
  assert.equal(response?.headers.get("Cache-Control"), "no-store");
  const body = (await response?.json()) as { token: string; expires: number };
  assert.ok(body.expires > Date.now() / 1000);
  return body.token;
}

const upgrade = (headers: Record<string, string>) =>
  new Request(`${ORIGIN}/relay`, { headers: { Upgrade: "websocket", Origin: ORIGIN, ...ip, ...headers } });

test("paths other than the relay's are not the relay's", async () => {
  assert.equal(await relayRoute(new Request(`${ORIGIN}/`), env, deps().d), null);
  assert.equal(await relayRoute(new Request(`${ORIGIN}/relayx`), env, deps().d), null);
});

test("with no key, the relay is off", async () => {
  for (const path of ["/relay", "/relay/token"]) {
    assert.equal((await relayRoute(upgrade({}), {}, deps().d))?.status, 503, path);
  }
});

test("tokens are issued to this site's pages only, by POST", async () => {
  const { d } = deps();
  const post = (headers: Record<string, string>, method = "POST") => relayRoute(new Request(`${ORIGIN}/relay/token`, { method, headers }), env, d);
  assert.equal((await post({ Origin: ORIGIN }))?.status, 200);
  assert.equal((await post({}))?.status, 403, "no Origin");
  assert.equal((await post({ Origin: "https://evil.example" }))?.status, 403);
  assert.equal((await post({ Origin: "http://rvpod.test" }))?.status, 403, "scheme");
  assert.equal((await post({ Origin: ORIGIN }, "GET"))?.status, 405);
});

test("the upgrade needs this site's origin, the subprotocol and a good token for this address", async () => {
  const good = await token();
  const t = (headers: Record<string, string>) => relayRoute(upgrade(headers), env, deps().d).then((r) => r?.status);
  const proto = `${SUBPROTOCOL}, ${good}`;
  assert.equal(await t({ "Sec-WebSocket-Protocol": proto }), 200);
  assert.equal(await t({ "Sec-WebSocket-Protocol": proto, Origin: "https://evil.example" }), 403);
  assert.equal(await t({ "Sec-WebSocket-Protocol": proto.replace(" ", ""), Origin: "" }), 403, "no origin");
  assert.equal(await t({ "Sec-WebSocket-Protocol": proto, "CF-Connecting-IP": "198.51.100.1" }), 401, "another address");
  assert.equal(await t({}), 401, "no token");
  assert.equal(await t({ "Sec-WebSocket-Protocol": SUBPROTOCOL }), 401);
  assert.equal(await t({ "Sec-WebSocket-Protocol": good }), 401, "no subprotocol");
  assert.equal(await t({ "Sec-WebSocket-Protocol": `${SUBPROTOCOL}, ${good}x` }), 401, "damaged");
  assert.equal(await t({ "Sec-WebSocket-Protocol": `${SUBPROTOCOL}, ${good}, extra` }), 401);
  assert.equal((await relayRoute(new Request(`${ORIGIN}/relay`, { headers: { Origin: ORIGIN } }), env, deps().d))?.status, 426);
  assert.equal((await relayRoute(new Request(`${ORIGIN}/relay`, { method: "POST", headers: { Upgrade: "websocket" } }), env, deps().d))?.status, 405);
});

test("a rate limiter, when there is one, is asked about the address", async () => {
  const asked: string[] = [];
  const limited = { ...env, RELAY_LIMITER: { limit: async ({ key }: { key: string }) => (asked.push(key), { success: false }) } };
  const r = await relayRoute(new Request(`${ORIGIN}/relay/token`, { method: "POST", headers: { Origin: ORIGIN, ...ip } }), limited, deps().d);
  assert.equal(r?.status, 429);
  assert.deepEqual(asked, ["203.0.113.7"]);
});

test("an accepted connection is a session: Hello first, Opens by name only, binary only", async () => {
  const good = await token();
  const { d, socket, connects, accepted } = deps();
  const response = await relayRoute(upgrade({ "Sec-WebSocket-Protocol": `${SUBPROTOCOL}, ${good}` }), env, d);
  assert.equal(response?.headers.get("Sec-WebSocket-Protocol"), SUBPROTOCOL);
  assert.deepEqual(accepted, [SUBPROTOCOL]);
  assert.deepEqual(decode(socket.sent[0] ?? new Uint8Array()), { type: "hello", version: 1, maxStreams: 16 });

  socket.emit("message", encode({ type: "open", stream: 1, port: 443, name: "169.254.169.254" }).buffer);
  socket.emit("message", encode({ type: "open", stream: 2, port: 443, name: "pypi.org" }).buffer);
  await tick();
  assert.deepEqual(connects, [["pypi.org", 443]]);
  assert.deepEqual(socket.sent.slice(1).map((b) => decode(b)), [
    { type: "refused", stream: 1, reason: Refusal.NotAllowed },
    { type: "opened", stream: 2 },
  ]);

  socket.emit("message", "text");
  await tick();
  assert.equal(socket.closed?.[0], 1003);
});

// ---- Through the Worker's handler ----------------------------------------

test("the Worker routes /relay, adds the policy headers with this site's wss origin, and 404s without the platform", async () => {
  const bucket = { get: async () => null, head: async () => null };
  const e: Env = { BUCKET: bucket, RELEASE_ID: "0123456789abcdef", RELAY_TOKEN_KEY: KEY };
  const { d } = deps();
  const post = new Request(`${ORIGIN}/relay/token`, { method: "POST", headers: { Origin: ORIGIN } });
  const response = await handle(post, e, async () => d);
  assert.equal(response.status, 200);
  assert.ok(response.headers.get("Content-Security-Policy")?.includes("connect-src 'self' wss://rvpod.test;"));
  assert.equal(response.headers.get("Cross-Origin-Embedder-Policy"), "require-corp");
  assert.equal((await handle(new Request(`${ORIGIN}/relay`), e)).status, 404);
  // Elsewhere nothing changed: a POST to the page is still refused.
  assert.equal((await handle(new Request(`${ORIGIN}/`, { method: "POST" }), e, async () => d)).status, 405);
  // Over plain http (wrangler dev) the origin is a ws: one.
  const local = await handle(new Request("http://localhost:8787/relay/token", { method: "POST", headers: { Origin: "http://localhost:8787" } }), e, async () => d);
  assert.ok(local.headers.get("Content-Security-Policy")?.includes("connect-src 'self' ws://localhost:8787;"));
});
