// Stages a release: everything the Worker serves, named by content.
//
//   node deploy/stage.mjs [--out target/deploy] [--root DIR]
//
// Run after the web package is built (see "Deploying" in the README):
// `scripts/chunk-rootfs.sh`, `scripts/build-web.sh`, `scripts/build-snapshot.sh`
// and `npm run build -- --minify` in web/. It reads
//
//   web/dist/*                         the bundle, the worker and the wasm module
//   web/index.html                     the page, as a template
//   target/linux/Image                 the kernel (cold boots only)
//   target/web/rootfs/                 the root disk's manifest and chunks
//   target/web/snapshot/               the snapshot and its descriptor
//   target/web/images/NAME/            each image's disk (manifest and chunks) and,
//                                      in snapshot/, the snapshot taken with it
//                                      (`scripts/build-image-web.sh`); optional: a
//                                      page offers the images the release has
//
// and writes, in the output directory,
//
//   plan.json     what to upload (see upload.mjs) and the release id
//   index.html    the page, with its release's paths baked in
//   release.json  the map from paths to blobs (the Worker's `releases/<id>.json`)
//
// `--root` is the checkout to read (the tests use a small fake one).
// Nothing is copied: the plan names the files where they are, relative to the
// checkout.
//
// A release is named by a hash of what it contains: the id is the first 16
// hex digits of the SHA-256 of one line per file (`path sha-256`), the page's
// template included. The same inputs always give the same id and the same
// release file, so staging twice is harmless and a release is never
// overwritten with something else. The disks' chunks are covered by their
// manifests, which name each by its hash; they are checked here, not trusted.
// Everything is a blob by its hash, so an image disk or a snapshot that has not
// changed since the last release is not uploaded again.
//
// The initramfs is not published: the page boots it only for `?boot=initramfs`,
// which a deployed page ignores (see web/src/params.ts).

import { createHash } from "node:crypto";
import { existsSync, readdirSync, readFileSync, statSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname, extname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/**
 * What an image's name may be: it is a directory of the release
 * (`images/NAME/`) and a path the Worker serves. The same pattern is in
 * upload.mjs's check of a plan and in the Worker's `CHUNK_PATH`
 * (deploy/worker/src/index.ts); a test (deploy/test/deploy.test.mjs) fails if
 * the three drift apart.
 */
export const IMAGE_NAME = "[a-z0-9-]+";

const TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json",
  ".map": "application/json",
  ".wasm": "application/wasm",
};
const typeOf = (name) => TYPES[extname(name)] ?? "application/octet-stream";

const sha256 = (data) => createHash("sha256").update(data).digest("hex");

/** Fails with a message about the build, not a stack. */
function need(path, how) {
  if (!existsSync(path)) {
    console.error(`${path} is missing: ${how}`);
    process.exit(1);
  }
  return path;
}

/** The files of `dir`, as sorted names. */
const names = (dir) => readdirSync(dir).filter((n) => statSync(join(dir, n)).isFile()).sort();

/**
 * The page with a release's paths in it. Each replacement must happen: a
 * template that has changed shape fails here, not as a blank page in
 * production.
 */
export function renderPage(template, id) {
  const base = `/r/${id}`;
  let page = template;
  const swap = (from, to) => {
    if (!page.includes(from)) throw new Error(`index.html no longer contains ${from}`);
    page = page.replace(from, to);
  };
  swap('href="/dist/main.css"', `href="${base}/dist/main.css"`);
  swap('src="/dist/main.js"', `src="${base}/dist/main.js"`);
  // The page's own tag is the only way a deployed page learns where its
  // assets are (see web/src/params.ts).
  swap("<title>rvpod</title>", `<title>rvpod</title>\n    <meta name="rvpod-base" content="${base}/" />`);
  if (page.includes('"/dist/')) throw new Error("index.html still names /dist/ after rendering");
  return page;
}

/** The release id: what the release contains, hashed. */
export function releaseId(lines) {
  return sha256(lines.sort().join("\n") + "\n").slice(0, 16);
}

function main() {
  const args = process.argv.slice(2);
  const rootAt = args.indexOf("--root");
  const base = rootAt >= 0 ? resolve(args[rootAt + 1] ?? "") : root;
  const outAt = args.indexOf("--out");
  const out = resolve(base, outAt >= 0 ? (args[outAt + 1] ?? "") : "target/deploy");

  const dist = need(join(base, "web", "dist"), "run `npm run build -- --minify` in web/");
  need(join(dist, "rvpod_web_bg.wasm"), "run scripts/build-web.sh, then `npm run build -- --minify` in web/");
  const kernel = need(join(base, "target", "linux", "Image"), "run scripts/build-linux.sh");
  const disk = join(base, "target", "web", "rootfs");
  const manifestFile = need(join(disk, "manifest.json"), "run scripts/chunk-rootfs.sh");
  const snapshot = join(base, "target", "web", "snapshot");
  need(join(snapshot, "snapshot.json"), "run scripts/build-snapshot.sh");
  need(join(snapshot, "snapshot.bin"), "run scripts/build-snapshot.sh");
  const template = readFileSync(need(join(base, "web", "index.html"), "web/index.html is missing"), "utf8");

  // The images: `images/NAME/manifest.json`, its chunks, and its snapshot.
  const imagesDir = join(base, "target", "web", "images");
  const images = existsSync(imagesDir)
    ? readdirSync(imagesDir).filter((n) => new RegExp(`^${IMAGE_NAME}$`).test(n) && existsSync(join(imagesDir, n, "manifest.json"))).sort()
    : [];

  /** Path in the release -> file on disk. */
  const files = new Map();
  for (const name of names(dist)) files.set(`dist/${name}`, join(dist, name));
  files.set("Image", kernel);
  files.set("rootfs/manifest.json", manifestFile);
  files.set("snapshot/snapshot.json", join(snapshot, "snapshot.json"));
  files.set("snapshot/snapshot.bin", join(snapshot, "snapshot.bin"));
  for (const name of images) {
    const dir = join(imagesDir, name);
    files.set(`images/${name}/manifest.json`, join(dir, "manifest.json"));
    const there = join(dir, "snapshot");
    need(join(there, "snapshot.json"), `run scripts/build-image-web.sh ${name}`);
    need(join(there, "snapshot.bin"), `run scripts/build-image-web.sh ${name}`);
    files.set(`images/${name}/snapshot/snapshot.json`, join(there, "snapshot.json"));
    files.set(`images/${name}/snapshot/snapshot.bin`, join(there, "snapshot.bin"));
  }

  // Blobs, by hash. Several paths may share one.
  const blobs = new Map(); // sha -> { file, bytes, type }
  const entries = {}; // path -> { sha256, bytes, type }
  const addBlob = (sha, file, bytes, type) => {
    if (!blobs.has(sha)) blobs.set(sha, { file, bytes, type });
  };
  for (const [path, file] of files) {
    const data = readFileSync(file);
    const sha = sha256(data);
    entries[path] = { sha256: sha, bytes: data.length, type: typeOf(path) };
    addBlob(sha, file, data.length, typeOf(path));
  }

  // The disks: every chunk a manifest names is there, and is what its name
  // says. The browser verifies chunks too, but a bad one found here costs
  // nothing and one found there is a broken page.
  const chunks = new Set();
  const addChunks = (manifestPath, dir) => {
    const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
    if (!Array.isArray(manifest.chunks)) throw new Error(`${manifestPath} has no chunks`);
    for (const hash of manifest.chunks.filter((c) => c !== "zero")) {
      if (!/^[0-9a-f]{64}$/.test(hash)) throw new Error(`the manifest names a chunk that is not a SHA-256: ${hash}`);
      const file = join(dir, "chunks", hash);
      need(file, "the script that chunked this disk (scripts/chunk-rootfs.sh or scripts/build-image-web.sh) did not make a chunk its manifest names");
      const data = readFileSync(file);
      if (sha256(data) !== hash) throw new Error(`chunk ${hash} does not hash to its name`);
      chunks.add(hash);
      addBlob(hash, file, data.length, "application/octet-stream");
    }
  };
  addChunks(manifestFile, disk);
  for (const name of images) addChunks(join(imagesDir, name, "manifest.json"), join(imagesDir, name));

  // The descriptor names the snapshot by hash; check it is the file beside it.
  const descriptor = JSON.parse(readFileSync(join(snapshot, "snapshot.json"), "utf8"));
  if (descriptor.sha256 !== entries["snapshot/snapshot.bin"].sha256) {
    throw new Error("snapshot.json's sha256 is not snapshot.bin's: rebuild with scripts/build-snapshot.sh");
  }
  for (const name of images) {
    const there = JSON.parse(readFileSync(join(imagesDir, name, "snapshot", "snapshot.json"), "utf8"));
    if (there.sha256 !== entries[`images/${name}/snapshot/snapshot.bin`].sha256) {
      throw new Error(`images/${name}/snapshot/snapshot.json's sha256 is not its snapshot.bin's: rebuild with scripts/build-image-web.sh ${name}`);
    }
  }

  const lines = Object.entries(entries).map(([path, e]) => `${path} ${e.sha256}`);
  lines.push(`index.template ${sha256(template)}`);
  const id = releaseId(lines);

  const page = renderPage(template, id);
  entries["index.html"] = { sha256: sha256(page), bytes: Buffer.byteLength(page), type: typeOf("index.html") };

  mkdirSync(out, { recursive: true });
  const pageFile = join(out, "index.html");
  writeFileSync(pageFile, page);
  addBlob(entries["index.html"].sha256, pageFile, entries["index.html"].bytes, entries["index.html"].type);

  const release = JSON.stringify({ format: 1, files: Object.fromEntries(Object.entries(entries).sort(([a], [b]) => (a < b ? -1 : 1))) }, null, 2) + "\n";
  const releaseFile = join(out, "release.json");
  writeFileSync(releaseFile, release);

  // The chunks and blobs first, the release file last: a release that is
  // there then has everything it names.
  // Files are named relative to the checkout, so that the plan works wherever
  // the build is unpacked (the publishing job is on another runner).
  const rel = (file) => relative(base, file);
  const objects = [...blobs].map(([sha, b]) => ({ key: `blobs/${sha}`, file: rel(b.file), bytes: b.bytes, type: b.type }));
  objects.sort((a, b) => (a.key < b.key ? -1 : 1));
  objects.push({ key: `releases/${id}.json`, file: rel(releaseFile), bytes: Buffer.byteLength(release), type: "application/json" });
  const plan = { format: 1, releaseId: id, objects };
  writeFileSync(join(out, "plan.json"), JSON.stringify(plan, null, 2) + "\n");

  const total = objects.reduce((n, o) => n + o.bytes, 0);
  console.log(
    `release ${id}: ${Object.keys(entries).length} files and ${chunks.size} disk chunks` +
      `${images.length > 0 ? ` (images: ${images.join(", ")})` : ""}, ` +
      `${objects.length} objects, ${(total / 1e6).toFixed(1)} MB (plan in ${out})`,
  );
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main();
