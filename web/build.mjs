// Bundles the page and the worker into dist/ with esbuild. Run
// scripts/build-web.sh first: it makes pkg/, the wasm-bindgen output.

import { copyFileSync, existsSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { build } from "esbuild";

const here = dirname(fileURLToPath(import.meta.url));
const wasm = join(here, "pkg", "rvpod_web_bg.wasm");
if (!existsSync(wasm)) {
  console.error("web/pkg is missing: run scripts/build-web.sh first");
  process.exit(1);
}

await build({
  entryPoints: {
    main: join(here, "src/main.ts"),
    worker: join(here, "src/worker.ts"),
  },
  outdir: join(here, "dist"),
  bundle: true,
  // Module workers (`new Worker(url, { type: "module" })`) work in current
  // Chrome, Firefox and Safari.
  format: "esm",
  target: "es2022",
  sourcemap: true,
  minify: process.argv.includes("--minify"),
  logLevel: "info",
});

mkdirSync(join(here, "dist"), { recursive: true });
copyFileSync(wasm, join(here, "dist", "rvpod_web_bg.wasm"));
