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
 * Chunks of the root disk are named by their hash already, so
 * `/r/<any release>/rootfs/chunks/<sha-256>` needs no lookup: it is blob
 * `<sha-256>`. That also keeps a chunk fetch to one R2 read.
 */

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

export interface Env {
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
const CHUNK_PATH = /^rootfs\/chunks\/([0-9a-f]{64})$/;

/** A year, which is as long as a cache is asked to keep anything. */
const IMMUTABLE = "public, max-age=31536000, immutable";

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
 * Releases already read, by id. A release's file never changes, so this is
 * only ever a saving: one R2 read per release per isolate, not per request.
 * It holds a few small objects, so it is not bounded further than this.
 */
const releases = new Map<string, Promise<Release | null>>();
const MAX_CACHED_RELEASES = 8;

function respond(status: number, extra: Record<string, string>, body: BodyInit | null = null): Response {
  return new Response(body, { status, headers: { ...COMMON, ...extra } });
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
  let found = releases.get(id);
  if (!found) {
    if (releases.size >= MAX_CACHED_RELEASES) releases.delete(releases.keys().next().value as string);
    found = loadRelease(bucket, id).then((release) => {
      // A miss is not remembered: the release may be uploaded a moment later.
      if (!release) releases.delete(id);
      return release;
    }, (error: unknown) => {
      releases.delete(id);
      throw error;
    });
    releases.set(id, found);
  }
  return found;
}

/** Forgets the releases read so far. For tests. */
export function forgetReleases(): void {
  releases.clear();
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
  if (request.method === "HEAD") {
    const head = await env.BUCKET.head(key);
    return head ? respond(200, { ...base, "Content-Length": String(head.size) }) : plain(404, "not found");
  }

  const wanted = request.headers.get("Range");
  // A range is honoured only for a plain GET: `If-Range` is not supported, so
  // a request that carries one is answered whole.
  if (wanted !== null && !request.headers.has("If-Range")) {
    const head = await env.BUCKET.head(key);
    if (!head) return plain(404, "not found");
    const range = parseRange(wanted, head.size);
    if (range === "unsatisfiable") return respond(416, { ...base, "Content-Range": `bytes */${head.size}` });
    if (range !== "whole") {
      const length = range.end - range.start + 1;
      const part = await env.BUCKET.get(key, { range: new Headers({ Range: `bytes=${range.start}-${range.end}` }) });
      if (!part || !("body" in part)) return plain(404, "not found");
      return respond(
        206,
        { ...base, "Content-Length": String(length), "Content-Range": `bytes ${range.start}-${range.end}/${head.size}` },
        part.body,
      );
    }
  }

  const object = await env.BUCKET.get(key);
  if (!object || !("body" in object)) return plain(404, "not found");
  return respond(200, { ...base, "Content-Length": String(object.size) }, object.body);
}

/** Handles one request. Exported so the tests can call it with a fake bucket. */
export async function handle(request: Request, env: Env): Promise<Response> {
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
    // makes it a 304 unless there has been a deploy.
    return serveBlob(request, env, page.sha256, page.type, "no-cache");
  }

  const match = /^\/r\/([0-9a-f]{16})\/(.+)$/.exec(path);
  if (!match) return plain(404, "not found");
  const [, id = "", name = ""] = match;

  const chunk = CHUNK_PATH.exec(name);
  if (chunk?.[1]) return serveBlob(request, env, chunk[1], "application/octet-stream", IMMUTABLE);

  const release = await getRelease(env.BUCKET, id);
  // `hasOwn`, not `in` or `[]`: a path such as `constructor` is not a file.
  const file = release && Object.hasOwn(release.files, name) ? release.files[name] : undefined;
  if (!file) return plain(404, "not found");
  return serveBlob(request, env, file.sha256, file.type, IMMUTABLE);
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    try {
      return await handle(request, env);
    } catch (error) {
      // R2 or the runtime failed: say so, and do not let a cache keep it.
      console.error("rvpod worker:", error);
      return plain(502, "storage is unavailable, try again");
    }
  },
};
