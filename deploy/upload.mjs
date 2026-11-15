// Uploads the objects of a staged release (see stage.mjs) to R2, skipping
// those already there.
//
//   CLOUDFLARE_API_TOKEN=… CLOUDFLARE_ACCOUNT_ID=… \
//     node deploy/upload.mjs [--plan target/deploy/plan.json] [--bucket rvpod] [--root DIR] [--dry-run]
//
// Objects are named by the hash of their bytes, so an object that exists is
// the object wanted: there is nothing to compare, and the question is only
// "is the key there?". It is answered by listing the bucket's `blobs/` prefix
// with the Cloudflare API's list-objects call (`GET .../objects?prefix=&cursor=`,
// one request per page of up to 1000 keys: one or two requests for the
// whole root disk), and only the missing objects are sent, with the API's
// `PUT` (as `wrangler r2 object put --remote` makes it). Nothing is
// downloaded, and a deploy costs a handful of API requests, not one per object.
//
// If listing fails (an error, or an answer that is not the documented shape),
// the script says so and falls back to one `HEAD` per object, or a `GET`
// whose body is dropped if `HEAD` is refused (that is how `wrangler r2 object
// get` learns an object is missing: a 404). This script calls the API itself
// rather than spawning wrangler per object (a Node start-up each).
//
// The plan comes from the build job, which has no secrets, and this job has
// the token. So nothing in it is trusted: `verifyPlan` (below) refuses a file
// that is outside the staging directory (by name or through a link), hashes
// every file and requires it to be what its key says, and checks the release
// file against the plan (every path maps to a blob in the plan, with the same
// type and size, and the pages and kernel a release needs are there). Each
// file is hashed again as it is read to be sent. Any mismatch stops the run
// before, or instead of, a `PUT`.
//
// The release file is last in the plan and is uploaded last, after every
// other upload has finished, so a release that is in R2 has all it names.
// If an upload fails the script stops with a non-zero status and the Worker
// is not deployed: objects that did get there are harmless and are skipped
// on the next run.
//
// `CLOUDFLARE_API_BASE_URL` (which wrangler also honours) points the script
// at another API, which is how its test runs against a fake one. The token
// is only ever sent as an `Authorization` header and is never printed.

import { createHash } from "node:crypto";
import { readFileSync, realpathSync } from "node:fs";
import { dirname, isAbsolute, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { IMAGE_NAME } from "./stage.mjs";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const CONCURRENCY = 12;
const ATTEMPTS = 5;

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

/** The R2 object API of one bucket. */
export function r2(apiBase, account, bucket, token) {
  const url = (key) => `${apiBase}/accounts/${account}/r2/buckets/${bucket}/objects/${key}`;
  const listUrl = `${apiBase}/accounts/${account}/r2/buckets/${bucket}/objects`;
  const headers = { Authorization: `Bearer ${token}` };

  /** `fetch`, retried on what is worth retrying: the network, 429 and 5xx. */
  async function request(what, make) {
    for (let attempt = 1; ; attempt++) {
      let response;
      try {
        response = await make();
      } catch (error) {
        if (attempt >= ATTEMPTS) throw new Error(`${what}: ${error}`, { cause: error });
        await sleep(500 * 2 ** attempt);
        continue;
      }
      if (response.status === 429 || response.status >= 500) {
        await response.body?.cancel();
        if (attempt >= ATTEMPTS) throw new Error(`${what}: HTTP ${response.status}`);
        const wait = Number(response.headers.get("retry-after") ?? NaN);
        await sleep(Number.isFinite(wait) && wait >= 0 ? Math.min(wait, 30) * 1000 : 500 * 2 ** attempt);
        continue;
      }
      return response;
    }
  }

  return {
    /**
     * The keys under `prefix`, listed a page at a time. Throws if the API
     * does not answer as documented (`result` an array of `{ key }`,
     * `result_info.cursor` while `is_truncated`), so the caller can fall back.
     */
    async list(prefix) {
      const keys = new Set();
      let cursor;
      for (let page = 0; page < 1000; page++) {
        const query = new URLSearchParams({ prefix, per_page: "1000" });
        if (cursor) query.set("cursor", cursor);
        const response = await request(`list ${prefix}`, () => fetch(`${listUrl}?${query}`, { headers }));
        if (!response.ok) {
          // Cloudflare's errors say what was refused and never echo the token.
          const text = await response.text().catch(() => "");
          throw new Error(`list ${prefix}: HTTP ${response.status} ${text.slice(0, 300)}`);
        }
        let body;
        try {
          body = await response.json();
        } catch {
          throw new Error(`list ${prefix}: the answer is not JSON`);
        }
        if (!Array.isArray(body?.result) || body.result.some((o) => typeof o?.key !== "string")) {
          throw new Error(`list ${prefix}: unexpected answer`);
        }
        for (const { key } of body.result) keys.add(key);
        const info = body.result_info ?? {};
        cursor = info.is_truncated === false ? undefined : info.cursor;
        if (!cursor) return keys;
      }
      throw new Error(`list ${prefix}: too many pages`);
    },
    /** Is `key` in the bucket? One `HEAD`; a `GET` (body dropped) if `HEAD` is refused. */
    async exists(key) {
      let response = await request(`check ${key}`, () => fetch(url(key), { method: "HEAD", headers }));
      if (response.status === 405 || response.status === 501) {
        response = await request(`check ${key}`, () => fetch(url(key), { method: "GET", headers }));
        // The body is not wanted (it may be the whole object).
        await response.body?.cancel();
      }
      if (response.status === 404) return false;
      if (response.ok) return true;
      throw new Error(`check ${key}: HTTP ${response.status}`);
    },
    /** Writes `data` (a Buffer) to `key`. */
    async put(key, data, type) {
      const response = await request(`upload ${key}`, () =>
        fetch(url(key), { method: "PUT", headers: { ...headers, "Content-Type": type }, body: data }),
      );
      if (!response.ok) {
        const text = await response.text().catch(() => "");
        // Cloudflare's errors name what is wrong and never echo the token.
        throw new Error(`upload ${key}: HTTP ${response.status} ${text.slice(0, 300)}`);
      }
      await response.body?.cancel();
    },
  };
}

const sha256 = (data) => createHash("sha256").update(data).digest("hex");

/** Every path a release must have for the page to work. */
const REQUIRED = [
  "index.html",
  "Image",
  "dist/main.js",
  "dist/worker.js",
  "dist/rvpod_web_bg.wasm",
  "rootfs/manifest.json",
  "snapshot/snapshot.json",
  "snapshot/snapshot.bin",
];

/** The path of a plan's file, which must be inside `base` (links resolved). */
function inside(base, file) {
  if (typeof file !== "string" || file === "" || file.includes("\0")) throw new Error(`the plan names a file that is not a path: ${JSON.stringify(file)}`);
  const real = realpathSync(resolve(base));
  let target;
  try {
    target = realpathSync(resolve(real, file));
  } catch {
    throw new Error(`the plan names a file that is not there: ${file}`);
  }
  const rel = relative(real, target);
  if (rel === "" || rel.startsWith("..") || isAbsolute(rel)) throw new Error(`the plan names a file outside the staging directory: ${file}`);
  return target;
}

/**
 * Checks a plan against the files it names, and the release file against the
 * plan, and returns what to send: `blobs` with their verified paths, and the
 * `release`. Throws on the first thing that is not as it should be.
 */
export function verifyPlan(plan, base) {
  if (plan?.format !== 1 || !/^[0-9a-f]{16}$/.test(plan.releaseId ?? "")) throw new Error("the plan is not a plan (format or release id)");
  if (!Array.isArray(plan.objects) || plan.objects.length < 2) throw new Error("the plan has no objects");
  const releaseObject = plan.objects.at(-1);
  if (releaseObject.key !== `releases/${plan.releaseId}.json`) throw new Error("the plan's last object is not its release file");

  const byKey = new Map();
  const blobs = [];
  for (const object of plan.objects.slice(0, -1)) {
    const match = /^blobs\/([0-9a-f]{64})$/.exec(object.key ?? "");
    if (!match) throw new Error(`the plan has an object that is not blobs/<sha-256>: ${JSON.stringify(object.key)}`);
    if (byKey.has(object.key)) throw new Error(`the plan has ${object.key} twice`);
    const file = inside(base, object.file);
    const data = readFileSync(file);
    if (sha256(data) !== match[1]) throw new Error(`${object.file} does not hash to its key ${object.key}`);
    if (data.length !== object.bytes) throw new Error(`${object.file} is ${data.length} bytes, the plan says ${object.bytes}`);
    const verified = { ...object, path: file };
    byKey.set(object.key, verified);
    blobs.push(verified);
  }

  const releaseFile = inside(base, releaseObject.file);
  const releaseText = readFileSync(releaseFile, "utf8");
  let release;
  try {
    release = JSON.parse(releaseText);
  } catch {
    throw new Error("the release file is not JSON");
  }
  if (release?.format !== 1 || typeof release.files !== "object" || release.files === null) throw new Error("the release file is not a release");
  for (const path of REQUIRED) if (!Object.hasOwn(release.files, path)) throw new Error(`the release has no ${path}`);
  for (const [path, entry] of Object.entries(release.files)) {
    const blob = byKey.get(`blobs/${entry?.sha256}`);
    if (!blob) throw new Error(`the release maps ${path} to a blob that is not in the plan: ${entry?.sha256}`);
    if (entry.type !== blob.type) throw new Error(`the release says ${path} is ${entry.type}, the plan says ${blob.type}`);
    if (entry.bytes !== blob.bytes) throw new Error(`the release says ${path} is ${entry.bytes} bytes, the plan says ${blob.bytes}`);
  }

  // The page is the one with this release's paths in it, and the disk the
  // manifest names is all there.
  const page = byKey.get(`blobs/${release.files["index.html"].sha256}`);
  if (!readFileSync(page.path, "utf8").includes(`content="/r/${plan.releaseId}/"`)) {
    throw new Error("the page does not name this release");
  }
  // Every disk's manifest (the root disk's, and each image's) names only chunks that are in the plan.
  for (const path of Object.keys(release.files).filter((p) => p === "rootfs/manifest.json" || new RegExp(`^images/${IMAGE_NAME}/manifest\\.json$`).test(p))) {
    const manifest = JSON.parse(readFileSync(byKey.get(`blobs/${release.files[path].sha256}`).path, "utf8"));
    if (!Array.isArray(manifest.chunks)) throw new Error(`${path} has no chunks`);
    for (const chunk of manifest.chunks) {
      if (chunk !== "zero" && !byKey.has(`blobs/${chunk}`)) throw new Error(`${path} names a chunk that is not in the plan: ${chunk}`);
    }
  }

  return { blobs, release: { ...releaseObject, path: releaseFile, sha: sha256(readFileSync(releaseFile)) } };
}

/** Runs `work` over `items`, `limit` at a time, and stops at the first failure. */
async function pool(items, limit, work) {
  let next = 0;
  let failed;
  const worker = async () => {
    while (failed === undefined && next < items.length) {
      const item = items[next++];
      try {
        await work(item);
      } catch (error) {
        failed ??= error;
      }
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, worker));
  if (failed !== undefined) throw failed;
}

/**
 * Uploads what is missing. Returns what was done, for the caller's summary.
 * `log` is where progress goes; `root` is what the plan's files are relative to.
 */
export async function upload(plan, api, { dryRun = false, log = console.log, root: base = root } = {}) {
  const started = Date.now();
  // Before anything is asked of R2: is the plan what it says?
  const { blobs, release } = verifyPlan(plan, base);
  log(`verified ${blobs.length} files against their hashes, and the release file against the plan`);

  // What is there: a listing if the API gives one, else a check per object.
  let present;
  try {
    present = await api.list("blobs/");
    log(`listed ${present.size} objects under blobs/`);
  } catch (error) {
    log(`listing failed (${error instanceof Error ? error.message : String(error)}); checking objects one by one`);
  }
  const missing = [];
  if (present) {
    for (const object of blobs) if (!present.has(object.key)) missing.push(object);
  } else {
    await pool(blobs, CONCURRENCY, async (object) => {
      if (!(await api.exists(object.key))) missing.push(object);
    });
  }
  missing.sort((a, b) => (a.key < b.key ? -1 : 1));
  const bytes = missing.reduce((n, o) => n + o.bytes, 0);
  log(`${blobs.length - missing.length} of ${blobs.length} objects already in R2; ${missing.length} to upload (${(bytes / 1e6).toFixed(1)} MB)`);
  // Every blob the release names is in the plan (verified above), and each of
  // those is either listed or about to be sent: nothing it names is left out.

  const releaseThere = await api.exists(release.key);
  if (dryRun) {
    log(`dry run: would upload ${missing.length} objects${releaseThere ? "" : " and the release file"}`);
    return { checked: blobs.length, uploaded: 0, bytes: 0, releaseUploaded: false };
  }

  let done = 0;
  await pool(missing, CONCURRENCY, async (object) => {
    const data = readFileSync(object.path);
    // Hashed again as it is read to be sent: the file may have changed since it was verified.
    if (object.key !== `blobs/${sha256(data)}`) throw new Error(`${object.file} changed since it was verified: it no longer hashes to ${object.key}`);
    await api.put(object.key, data, object.type);
    done++;
    if (done % 50 === 0 || done === missing.length) log(`uploaded ${done} of ${missing.length}`);
  });

  // Last, so that a release in R2 has everything it names. A release's file
  // is the same whenever it is staged, so one that is there is left alone.
  if (!releaseThere) {
    const data = readFileSync(release.path);
    if (sha256(data) !== release.sha) throw new Error("the release file changed since it was verified");
    await api.put(release.key, data, release.type);
  }
  log(`release ${plan.releaseId} ${releaseThere ? "was already in R2" : "uploaded"}; took ${((Date.now() - started) / 1000).toFixed(1)} s`);
  return { checked: blobs.length, uploaded: missing.length, bytes, releaseUploaded: !releaseThere };
}

async function main() {
  const args = process.argv.slice(2);
  const option = (name, fallback) => (args.includes(name) ? args[args.indexOf(name) + 1] : fallback);
  const token = process.env.CLOUDFLARE_API_TOKEN;
  const account = process.env.CLOUDFLARE_ACCOUNT_ID;
  if (!token || !account) {
    console.error("CLOUDFLARE_API_TOKEN and CLOUDFLARE_ACCOUNT_ID must be set");
    process.exit(1);
  }
  const plan = JSON.parse(readFileSync(resolve(root, option("--plan", "target/deploy/plan.json")), "utf8"));
  const apiBase = (process.env.CLOUDFLARE_API_BASE_URL ?? "https://api.cloudflare.com/client/v4").replace(/\/+$/, "");
  const api = r2(apiBase, account, option("--bucket", "rvpod"), token);
  await upload(plan, api, { dryRun: args.includes("--dry-run"), root: resolve(option("--root", root)) });
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  main().catch((error) => {
    // Never include the environment: only what failed.
    console.error(`upload failed: ${error instanceof Error ? error.message : String(error)}`);
    process.exit(1);
  });
}
