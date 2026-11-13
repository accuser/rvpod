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
// The release file is last in the plan and is uploaded last, after every
// other upload has finished, so a release that is in R2 has all it names.
// If an upload fails the script stops with a non-zero status and the Worker
// is not deployed: objects that did get there are harmless and are skipped
// on the next run.
//
// `CLOUDFLARE_API_BASE_URL` (which wrangler also honours) points the script
// at another API, which is how its test runs against a fake one. The token
// is only ever sent as an `Authorization` header and is never printed.

import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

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
          await response.body?.cancel();
          throw new Error(`list ${prefix}: HTTP ${response.status}`);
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
  const release = plan.objects.at(-1);
  if (!release?.key.startsWith("releases/")) throw new Error("the plan's last object is not the release file");
  const blobs = plan.objects.slice(0, -1);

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

  const releaseThere = await api.exists(release.key);
  if (dryRun) {
    log(`dry run: would upload ${missing.length} objects${releaseThere ? "" : " and the release file"}`);
    return { checked: blobs.length, uploaded: 0, bytes: 0, releaseUploaded: false };
  }

  let done = 0;
  await pool(missing, CONCURRENCY, async (object) => {
    await api.put(object.key, readFileSync(resolve(base, object.file)), object.type);
    done++;
    if (done % 50 === 0 || done === missing.length) log(`uploaded ${done} of ${missing.length}`);
  });

  // Last, so that a release in R2 has everything it names. A release's file
  // is the same whenever it is staged, so one that is there is left alone.
  if (!releaseThere) await api.put(release.key, readFileSync(resolve(base, release.file)), release.type);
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
