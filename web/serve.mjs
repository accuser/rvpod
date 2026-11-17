// A small dev server: the page, the bundles, the wasm and the boot assets,
// with the headers that make the page cross-origin isolated.
//
//   node serve.mjs [--port 4173] [--no-isolation] [--relay] [--assets DIR] [--disk DIR] [--snapshot DIR] [--image DIR]
//
// `--disk DIR` is the chunked root disk `scripts/chunk-rootfs.sh` makes
// (`manifest.json` and `chunks/<sha-256>`), served under /disk/. Chunks are
// named by their hash, so a CDN would let them be cached for ever; this
// server sends `no-store` for everything instead, so that the tests see
// every fetch the page makes.
//
// `--snapshot DIR` is what `scripts/build-snapshot.sh` makes (`snapshot.json`
// and the snapshot beside it), served under /snapshot/. Without one the page
// finds a 404 and cold boots, saying so. The tests make variants of it (a
// snapshot with a changed identity, a damaged one) in `<DIR>/../snapshot-variants/<name>/`,
// which are served under /snapshot-variants/.
//
// `--image DIR` is an image's disk, chunked, with the snapshot taken with its
// container running in `snapshot/` (`scripts/build-image-web.sh`), served under
// /image/. Without one the page offers only the Alpine shell.
//
// `--relay` adds `POST /relay/token` and the WebSocket `/relay`, the Worker's
// relay session with a far end of its own (relay-dev.mjs): the tests' network.
//
// `--no-isolation` leaves out Cross-Origin-Opener-Policy and
// Cross-Origin-Embedder-Policy, so the page cannot use SharedArrayBuffer and
// falls back to postMessage. The tests use it to cover that path.

import { createReadStream, statSync } from "node:fs";
import { createServer } from "node:http";
import { dirname, extname, join, normalize, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

import { attachRelay, handleToken, serveNetTest } from "./relay-dev.mjs";

const here = dirname(fileURLToPath(import.meta.url));

const TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".map": "application/json",
  ".wasm": "application/wasm",
};

/** Starts the server and resolves with it once it is listening. */
export function startServer({
  port = 4173,
  isolated = true,
  assets = join(here, "..", "target", "linux"),
  disk = join(here, "..", "target", "web", "rootfs"),
  snapshot = join(here, "..", "target", "web", "snapshot"),
  image = join(here, "..", "target", "web", "images", "python"),
  host = "127.0.0.1",
  relay = false,
} = {}) {
  const routes = [
    { prefix: "/dist/", root: join(here, "dist") },
    { prefix: "/assets/", root: resolve(assets), only: (name) => name === "Image" || name === "initramfs.cpio" },
    {
      prefix: "/disk/",
      root: resolve(disk),
      only: (name) => name === "manifest.json" || /^chunks\/[0-9a-f]{64}$/.test(name),
    },
    // `snapshot.json` and the one file it names, which `build-snapshot.sh` calls `snapshot.bin`.
    { prefix: "/snapshot/", root: resolve(snapshot), only: (name) => /^snapshot\.(json|bin)$/.test(name) },
    {
      prefix: "/image/",
      root: resolve(image),
      only: (name) =>
        name === "manifest.json" || /^chunks\/[0-9a-f]{64}$/.test(name) || /^snapshot\/snapshot\.(json|bin)$/.test(name),
    },
    {
      prefix: "/snapshot-variants/",
      root: resolve(snapshot, "..", "snapshot-variants"),
      only: (name) => /^[a-z0-9-]+\/snapshot\.(json|bin)$/.test(name),
    },
  ];
  const server = createServer(async (request, response) => {
    const headers = { "Cache-Control": "no-store" };
    if (isolated) {
      headers["Cross-Origin-Opener-Policy"] = "same-origin";
      headers["Cross-Origin-Embedder-Policy"] = "require-corp";
    }
    const url = new URL(request.url ?? "/", "http://localhost");
    // With `--relay`: the Worker's relay session behind a WebSocket, and the
    // one far end the tests may reach (see relay-dev.mjs).
    if (relay && ((await handleToken(request, response, headers)) || serveNetTest(url, response, headers))) return;
    let file;
    if (url.pathname === "/" || url.pathname === "/index.html") {
      file = join(here, "index.html");
    } else {
      for (const { prefix, root, only } of routes) {
        if (!url.pathname.startsWith(prefix)) continue;
        let name;
        try {
          name = normalize(decodeURIComponent(url.pathname.slice(prefix.length)));
        } catch {
          // A malformed escape such as "%" is the client's mistake, not a crash.
          response.writeHead(400, headers).end("bad request\n");
          return;
        }
        const target = join(root, name);
        // Stay inside the root, and serve only the listed assets from it.
        if (target.startsWith(root + sep) && (!only || only(name.split(sep).join("/")))) file = target;
      }
    }
    let size;
    try {
      const stats = file && statSync(file);
      if (!stats?.isFile()) throw new Error("not a file");
      size = stats.size;
    } catch {
      response.writeHead(404, headers).end("not found\n");
      return;
    }
    response.writeHead(200, {
      ...headers,
      "Content-Type": TYPES[extname(file)] ?? "application/octet-stream",
      "Content-Length": size,
    });
    if (request.method === "HEAD") response.end();
    else createReadStream(file).pipe(response);
  });
  return new Promise((resolveListening, reject) => {
    server.once("error", reject);
    server.listen(port, host, () => {
      if (relay) attachRelay(server, server.address().port);
      resolveListening(server);
    });
  });
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const args = process.argv.slice(2);
  const option = (name) => {
    const at = args.indexOf(name);
    return at >= 0 ? args[at + 1] : undefined;
  };
  const isolated = !args.includes("--no-isolation");
  const port = Number(option("--port") ?? 4173);
  const server = await startServer({
    port,
    isolated,
    assets: option("--assets"),
    disk: option("--disk"),
    snapshot: option("--snapshot"),
    image: option("--image"),
    relay: args.includes("--relay"),
  });
  console.log(
    `rvpod: http://127.0.0.1:${port}/ (${isolated ? "cross-origin isolated" : "NOT cross-origin isolated"})`,
  );
  process.on("SIGTERM", () => server.close());
}
