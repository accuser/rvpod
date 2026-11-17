import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { beforeEach, mock, test } from "node:test";

import { forgetReleases, handle, type Bucket, type Env } from "../src/index.ts";

// The Worker's request handling against a fake bucket. `wrangler dev`, with a
// real (local) R2, is the other half of the testing: see "Deploying" in the
// README.

const sha = (data: string | Uint8Array) => createHash("sha256").update(data).digest("hex");

/** Enough of R2 for the Worker: whole objects and single ranges, and a count of reads. */
class FakeBucket implements Bucket {
  objects = new Map<string, Uint8Array>();
  reads: string[] = [];

  put(key: string, data: string | Uint8Array): void {
    this.objects.set(key, typeof data === "string" ? new TextEncoder().encode(data) : data);
  }

  async head(key: string) {
    this.reads.push(`head ${key}`);
    const data = this.objects.get(key);
    return data ? { key, size: data.length } : null;
  }

  async get(key: string, options?: { range?: Headers }) {
    this.reads.push(`get ${key}`);
    const data = this.objects.get(key);
    if (!data) return null;
    let bytes = data;
    const range = /^bytes=(\d+)-(\d+)$/.exec(options?.range?.get("Range") ?? "");
    if (range) bytes = data.slice(Number(range[1]), Number(range[2]) + 1);
    return { key, size: data.length, body: new Blob([bytes]).stream() };
  }
}

const PAGE = "<!doctype html><title>rvpod</title>";
const KERNEL = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
const MANIFEST = '{"id":"x"}';
const CHUNK = new Uint8Array(1000).fill(7);
const RELEASE = "0123456789abcdef";

function seeded(): { env: Env; bucket: FakeBucket } {
  const bucket = new FakeBucket();
  const files = {
    "index.html": { data: PAGE, type: "text/html; charset=utf-8" },
    "dist/main.js": { data: "console.log(1)", type: "text/javascript; charset=utf-8" },
    Image: { data: KERNEL, type: "application/octet-stream" },
    "rootfs/manifest.json": { data: MANIFEST, type: "application/json" },
  };
  const release: Record<string, unknown> = {};
  for (const [name, { data, type }] of Object.entries(files)) {
    const hash = sha(data);
    bucket.put(`blobs/${hash}`, data);
    release[name] = { sha256: hash, bytes: typeof data === "string" ? data.length : data.length, type };
  }
  bucket.put(`blobs/${sha(CHUNK)}`, CHUNK);
  bucket.put(`releases/${RELEASE}.json`, JSON.stringify({ format: 1, files: release }));
  return { env: { BUCKET: bucket, RELEASE_ID: RELEASE }, bucket };
}

const get = (env: Env, path: string, init: RequestInit = {}) => handle(new Request(`https://rvpod.test${path}`, init), env);

beforeEach(() => forgetReleases());

function assertIsolationHeaders(response: Response): void {
  assert.equal(response.headers.get("Cross-Origin-Opener-Policy"), "same-origin");
  assert.equal(response.headers.get("Cross-Origin-Embedder-Policy"), "require-corp");
  assert.equal(response.headers.get("Cross-Origin-Resource-Policy"), "same-origin");
  assert.equal(response.headers.get("X-Content-Type-Options"), "nosniff");
  assert.equal(response.headers.get("Content-Security-Policy"), CSP);
}

/** The policy, written out: a change to it is a change to this test too. */
const CSP =
  "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; connect-src 'self' wss://rvpod.test; " +
  "style-src 'self' 'unsafe-inline'; img-src 'self' data:; object-src 'none'; base-uri 'none'; " +
  "form-action 'none'; frame-ancestors 'none'";

test("the page is the current release's, revalidated every time", async () => {
  const { env } = seeded();
  for (const path of ["/", "/index.html"]) {
    const response = await get(env, path);
    assert.equal(response.status, 200);
    assert.equal(await response.text(), PAGE);
    assert.equal(response.headers.get("Content-Type"), "text/html; charset=utf-8");
    assert.equal(response.headers.get("Cache-Control"), "no-cache, no-transform");
    assert.equal(response.headers.get("ETag"), `"${sha(PAGE)}"`);
    assertIsolationHeaders(response);
  }
});

test("a matching If-None-Match is a 304 with the same headers and no read of the page", async () => {
  const { env, bucket } = seeded();
  await get(env, "/"); // reads the release
  bucket.reads.length = 0;
  const response = await get(env, "/", { headers: { "If-None-Match": `"${sha(PAGE)}"` } });
  assert.equal(response.status, 304);
  assert.equal(await response.text(), "");
  assert.equal(response.headers.get("ETag"), `"${sha(PAGE)}"`);
  assertIsolationHeaders(response);
  assert.deepEqual(bucket.reads, []);
  // A weak form, a list and * all match; another tag does not.
  for (const tag of [`W/"${sha(PAGE)}"`, `"other", "${sha(PAGE)}"`, "*"]) {
    assert.equal((await get(env, "/", { headers: { "If-None-Match": tag } })).status, 304, tag);
  }
  assert.equal((await get(env, "/", { headers: { "If-None-Match": '"other"' } })).status, 200);
});

test("release files are immutable, typed and carry the isolation headers", async () => {
  const { env } = seeded();
  const js = await get(env, `/r/${RELEASE}/dist/main.js`);
  assert.equal(js.status, 200);
  assert.equal(await js.text(), "console.log(1)");
  assert.equal(js.headers.get("Content-Type"), "text/javascript; charset=utf-8");
  assert.equal(js.headers.get("Cache-Control"), "public, max-age=31536000, immutable");
  assert.equal(js.headers.get("Content-Length"), "14");
  assertIsolationHeaders(js);

  const kernel = await get(env, `/r/${RELEASE}/Image`);
  assert.deepEqual(new Uint8Array(await kernel.arrayBuffer()), KERNEL);
  const manifest = await get(env, `/r/${RELEASE}/rootfs/manifest.json`);
  assert.equal(manifest.headers.get("Content-Type"), "application/json");
});

test("a chunk is served by its hash under a release that exists, after one lookup of the release", async () => {
  const { env, bucket } = seeded();
  const other = "fedcba9876543210";
  bucket.put(`releases/${other}.json`, JSON.stringify({ format: 1, files: {} }));
  bucket.reads.length = 0;
  const response = await get(env, `/r/${other}/rootfs/chunks/${sha(CHUNK)}`);
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("Cache-Control"), "public, max-age=31536000, immutable");
  assert.equal(response.headers.get("Content-Type"), "application/octet-stream");
  assert.equal(new Uint8Array(await response.arrayBuffer()).length, 1000);
  assert.deepEqual(bucket.reads, [`get releases/${other}.json`, `get blobs/${sha(CHUNK)}`]);
  // The release is remembered: the next chunk is one read.
  bucket.reads.length = 0;
  await get(env, `/r/${other}/rootfs/chunks/${sha(CHUNK)}`);
  assert.deepEqual(bucket.reads, [`get blobs/${sha(CHUNK)}`]);
  // Not there, and not a hash.
  assert.equal((await get(env, `/r/${RELEASE}/rootfs/chunks/${"0".repeat(64)}`)).status, 404);
  assert.equal((await get(env, `/r/${RELEASE}/rootfs/chunks/not-a-hash`)).status, 404);
  assert.equal((await get(env, `/r/${RELEASE}/rootfs/chunks/${sha(CHUNK).toUpperCase()}`)).status, 404);
});

test("an image's chunks are served by hash like the root disk's, and nothing else under images/ is a chunk", async () => {
  const { env, bucket } = seeded();
  await get(env, `/r/${RELEASE}/dist/main.js`); // the release is looked up once
  bucket.reads.length = 0;
  const response = await get(env, `/r/${RELEASE}/images/python/chunks/${sha(CHUNK)}`);
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("Cache-Control"), "public, max-age=31536000, immutable");
  assert.equal(new Uint8Array(await response.arrayBuffer()).length, 1000);
  assert.deepEqual(bucket.reads, [`get blobs/${sha(CHUNK)}`]);
  // Only a name a release made, in lower case, and only under chunks/.
  assert.equal((await get(env, `/r/${RELEASE}/images/Python/chunks/${sha(CHUNK)}`)).status, 404);
  assert.equal((await get(env, `/r/${RELEASE}/images/python/other/${sha(CHUNK)}`)).status, 404);
  assert.equal((await get(env, `/r/${RELEASE}/images/python/chunks/not-a-hash`)).status, 404);
  assert.equal((await get(env, `/r/${RELEASE}/images/../chunks/${sha(CHUNK)}`)).status, 404);
});

test("an unknown release is one R2 read for ten seconds, and a chunk under it is none", async () => {
  mock.timers.enable({ apis: ["Date"], now: 1_000_000 });
  try {
    const { env, bucket } = seeded();
    bucket.reads.length = 0;
    const ghost = "ffffffffffffffff";
    for (let i = 0; i < 5; i++) {
      const response = await get(env, `/r/${ghost}/rootfs/chunks/${sha(CHUNK)}`);
      assert.equal(response.status, 404);
      assert.equal(response.headers.get("Cache-Control"), "public, max-age=10");
      assertIsolationHeaders(response);
      assert.equal((await get(env, `/r/${ghost}/Image`)).status, 404);
    }
    // One read of the release's file, and the chunk was never looked for.
    assert.deepEqual(bucket.reads, [`get releases/${ghost}.json`]);

    // Ten seconds on it is asked again, and finds a release uploaded since.
    mock.timers.tick(10_001);
    bucket.put(`releases/${ghost}.json`, JSON.stringify({ format: 1, files: {} }));
    assert.equal((await get(env, `/r/${ghost}/rootfs/chunks/${sha(CHUNK)}`)).status, 200);
  } finally {
    mock.timers.reset();
  }
});

test("a blob that is not in R2 is one read for ten seconds, then asked for again", async () => {
  mock.timers.enable({ apis: ["Date"], now: 2_000_000 });
  try {
    const { env, bucket } = seeded();
    await get(env, `/r/${RELEASE}/dist/main.js`); // the release is read
    bucket.reads.length = 0;
    const url = `/r/${RELEASE}/rootfs/chunks/${"b".repeat(64)}`;
    for (let i = 0; i < 4; i++) assert.equal((await get(env, url)).status, 404);
    assert.deepEqual(bucket.reads, [`get blobs/${"b".repeat(64)}`]);
    mock.timers.tick(10_001);
    await get(env, url);
    assert.equal(bucket.reads.length, 2);
    // The page's own 404 is not remembered or cached.
    bucket.objects.delete(`blobs/${sha(PAGE)}`);
    const page = await get(env, "/");
    assert.equal(page.status, 404);
    assert.equal(page.headers.get("Cache-Control"), "no-store");
  } finally {
    mock.timers.reset();
  }
});

test("the page carries a Content-Security-Policy that allows what it needs and no other origin", async () => {
  const { env } = seeded();
  const policy = (await get(env, "/")).headers.get("Content-Security-Policy") ?? "";
  assert.ok(policy.includes("script-src 'self' 'wasm-unsafe-eval'"));
  assert.ok(policy.includes("worker-src 'self'"));
  assert.ok(policy.includes("frame-ancestors 'none'"));
  assert.ok(!policy.includes("'unsafe-eval'") && !/https?:|\*/.test(policy));
  // The worker's script has it too, since a worker takes its own response's policy.
  assert.equal((await get(env, `/r/${RELEASE}/dist/main.js`)).headers.get("Content-Security-Policy"), policy);
});

test("HEAD answers with the headers and the size, and no body", async () => {
  const { env } = seeded();
  const response = await get(env, `/r/${RELEASE}/rootfs/manifest.json`, { method: "HEAD" });
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("Content-Length"), String(MANIFEST.length));
  assert.equal(await response.text(), "");
  assertIsolationHeaders(response);
  assert.equal((await get(env, `/r/${RELEASE}/nothing`, { method: "HEAD" })).status, 404);
  assert.equal((await get(env, "/", { method: "HEAD" })).headers.get("Cache-Control"), "no-cache, no-transform");
});

test("Range: a part, a suffix, an open end, and an unsatisfiable range", async () => {
  const { env } = seeded();
  const url = `/r/${RELEASE}/Image`;
  const part = await get(env, url, { headers: { Range: "bytes=2-4" } });
  assert.equal(part.status, 206);
  assert.equal(part.headers.get("Content-Range"), "bytes 2-4/10");
  assert.equal(part.headers.get("Content-Length"), "3");
  assert.deepEqual([...new Uint8Array(await part.arrayBuffer())], [3, 4, 5]);
  assertIsolationHeaders(part);

  const suffix = await get(env, url, { headers: { Range: "bytes=-3" } });
  assert.equal(suffix.headers.get("Content-Range"), "bytes 7-9/10");
  const open = await get(env, url, { headers: { Range: "bytes=8-" } });
  assert.deepEqual([...new Uint8Array(await open.arrayBuffer())], [9, 10]);
  const clamped = await get(env, url, { headers: { Range: "bytes=8-99" } });
  assert.equal(clamped.headers.get("Content-Range"), "bytes 8-9/10");

  const beyond = await get(env, url, { headers: { Range: "bytes=10-" } });
  assert.equal(beyond.status, 416);
  assert.equal(beyond.headers.get("Content-Range"), "bytes */10");
  // What is not understood is served whole, as the standard allows.
  for (const odd of ["bytes=0-1,4-5", "items=1-2", "bytes=5-2"]) {
    const whole = await get(env, url, { headers: { Range: odd } });
    assert.equal(whole.status, 200, odd);
    assert.equal(new Uint8Array(await whole.arrayBuffer()).length, 10, odd);
  }
});

test("unknown paths, other releases and odd names are 404, and not cached", async () => {
  const { env } = seeded();
  for (const path of [
    "/favicon.ico",
    "/dist/main.js",
    `/r/${RELEASE}/`,
    `/r/${RELEASE}/missing`,
    `/r/${RELEASE}/constructor`,
    `/r/${RELEASE}/__proto__`,
    `/r/${RELEASE}/dist%2F..%2FImage`,
    "/r/0000000000000000/Image",
    "/r/short/Image",
    `/r/${RELEASE}/blobs/${sha(PAGE)}`,
  ]) {
    const response = await get(env, path);
    assert.equal(response.status, 404, path);
    assert.equal(response.headers.get("Cache-Control"), /^\/r\/[0-9a-f]{16}\/.+/.test(path) ? "public, max-age=10" : "no-store", path);
    assertIsolationHeaders(response);
  }
});

test("only GET and HEAD", async () => {
  const { env } = seeded();
  for (const method of ["POST", "PUT", "DELETE", "PATCH"]) {
    const response = await get(env, "/", { method, body: method === "DELETE" ? undefined : "x" });
    assert.equal(response.status, 405, method);
    assert.equal(response.headers.get("Allow"), "GET, HEAD");
  }
});

test("without a usable release the page is 503, and a release uploaded later is found", async () => {
  mock.timers.enable({ apis: ["Date"], now: 3_000_000 });
  const bucket = new FakeBucket();
  const env: Env = { BUCKET: bucket, RELEASE_ID: RELEASE };
  assert.equal((await get(env, "/")).status, 503);
  assert.equal((await get({ ...env, RELEASE_ID: "nope" }, "/")).status, 503);
  // A damaged release file is the same as a missing one.
  bucket.put(`releases/${RELEASE}.json`, "{not json");
  assert.equal((await get(env, "/")).status, 503);
  mock.timers.tick(10_001);
  const { bucket: good } = seeded();
  bucket.objects = good.objects;
  try {
    assert.equal((await get(env, "/")).status, 200);
  } finally {
    mock.timers.reset();
  }
});

test("a release is read once per isolate, not once per request", async () => {
  const { env, bucket } = seeded();
  for (let i = 0; i < 5; i++) await get(env, `/r/${RELEASE}/dist/main.js`);
  assert.equal(bucket.reads.filter((r) => r.startsWith("get releases/")).length, 1);
});

test("a failing bucket is a 502 that is not cached", async () => {
  const { default: worker } = await import("../src/index.ts");
  const broken: Env = {
    RELEASE_ID: RELEASE,
    BUCKET: {
      get: () => Promise.reject(new Error("R2 is down")),
      head: () => Promise.reject(new Error("R2 is down")),
    },
  };
  const original = console.error;
  console.error = () => undefined;
  try {
    const response = await worker.fetch(new Request(`https://rvpod.test/r/${RELEASE}/rootfs/chunks/${"a".repeat(64)}`), broken);
    assert.equal(response.status, 502);
    assert.equal(response.headers.get("Cache-Control"), "no-store");
    assertIsolationHeaders(response);
  } finally {
    console.error = original;
  }
});
