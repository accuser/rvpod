// stage.mjs and upload.mjs, against a small fake checkout and a fake R2 API.
// Run with `npm test` in deploy/worker.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import { IMAGE_NAME, releaseId, renderPage } from "../stage.mjs";
import { r2, upload } from "../upload.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const stage = join(here, "..", "stage.mjs");
const sha = (data) => createHash("sha256").update(data).digest("hex");

const TEMPLATE = `<!doctype html>
<html><head>
<title>rvpod</title>
<link rel="stylesheet" href="/dist/main.css" />
</head><body><script type="module" src="/dist/main.js"></script></body></html>
`;

/** A checkout with just enough built in it. */
function fakeCheckout(dir, { kernel = "kernel", image = false, imageSnapshot = "image snapshot bytes" } = {}) {
  const put = (path, data) => {
    mkdirSync(dirname(join(dir, path)), { recursive: true });
    writeFileSync(join(dir, path), data);
  };
  put("web/index.html", TEMPLATE);
  put("web/dist/main.js", "main");
  put("web/dist/main.css", "css");
  put("web/dist/worker.js", "worker");
  put("web/dist/rvpod_web_bg.wasm", "wasm");
  put("target/linux/Image", kernel);
  const chunkA = "chunk a";
  const chunkB = "chunk b";
  put(`target/web/rootfs/chunks/${sha(chunkA)}`, chunkA);
  put(`target/web/rootfs/chunks/${sha(chunkB)}`, chunkB);
  put("target/web/rootfs/manifest.json", JSON.stringify({ version: 1, chunks: [sha(chunkA), "zero", sha(chunkB), sha(chunkA)] }));
  const snapshot = "snapshot bytes";
  put("target/web/snapshot/snapshot.bin", snapshot);
  put("target/web/snapshot/snapshot.json", JSON.stringify({ format: 1, file: "snapshot.bin", sha256: sha(snapshot) }));
  if (image) {
    // An image's disk (one chunk shared with the root disk, one of its own) and its snapshot.
    const own = "image chunk";
    put(`target/web/images/python/chunks/${sha(chunkA)}`, chunkA);
    put(`target/web/images/python/chunks/${sha(own)}`, own);
    put("target/web/images/python/manifest.json", JSON.stringify({ version: 1, chunks: [sha(own), "zero", sha(chunkA)] }));
    put("target/web/images/python/snapshot/snapshot.bin", imageSnapshot);
    put("target/web/images/python/snapshot/snapshot.json", JSON.stringify({ format: 1, file: "snapshot.bin", sha256: sha(imageSnapshot) }));
  }
}

let tmp;
before(() => {
  tmp = mkdtempSync(join(tmpdir(), "rvpod-deploy-"));
});
after(() => rmSync(tmp, { recursive: true, force: true }));

function runStage(root) {
  const out = execFileSync("node", [stage, "--root", root], { encoding: "utf8" });
  const dir = join(root, "target", "deploy");
  return {
    out,
    plan: JSON.parse(readFileSync(join(dir, "plan.json"), "utf8")),
    release: JSON.parse(readFileSync(join(dir, "release.json"), "utf8")),
    page: readFileSync(join(dir, "index.html"), "utf8"),
  };
}

test("the page names its release's paths, and the release names the page", () => {
  const root = join(tmp, "a");
  fakeCheckout(root);
  const { plan, release, page } = runStage(root);
  assert.match(plan.releaseId, /^[0-9a-f]{16}$/);
  const base = `/r/${plan.releaseId}`;
  assert.ok(page.includes(`<meta name="rvpod-base" content="${base}/" />`));
  assert.ok(page.includes(`href="${base}/dist/main.css"`));
  assert.ok(page.includes(`src="${base}/dist/main.js"`));
  assert.ok(!page.includes('"/dist/'));
  assert.equal(release.files["index.html"].sha256, sha(page));
  assert.equal(release.files["dist/main.js"].sha256, sha("main"));
  assert.equal(release.files["dist/main.js"].type, "text/javascript; charset=utf-8");
  assert.equal(release.files["dist/rvpod_web_bg.wasm"].type, "application/wasm");
  assert.equal(release.files["Image"].sha256, sha("kernel"));
  assert.equal(release.files["snapshot/snapshot.bin"].type, "application/octet-stream");
  // The chunks are objects but not release files: the Worker finds them by hash.
  assert.ok(!Object.keys(release.files).some((p) => p.includes("chunks")));
});

test("the plan has every blob once, by hash, and the release file last", () => {
  const root = join(tmp, "b");
  fakeCheckout(root);
  const { plan } = runStage(root);
  const keys = plan.objects.map((o) => o.key);
  assert.equal(new Set(keys).size, keys.length);
  for (const chunk of ["chunk a", "chunk b"]) assert.ok(keys.includes(`blobs/${sha(chunk)}`));
  assert.equal(keys.at(-1), `releases/${plan.releaseId}.json`);
  assert.ok(keys.slice(0, -1).every((k) => /^blobs\/[0-9a-f]{64}$/.test(k)));
  for (const o of plan.objects.slice(0, -1)) assert.equal(o.key, `blobs/${sha(readFileSync(join(root, o.file)))}`);
  // No initramfs: a deployed page never boots it.
  assert.ok(!plan.objects.some((o) => o.file.includes("initramfs")));
});

test("staging is deterministic, and a changed kernel is a new release", () => {
  const a = join(tmp, "c1");
  const b = join(tmp, "c2");
  const c = join(tmp, "c3");
  fakeCheckout(a);
  fakeCheckout(b);
  fakeCheckout(c, { kernel: "another kernel" });
  const ra = runStage(a);
  const rb = runStage(b);
  const rc = runStage(c);
  assert.equal(ra.plan.releaseId, rb.plan.releaseId);
  assert.deepEqual(ra.release, rb.release);
  assert.notEqual(ra.plan.releaseId, rc.plan.releaseId);
});

test("a chunk that does not hash to its name, or is missing, stops the stage", () => {
  const root = join(tmp, "d");
  fakeCheckout(root);
  const chunks = join(root, "target/web/rootfs/chunks");
  writeFileSync(join(chunks, sha("chunk a")), "tampered");
  assert.throws(() => execFileSync("node", [stage, "--root", root], { stdio: "pipe" }), /does not hash to its name/);
  const other = join(tmp, "e");
  fakeCheckout(other);
  rmSync(join(other, "target/web/rootfs/chunks", sha("chunk b")));
  assert.throws(() => execFileSync("node", [stage, "--root", other], { stdio: "pipe" }), /did not make a chunk/);
});

test("a snapshot descriptor for another file stops the stage", () => {
  const root = join(tmp, "f");
  fakeCheckout(root);
  writeFileSync(join(root, "target/web/snapshot/snapshot.json"), JSON.stringify({ format: 1, sha256: "0".repeat(64) }));
  assert.throws(() => execFileSync("node", [stage, "--root", root], { stdio: "pipe" }), /snapshot\.json's sha256/);
});

test("a template that has changed shape is refused, not published", () => {
  assert.throws(() => renderPage("<title>rvpod</title>", "0123456789abcdef"), /no longer contains/);
  assert.equal(releaseId(["b 2", "a 1"]), releaseId(["a 1", "b 2"]));
});

/**
 * A fake of the R2 object API: list (paged), HEAD, GET (404 when missing), PUT,
 * and a log of requests. `pageSize` sets the page; `list` can be "off" (404),
 * "garbage" (200 with another shape) or "second-page-fails"; `head: false`
 * refuses HEAD with 405.
 */
async function fakeApi(options = {}) {
  const objects = new Map();
  const log = [];
  let failures = options.failFirstPuts ?? 0;
  const pageSize = options.pageSize ?? 1000;
  const server = createServer(async (request, response) => {
    const url = new URL(request.url ?? "/", "http://fake");
    const base = "/accounts/acct/r2/buckets/rvpod/objects";
    if (request.headers.authorization !== "Bearer secret-token" || !url.pathname.startsWith(base)) {
      response.writeHead(403).end();
      return;
    }
    const key = url.pathname.length > base.length ? url.pathname.slice(base.length + 1) : undefined;
    if (key === undefined) {
      log.push(`LIST ${url.searchParams.get("prefix")} ${url.searchParams.get("cursor") ?? ""}`.trim());
      if (options.list === "off") return void response.writeHead(404).end("{}");
      if (options.list === "garbage") return void response.writeHead(200).end('{"result":"nope"}');
      const prefix = url.searchParams.get("prefix") ?? "";
      const keys = [...objects.keys()].filter((k) => k.startsWith(prefix)).sort();
      const from = Number(url.searchParams.get("cursor") ?? 0);
      if (options.list === "second-page-fails" && from > 0) return void response.writeHead(500).end();
      const page = keys.slice(from, from + pageSize);
      const more = from + pageSize < keys.length;
      response
        .writeHead(200, { "content-type": "application/json" })
        .end(JSON.stringify({ success: true, result: page.map((k) => ({ key: k, size: objects.get(k).length })), result_info: { is_truncated: more, cursor: more ? String(from + pageSize) : undefined, per_page: pageSize } }));
      return;
    }
    log.push(`${request.method} ${key}`);
    if (request.method === "HEAD" && options.head === false) {
      response.writeHead(405).end();
    } else if (request.method === "GET" || request.method === "HEAD") {
      if (objects.has(key)) response.writeHead(200).end(request.method === "GET" ? objects.get(key) : undefined);
      else response.writeHead(404).end(request.method === "GET" ? "{}" : undefined);
    } else if (request.method === "PUT") {
      const parts = [];
      for await (const part of request) parts.push(part);
      if (failures > 0) {
        failures--;
        response.writeHead(503, { "retry-after": "0" }).end();
        return;
      }
      objects.set(key, Buffer.concat(parts));
      response.writeHead(200, { "content-type": "application/json" }).end("{}");
    } else {
      response.writeHead(405).end();
    }
  });
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  const base = `http://127.0.0.1:${server.address().port}`;
  return { objects, log, base, close: () => server.close() };
}

test("upload sends what is missing, release file last, and skips what is there", async () => {
  const root = join(tmp, "g");
  fakeCheckout(root);
  const { plan } = runStage(root);
  const fake = await fakeApi();
  try {
    const api = r2(fake.base, "acct", "rvpod", "secret-token");
    const first = await upload(plan, api, { root, log: () => undefined });
    assert.equal(first.uploaded, plan.objects.length - 1);
    assert.equal(first.releaseUploaded, true);
    assert.equal(fake.objects.size, plan.objects.length);
    assert.equal(fake.log.filter((l) => l.startsWith("PUT")).at(-1), `PUT releases/${plan.releaseId}.json`);
    // Every blob is stored under the hash of what it holds.
    for (const [key, data] of fake.objects) {
      if (key.startsWith("blobs/")) assert.equal(key, `blobs/${sha(data)}`);
    }

    // Again: everything is there, so nothing is sent.
    fake.log.length = 0;
    const second = await upload(plan, api, { root, log: () => undefined });
    assert.deepEqual([second.uploaded, second.releaseUploaded], [0, false]);
    assert.ok(!fake.log.some((l) => l.startsWith("PUT")));

    // A new kernel uploads the kernel, the page and the release, and nothing else.
    const other = join(tmp, "h");
    fakeCheckout(other, { kernel: "a newer kernel" });
    const next = runStage(other).plan;
    fake.log.length = 0;
    const third = await upload(next, api, { root: other, log: () => undefined });
    assert.equal(third.uploaded, 2); // the kernel and the new page
    assert.equal(third.releaseUploaded, true);
    assert.equal(fake.log.filter((l) => l.startsWith("PUT")).length, 3);
  } finally {
    fake.close();
  }
});

test("a dry run sends nothing", async () => {
  const root = join(tmp, "i");
  fakeCheckout(root);
  const { plan } = runStage(root);
  const fake = await fakeApi();
  try {
    await upload(plan, r2(fake.base, "acct", "rvpod", "secret-token"), { dryRun: true, root, log: () => undefined });
    assert.equal(fake.objects.size, 0);
  } finally {
    fake.close();
  }
});

test("a throttled or failing upload is retried, and a refusal stops the run without the token in the message", async () => {
  const root = join(tmp, "j");
  fakeCheckout(root);
  const { plan } = runStage(root);
  const flaky = await fakeApi({ failFirstPuts: 3 });
  try {
    await upload(plan, r2(flaky.base, "acct", "rvpod", "secret-token"), { root, log: () => undefined });
    assert.equal(flaky.objects.size, plan.objects.length);
  } finally {
    flaky.close();
  }
  const refusing = await fakeApi();
  try {
    await assert.rejects(
      upload(plan, r2(refusing.base, "acct", "rvpod", "wrong-token"), { root, log: () => undefined }),
      (error) => /HTTP 403/.test(error.message) && !error.message.includes("wrong-token"),
    );
    assert.equal(refusing.objects.size, 0);
  } finally {
    refusing.close();
  }
});

test("existing objects are found by listing, across pages, with no per-object request", async () => {
  const root = join(tmp, "k");
  fakeCheckout(root);
  const { plan } = runStage(root);
  const fake = await fakeApi({ pageSize: 2 });
  try {
    const api = r2(fake.base, "acct", "rvpod", "secret-token");
    await upload(plan, api, { root, log: () => undefined });
    fake.log.length = 0;
    const again = await upload(plan, api, { root, log: () => undefined });
    assert.equal(again.uploaded, 0);
    const lists = fake.log.filter((l) => l.startsWith("LIST"));
    // 7 blobs at 2 a page is 4 pages, each asked for with the last one's cursor.
    assert.equal(lists.length, Math.ceil((plan.objects.length - 1) / 2));
    assert.deepEqual(lists.slice(0, 2), ["LIST blobs/", "LIST blobs/ 2"]);
    // Nothing was fetched or sent but the listing and the one check of the release file.
    assert.deepEqual(fake.log.filter((l) => !l.startsWith("LIST")), [`HEAD releases/${plan.releaseId}.json`]);

    // Something missing from the bucket is sent, and only that.
    const [victim] = [...fake.objects.keys()].filter((k) => k.startsWith("blobs/"));
    fake.objects.delete(victim);
    fake.log.length = 0;
    const repaired = await upload(plan, api, { root, log: () => undefined });
    assert.equal(repaired.uploaded, 1);
    assert.deepEqual(fake.log.filter((l) => l.startsWith("PUT")), [`PUT ${victim}`]);
  } finally {
    fake.close();
  }
});

test("when listing fails or is not understood, objects are checked one by one", async () => {
  const root = join(tmp, "l");
  fakeCheckout(root);
  const { plan } = runStage(root);
  for (const mode of ["off", "garbage", "second-page-fails"]) {
    const fake = await fakeApi({ list: mode, pageSize: 2, head: mode !== "garbage" });
    try {
      const api = r2(fake.base, "acct", "rvpod", "secret-token");
      const lines = [];
      await upload(plan, api, { root, log: (l) => lines.push(l) });
      // Seed one more than the listing could see, then run again.
      fake.log.length = 0;
      const again = await upload(plan, api, { root, log: (l) => lines.push(l) });
      assert.equal(again.uploaded, 0, mode);
      assert.ok(lines.some((l) => l.startsWith("listing failed")), mode);
      const checks = fake.log.filter((l) => l.startsWith("HEAD blobs/") || l.startsWith("GET blobs/"));
      assert.equal(new Set(checks.map((l) => l.split(" ")[1])).size, plan.objects.length - 1, mode);
      assert.ok(!fake.log.some((l) => l.startsWith("PUT")), mode);
      // With HEAD refused (the "garbage" run), the check is a GET.
      if (mode === "garbage") assert.ok(checks.some((l) => l.startsWith("GET")));
    } finally {
      fake.close();
    }
  }
});

/** An API that fails the test if it is asked anything: a bad plan is refused first. */
const noNetwork = new Proxy({}, { get: (_, name) => () => assert.fail(`the API was called (${String(name)}) for a plan that should be refused`) });

/** Stages a fake checkout and returns its plan, root and a way to rewrite the release file. */
function staged(name) {
  const root = join(tmp, name);
  fakeCheckout(root);
  const { plan } = runStage(root);
  const releasePath = join(root, "target/deploy/release.json");
  return { root, plan, releasePath, release: () => JSON.parse(readFileSync(releasePath, "utf8")) };
}
const refused = (plan, root, pattern) =>
  assert.rejects(upload(plan, noNetwork, { root, log: () => undefined }), pattern);

test("a plan file that is outside the staging directory is refused, by name or through a link", async () => {
  const { plan, root } = staged("m1");
  const outside = join(tmp, "m1-outside.txt");
  writeFileSync(outside, "not for R2");
  const bad = structuredClone(plan);
  bad.objects[0].file = "../m1-outside.txt";
  await refused(bad, root, /outside the staging directory/);
  bad.objects[0].file = outside;
  await refused(bad, root, /outside the staging directory/);
  // A link inside the directory that leads out of it.
  symlinkSync(outside, join(root, "link.txt"));
  bad.objects[0].file = "link.txt";
  await refused(bad, root, /outside the staging directory/);
  bad.objects[0].file = "no/such/file";
  await refused(bad, root, /not there/);
  bad.objects[0].file = "";
  await refused(bad, root, /not a path/);
});

test("a file that does not hash to its key, or has another size, is refused before any request", async () => {
  const { plan, root } = staged("m2");
  const chunk = plan.objects.find((o) => o.file.includes("chunks/"));
  writeFileSync(join(root, chunk.file), "tampered");
  await refused(plan, root, /does not hash to its key/);
  const { plan: plan2, root: root2 } = staged("m3");
  const bad = structuredClone(plan2);
  bad.objects[0].bytes += 1;
  await refused(bad, root2, /the plan says/);
});

test("a key that is not blobs/<sha-256>, or twice, or a wrong release key, is refused", async () => {
  const { plan, root } = staged("m4");
  const odd = structuredClone(plan);
  odd.objects[0].key = "blobs/../../etc/passwd";
  await refused(odd, root, /not blobs/);
  const twice = structuredClone(plan);
  twice.objects.splice(1, 0, structuredClone(twice.objects[0]));
  await refused(twice, root, /twice/);
  const wrong = structuredClone(plan);
  wrong.objects.at(-1).key = "releases/0000000000000000.json";
  await refused(wrong, root, /last object/);
  await refused({ ...plan, releaseId: "nope" }, root, /not a plan/);
});

test("a release file that disagrees with the plan is refused", async () => {
  const cases = [
    ["a blob that is not in the plan", (r) => ((r.files["dist/main.js"].sha256 = sha("something else")), r), /not in the plan/],
    ["another type", (r) => ((r.files["dist/main.js"].type = "text/html; charset=utf-8"), r), /plan says text\/javascript/],
    ["another size", (r) => ((r.files["Image"].bytes += 1), r), /bytes, the plan says/],
    ["a missing path", (r) => (delete r.files["snapshot/snapshot.bin"], r), /no snapshot\/snapshot\.bin/],
    ["not a release", () => ({ format: 2 }), /not a release/],
  ];
  for (const [index, [name, change, pattern]] of cases.entries()) {
    const { plan, root, releasePath, release } = staged(`n${index}`);
    writeFileSync(releasePath, JSON.stringify(change(release())));
    await assert.rejects(upload(plan, noNetwork, { root, log: () => undefined }), pattern, name);
  }
  const { plan, root, releasePath } = staged("n-json");
  writeFileSync(releasePath, "{broken");
  await refused(plan, root, /not JSON/);
});

test("a page that does not name its release, and a manifest that names a chunk the plan lacks, are refused", async () => {
  const { plan, root, release } = staged("p1");
  // A page for another release, kept consistent in the plan and the release file.
  const page = readFileSync(join(root, "target/deploy/index.html"), "utf8").replaceAll(plan.releaseId, "ffffffffffffffff");
  writeFileSync(join(root, "target/deploy/index.html"), page);
  const files = release();
  const object = plan.objects.find((o) => o.file.endsWith("index.html"));
  const oldKey = object.key;
  object.key = `blobs/${sha(page)}`;
  object.bytes = Buffer.byteLength(page);
  files.files["index.html"].sha256 = sha(page);
  files.files["index.html"].bytes = object.bytes;
  writeFileSync(join(root, "target/deploy/release.json"), JSON.stringify(files));
  assert.notEqual(oldKey, object.key);
  await refused(plan, root, /does not name this release/);

  const { plan: plan2, root: root2 } = staged("p2");
  const chunkless = structuredClone(plan2);
  const dropped = chunkless.objects.findIndex((o) => o.file.includes("chunks/"));
  chunkless.objects.splice(dropped, 1);
  await refused(chunkless, root2, /names a chunk that is not in the plan/);
});

test("a file that changes after it was verified is not sent", async () => {
  const { plan, root } = staged("q1");
  const fake = await fakeApi();
  try {
    const api = r2(fake.base, "acct", "rvpod", "secret-token");
    const chunk = plan.objects.find((o) => o.file.includes("chunks/"));
    // Verified at the start, swapped while the listing is in flight.
    const swapping = { ...api, list: async (prefix) => (writeFileSync(join(root, chunk.file), "swapped"), api.list(prefix)) };
    await assert.rejects(upload(plan, swapping, { root, log: () => undefined }), /changed since it was verified/);
    assert.ok(![...fake.objects.keys()].includes(chunk.key));
  } finally {
    fake.close();
  }
});

import { planRollback } from "../rollback.mjs";

const deployment = (id, percentage = 100) => ({ versions: [{ version_id: id, percentage }] });

test("rollback goes to the previous version, and only if production is still this run's", () => {
  assert.deepEqual(planRollback([deployment("a"), deployment("b")], "b"), { action: "rollback", to: "a" });
  // Another deployment has come since: leave it.
  const newer = planRollback([deployment("a"), deployment("b"), deployment("c")], "b");
  assert.equal(newer.action, "skip");
  assert.match(newer.reason, /no longer the version this run deployed/);
  // The first deployment ever: nothing to go back to.
  assert.match(planRollback([deployment("a")], "a").reason, /no earlier deployment/);
  // A split (gradual) deployment is not this run's, and not a rollback target.
  assert.equal(planRollback([deployment("a"), { versions: [{ version_id: "b", percentage: 50 }, { version_id: "a", percentage: 50 }] }], "b").action, "skip");
  assert.equal(planRollback([{ versions: [{ version_id: "a", percentage: 50 }, { version_id: "x", percentage: 50 }] }, deployment("b")], "b").action, "skip");
  assert.equal(planRollback([], "b").action, "skip");
});

test("an image's disk, its chunks and its snapshot are in the release, by hash, and shared chunks are one object", () => {
  const root = join(tmp, "img");
  const plain = join(tmp, "img-plain");
  fakeCheckout(root, { image: true });
  fakeCheckout(plain);
  const { plan, release } = runStage(root);
  assert.equal(release.files["images/python/manifest.json"].type, "application/json");
  assert.equal(release.files["images/python/snapshot/snapshot.bin"].sha256, sha("image snapshot bytes"));
  const keys = plan.objects.map((o) => o.key);
  assert.equal(new Set(keys).size, keys.length, "a chunk both disks have is one object");
  assert.ok(keys.includes(`blobs/${sha("image chunk")}`));
  assert.ok(keys.includes(`blobs/${sha("image snapshot bytes")}`));
  // Without an image there is none, and the release is another one.
  const bare = runStage(plain);
  assert.ok(!Object.keys(bare.release.files).some((p) => p.startsWith("images/")));
  assert.notEqual(bare.plan.releaseId, plan.releaseId);
});

test("an image whose snapshot descriptor is not its snapshot's, or whose chunk is wrong, stops the stage", () => {
  const root = join(tmp, "img-bad");
  fakeCheckout(root, { image: true });
  writeFileSync(join(root, "target/web/images/python/snapshot/snapshot.json"), JSON.stringify({ format: 1, file: "snapshot.bin", sha256: "0".repeat(64) }));
  assert.throws(() => execFileSync("node", [stage, "--root", root], { stdio: "pipe" }), /snapshot\.json/);
  const other = join(tmp, "img-bad2");
  fakeCheckout(other, { image: true });
  writeFileSync(join(other, "target/web/images/python/chunks", sha("image chunk")), "tampered");
  assert.throws(() => execFileSync("node", [stage, "--root", other], { stdio: "pipe" }), /does not hash/);
});

test("an image snapshot that is unchanged is not uploaded again with the next release", async () => {
  // Uploads are by hash: a second release with a new kernel but the same image sends only what changed.
  const a = join(tmp, "inc-a");
  const b = join(tmp, "inc-b");
  fakeCheckout(a, { image: true });
  fakeCheckout(b, { image: true, kernel: "kernel two" });
  const planA = runStage(a).plan;
  const planB = runStage(b).plan;
  const imageKeys = [sha("image chunk"), sha("image snapshot bytes")].map((h) => `blobs/${h}`);
  const aKeys = new Set(planA.objects.map((o) => o.key));
  const fresh = planB.objects.map((o) => o.key).filter((k) => !aKeys.has(k));
  for (const key of imageKeys) assert.ok(aKeys.has(key) && !fresh.includes(key));
  assert.ok(fresh.includes(`blobs/${sha("kernel two")}`));
});

// The pattern for an image's name is in three places (the stager, the
// upload's check of a plan, and the Worker's route for chunks), because the
// Worker is bundled on its own. This is what keeps them the same.
test("the stager, the upload check and the Worker agree on what an image may be called", () => {
  const worker = readFileSync(join(here, "..", "worker", "src", "index.ts"), "utf8");
  assert.ok(
    worker.includes(`images\\/${IMAGE_NAME})`),
    `the Worker's CHUNK_PATH does not use ${IMAGE_NAME} for an image's name`,
  );
  const upload = readFileSync(join(here, "..", "upload.mjs"), "utf8");
  assert.ok(upload.includes("${IMAGE_NAME}"), "upload.mjs does not use the stager's IMAGE_NAME");
});

// An image the release ships is built from the digest guest/images.lock pins,
// by every job that builds it: a job that built from the tag would test one
// image and release another.
test("the lock pins every image by digest, and the workflows build from it", () => {
  const root = join(here, "..", "..");
  const ref = execFileSync("bash", [join(root, "scripts", "image-lock.sh"), "python", "ref"], { encoding: "utf8" }).trim();
  assert.match(ref, /^python@sha256:[0-9a-f]{64}$/);
  const index = execFileSync("bash", [join(root, "scripts", "image-lock.sh"), "python", "index"], { encoding: "utf8" }).trim();
  assert.match(index, /^sha256:[0-9a-f]{64}$/);
  for (const file of ["ci.yml", "deploy.yml", "nightly.yml"]) {
    const text = readFileSync(join(root, ".github", "workflows", file), "utf8");
    assert.ok(!/build-image\.sh python:/.test(text), `${file} builds python from its tag`);
    assert.ok(text.includes("build-image.sh lock:python"), `${file} does not build from the lock`);
  }
  for (const file of ["ci.yml", "deploy.yml"]) {
    const text = readFileSync(join(root, ".github", "workflows", file), "utf8");
    assert.ok(text.includes("hashFiles('guest/images.lock'"), `${file}'s image cache is not keyed on the lock`);
  }
});
