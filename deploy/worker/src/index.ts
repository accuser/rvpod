/**
 * The Worker that serves rvpod.
 *
 * Why a Worker and not R2's public access: the page runs a machine on shared
 * memory, which a browser allows only on a cross-origin isolated page, and
 * that needs `Cross-Origin-Opener-Policy` and `Cross-Origin-Embedder-Policy`
 * on the document, plus `Cross-Origin-Resource-Policy` on everything it loads.
 * R2's public buckets cannot add headers. Everything is on one origin, so
 * `same-origin` suffices.
 *
 * What is served, and how it is cached:
 *
 * - `/` (and `/index.html`) is the current release's page. The release is
 *   named by the `RELEASE_ID` variable, which is set when the Worker is
 *   deployed: switching it is the one atomic step of a deploy, and
 *   `wrangler rollback` undoes it. The page is `no-cache` with an ETag, so a
 *   visitor revalidates it (a 304, no body) and picks up a new release.
 * - `/r/<release>/<path>` is everything the page loads: the bundle, the
 *   kernel, the root disk's manifest and chunks, the snapshot. A release is
 *   named by a hash of what it contains, so these paths never change meaning:
 *   `immutable`, a year. The page's `<meta name="rvpod-base">` points here.
 * - Behind both are objects in R2 named by the SHA-256 of their bytes
 *   (`blobs/<sha-256>`), and one small JSON file per release
 *   (`releases/<id>.json`) mapping each path to a blob. Nothing in R2 is
 *   ever overwritten with different content, and old releases and blobs stay,
 *   so a visitor whose page predates a deploy never loses a file it asks for.
 *
 * Chunks of the root disk (and of each image's, `images/<name>/chunks/`) are
 * named by their hash already, so `/r/<a release>/rootfs/chunks/<sha-256>`
 * needs no lookup of its own: it is
 * blob `<sha-256>`, under any release that exists (which is checked, from
 * memory after the first time, so an invented id costs no R2 read). That
 * keeps a chunk fetch to one R2 read.
 */

import { relayRoute, type RelayDeps, type RelayEnv } from "./relay-route.ts";

/** What the Worker needs from R2: a subset of `R2Bucket`, so tests can fake it. */
export interface Bucket {
  get(key: string, options?: { range?: Headers; onlyIf?: Headers }): Promise<BlobBody | BlobHead | null>;
  head(key: string): Promise<BlobHead | null>;
}

/** An R2 object without its body. */
export interface BlobHead {
  key: string;
  size: number;
}

/** An R2 object with its body. */
export interface BlobBody extends BlobHead {
  body: ReadableStream;
}

export interface Env extends RelayEnv {
  BUCKET: Bucket;
  /** The release `/` serves: 16 lower-case hex digits. */
  RELEASE_ID: string;
}

/** `releases/<id>.json`, which the build writes. */
export interface Release {
  format: 1;
  files: Record<string, { sha256: string; bytes: number; type: string }>;
}

const FORMAT = 1;
const RELEASE_RE = /^[0-9a-f]{16}$/;
const SHA_RE = /^[0-9a-f]{64}$/;
/** The root disk's chunks, and each image's (`images/<name>/chunks/`). */
const CHUNK_PATH = /^(?:rootfs|images\/[a-z0-9-]+)\/chunks\/([0-9a-f]{64})$/;

/** A year, which is as long as a cache is asked to keep anything. */
const IMMUTABLE = "public, max-age=31536000, immutable";
const PAGE_CACHE = "no-cache, no-transform";

/**
 * What the page needs, and nothing more: its own bundle and worker (a module
 * worker, and its own copy of the policy, since a worker takes the policy of
 * its script's response), the wasm module (`'wasm-unsafe-eval'`, not
 * `'unsafe-eval'`), `fetch` of the kernel, disk and snapshot from the same
 * origin, and inline styles (the page's own `<style>`, and the ones xterm.js
 * sets from script). No frames, no forms, no plugins, no other origin, and
 * `frame-ancestors 'none'` stops another site embedding the page, which COOP
 * does not.
 */
const CSP = (origin: string): string => [
  "default-src 'self'",
  "script-src 'self' 'wasm-unsafe-eval'",
  "worker-src 'self'",
  // `'self'` is enough for a WebSocket to the same host in current browsers;
  // Safari (before 15.4) does not count `wss:` as `'self'`, so it is named.
  `connect-src 'self' ${origin.replace(/^http/, "ws")}`,
  "style-src 'self' 'unsafe-inline'",
  "img-src 'self' data:",
  "object-src 'none'",
  "base-uri 'none'",
  "form-action 'none'",
  "frame-ancestors 'none'",
].join("; ");

/**
 * The headers every response carries, errors and 304s included. `same-origin`
 * is enough for the resource policy because the page and everything it loads
 * share an origin.
 */
const COMMON: Record<string, string> = {
  "Cross-Origin-Opener-Policy": "same-origin",
  "Cross-Origin-Embedder-Policy": "require-corp",
  "Cross-Origin-Resource-Policy": "same-origin",
  "X-Content-Type-Options": "nosniff",
  "Referrer-Policy": "no-referrer",
};

/**
 * Releases already read, by id. A release's file never changes, so a hit is
 * only ever a saving: one R2 read per release per isolate, not per request.
 * It holds a few small objects, so it is bounded only by a count.
 *
 * A release that is not there is remembered too, but briefly: a client that
 * asks for random ids would otherwise cost an R2 read each time. Ten seconds
 * bounds that and costs a release that is uploaded a moment after someone
 * asked for it one short wait.
 */
const releases = new Map<string, { value: Promise<Release | null>; until: number }>();
const MAX_CACHED_RELEASES = 64;
const MISS_MS = 10_000;

/**
 * Blobs known to be missing, for the same reason and the same time. Bounded,
 * oldest first, so a flood of random hashes cannot grow it without limit.
 */
const missing = new Map<string, number>();
const MAX_MISSING = 1000;

function respond(status: number, extra: Record<string, string>, body: BodyInit | null = null): Response {
  return new Response(body, { status, headers: { ...COMMON, ...extra } });
}

/** The same response with this site's Content-Security-Policy, which names its own `wss:` origin. */
function withCsp(response: Response, origin: string): Response {
  response.headers.set("Content-Security-Policy", CSP(origin));
  return response;
}

function plain(status: number, text: string, extra: Record<string, string> = {}): Response {
  return respond(status, { "Content-Type": "text/plain; charset=utf-8", "Cache-Control": "no-store", ...extra }, `${text}\n`);
}

/** Reads and checks a release's file, or `null` if it is not there or not one. */
async function loadRelease(bucket: Bucket, id: string): Promise<Release | null> {
  const object = await bucket.get(`releases/${id}.json`);
  if (!object || !("body" in object)) return null;
  let value: unknown;
  try {
    value = JSON.parse(await new Response(object.body).text());
  } catch {
    return null;
  }
  if (typeof value !== "object" || value === null) return null;
  const release = value as Partial<Release>;
  if (release.format !== FORMAT || typeof release.files !== "object" || release.files === null) return null;
  for (const entry of Object.values(release.files)) {
    if (typeof entry?.sha256 !== "string" || !SHA_RE.test(entry.sha256) || typeof entry.type !== "string") return null;
  }
  return release as Release;
}

function getRelease(bucket: Bucket, id: string): Promise<Release | null> {
  const cached = releases.get(id);
  if (cached && cached.until > Date.now()) return cached.value;
  if (releases.size >= MAX_CACHED_RELEASES) releases.delete(releases.keys().next().value as string);
  const entry = { value: undefined as unknown as Promise<Release | null>, until: Infinity };
  entry.value = loadRelease(bucket, id).then(
    (release) => {
      // A hit is kept for good; a miss for `MISS_MS`.
      if (!release) entry.until = Date.now() + MISS_MS;
      return release;
    },
    (error: unknown) => {
      // R2 failed: not a fact about the release, so not remembered.
      entry.until = 0;
      throw error;
    },
  );
  releases.set(id, entry);
  return entry.value;
}

/** Forgets what has been read and what is known to be missing. For tests. */
export function forgetReleases(): void {
  releases.clear();
  missing.clear();
}

/** True when `If-None-Match` names this ETag (or is `*`), so a 304 will do. */
function matches(header: string | null, etag: string): boolean {
  if (header === null) return false;
  if (header.trim() === "*") return true;
  const bare = (tag: string) => tag.trim().replace(/^W\//, "");
  return header.split(",").some((tag) => bare(tag) === etag);
}

/**
 * Parses a single `bytes=` range far enough to say whether it can be
 * satisfied, so that an unsatisfiable one is a 416 and not R2's error.
 * Multiple ranges are not supported (the page never asks for them) and are
 * served whole, which the standard allows.
 */
function parseRange(header: string, size: number): { start: number; end: number } | "whole" | "unsatisfiable" {
  const match = /^bytes=(\d*)-(\d*)$/.exec(header.trim());
  if (!match) return "whole";
  const [, first = "", last = ""] = match;
  if (first === "" && last === "") return "whole";
  if (first === "") {
    const n = Number(last);
    if (n === 0) return "unsatisfiable";
    return { start: Math.max(0, size - n), end: size - 1 };
  }
  const start = Number(first);
  if (start >= size) return "unsatisfiable";
  const end = last === "" ? size - 1 : Math.min(Number(last), size - 1);
  if (end < start) return "whole";
  return { start, end };
}

/**
 * A 404 under `/r/`: cached for a few seconds by the browser, so that a page
 * that asks again and again is answered by its own cache. (Not stored at the
 * edge: see `missingBlob`.)
 */
function notFoundRelease(): Response {
  return plain(404, "not found", { "Cache-Control": "public, max-age=10" });
}

function isMissing(key: string): boolean {
  const until = missing.get(key);
  if (until === undefined) return false;
  if (until > Date.now()) return true;
  missing.delete(key);
  return false;
}

/**
 * Remembers that `key` is not in R2. This is a per-isolate map and not
 * `caches.default`: it bounds what one isolate spends on hashes that are not
 * there, with no second code path to test against a cache this sandbox lacks,
 * and the per-isolate bound is what a rate-limiting rule on `/r/*` (see "Deploying" in the
 * README) completes, for a client that spreads its requests over many.
 */
function missingBlob(key: string): Response {
  if (missing.size >= MAX_MISSING) missing.delete(missing.keys().next().value as string);
  missing.set(key, Date.now() + MISS_MS);
  return notFoundRelease();
}

/** Serves blob `sha` as `type`, with the caching `cache` says. */
async function serveBlob(
  request: Request,
  env: Env,
  sha: string,
  type: string,
  cache: string,
): Promise<Response> {
  const etag = `"${sha}"`;
  const base: Record<string, string> = {
    "Content-Type": type,
    "Cache-Control": cache,
    ETag: etag,
    "Accept-Ranges": "bytes",
  };
  // The ETag is the content's hash, so a match needs no read of the object.
  if (matches(request.headers.get("If-None-Match"), etag)) return respond(304, base);

  const key = `blobs/${sha}`;
  // Under a release the answer is remembered (`missingBlob`); the page's own is not.
  const absent = () => (cache === IMMUTABLE ? missingBlob(key) : plain(404, "not found"));
  if (cache === IMMUTABLE && isMissing(key)) return notFoundRelease();
  if (request.method === "HEAD") {
    const head = await env.BUCKET.head(key);
    return head ? respond(200, { ...base, "Content-Length": String(head.size) }) : absent();
  }

  const wanted = request.headers.get("Range");
  // A range is honoured only for a plain GET: `If-Range` is not supported, so
  // a request that carries one is answered whole.
  if (wanted !== null && !request.headers.has("If-Range")) {
    const head = await env.BUCKET.head(key);
    if (!head) return absent();
    const range = parseRange(wanted, head.size);
    if (range === "unsatisfiable") return respond(416, { ...base, "Content-Range": `bytes */${head.size}` });
    if (range !== "whole") {
      const length = range.end - range.start + 1;
      const part = await env.BUCKET.get(key, { range: new Headers({ Range: `bytes=${range.start}-${range.end}` }) });
      if (!part || !("body" in part)) return absent();
      return respond(
        206,
        { ...base, "Content-Length": String(length), "Content-Range": `bytes ${range.start}-${range.end}/${head.size}` },
        part.body,
      );
    }
  }

  const object = await env.BUCKET.get(key);
  if (!object || !("body" in object)) return absent();
  return respond(200, { ...base, "Content-Length": String(object.size) }, object.body);
}

/**
 * Handles one request. Exported so the tests can call it with a fake bucket
 * (and, for the relay, fake `connect()` and WebSocket dependencies).
 */
export async function handle(request: Request, env: Env, relay?: () => Promise<RelayDeps>): Promise<Response> {
  const origin = new URL(request.url).origin;
  const path = new URL(request.url).pathname;
  if (path === "/relay" || path === "/relay/token") {
    const answer = relay ? await relayRoute(request, env, await relay()) : null;
    // The upgrade's own response is left as it is: its headers are not ours to set.
    return answer ? (answer.status === 101 ? answer : withCsp(addCommon(answer), origin)) : plain(404, "not found");
  }
  return withCsp(await handleStatic(request, env), origin);
}

/** The isolation headers, on a response that was made without them. */
function addCommon(response: Response): Response {
  for (const [name, value] of Object.entries(COMMON)) response.headers.set(name, value);
  return response;
}

async function handleStatic(request: Request, env: Env): Promise<Response> {
  if (request.method !== "GET" && request.method !== "HEAD") {
    return plain(405, "method not allowed", { Allow: "GET, HEAD" });
  }
  const url = new URL(request.url);
  const path = url.pathname;

  if (path === "/" || path === "/index.html") {
    if (!RELEASE_RE.test(env.RELEASE_ID ?? "")) return plain(503, "no release is configured");
    const release = await getRelease(env.BUCKET, env.RELEASE_ID);
    const page = release?.files["index.html"];
    if (!page) return plain(503, "the current release is not available");
    // `no-cache` is "revalidate every time", not "do not store": the ETag
    // makes it a 304 unless there has been a deploy. `no-transform` stops
    // Cloudflare's edge rewriting the HTML (e.g. injecting the Web Analytics
    // beacon), which would break the CSP and drop the ETag.
    return serveBlob(request, env, page.sha256, page.type, PAGE_CACHE);
  }

  const match = /^\/r\/([0-9a-f]{16})\/(.+)$/.exec(path);
  if (!match) return plain(404, "not found");
  const [, id = "", name = ""] = match;

  // Every path under `/r/` needs a release that exists (found once, then
  // remembered, so this is not an R2 read per request), so that an invented
  // id costs a map lookup and not a read.
  const release = await getRelease(env.BUCKET, id);
  if (!release) return notFoundRelease();

  const chunk = CHUNK_PATH.exec(name);
  if (chunk?.[1]) return serveBlob(request, env, chunk[1], "application/octet-stream", IMMUTABLE);

  // `hasOwn`, not `in` or `[]`: a path such as `constructor` is not a file.
  const file = Object.hasOwn(release.files, name) ? release.files[name] : undefined;
  if (!file) return notFoundRelease();
  return serveBlob(request, env, file.sha256, file.type, IMMUTABLE);
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    try {
      return await handle(request, env, async () => (await import("./relay-platform.ts")).workerDeps());
    } catch (error) {
      // R2 or the runtime failed: say so, and do not let a cache keep it.
      console.error("rvpod worker:", error);
      return withCsp(plain(502, "storage is unavailable, try again"), new URL(request.url).origin);
    }
  },
};
