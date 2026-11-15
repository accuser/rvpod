import { appendFileSync, mkdirSync, writeFileSync } from "node:fs";

import type { BrowserContext } from "@playwright/test";

import { expect, test, type Page } from "../tests/fixtures.ts";
import { run, screenLines, waitForPrompt } from "../tests/helpers.ts";

// The smoke test of a deployment (see "Deploying" in the README). It runs
// against the published site after every deploy, and is also the measurement
// of Phase 6's exit criterion: an interactive shell within 2 s of page load
// with a warm cache. The figures go to the job summary.
//
// What "warm" means here: a second load in the same browser context, after a
// first visit that fetched everything. The browser's HTTP cache has the
// bundle and the snapshot's descriptor; OPFS has the snapshot and any disk
// chunks. Nothing the guest wrote is kept (so that the overlay is pristine
// and the snapshot is restored: see "Return visits" in the README).

/** The target, in milliseconds. Recorded and reported, not a gate: a runner's speed varies. */
const TARGET_MS = 2000;
/** The bound that fails the test: a restore that takes this long has hung or fallen back to a cold boot. */
const LIMIT_MS = 15_000;

interface Visit {
  start: string | undefined;
  reason: string | undefined;
  promptMs: number;
  source: string | undefined;
  workerMs: number | undefined;
  restore: Record<string, number | string> | undefined;
  chunksFetched: number;
  requests: number;
  isolated: boolean;
}

const figures: Record<string, unknown> = {};

function note(markdown: string): void {
  console.log(markdown);
  const summary = process.env.GITHUB_STEP_SUMMARY;
  if (summary) appendFileSync(summary, `${markdown}\n`);
}

test.afterAll(() => {
  mkdirSync("test-results-deployed", { recursive: true });
  writeFileSync("test-results-deployed/figures.json", `${JSON.stringify(figures, null, 2)}\n`);
});

/**
 * Watches a context for Content-Security-Policy violations: the event, which
 * fires in the page, and the console's "Refused to ..." messages, which is
 * where a worker's are reported. A missing directive is a blank page, so none
 * is allowed. Returns the list, which stays empty if the policy fits.
 */
async function watchPolicy(context: BrowserContext): Promise<string[]> {
  const violations: string[] = [];
  await context.exposeBinding("rvpodViolation", (_source: unknown, text: string) => void violations.push(text));
  await context.addInitScript(() => {
    addEventListener("securitypolicyviolation", (e: SecurityPolicyViolationEvent) => {
      void (window as unknown as { rvpodViolation: (t: string) => void }).rvpodViolation(
        `${e.violatedDirective} blocked ${e.blockedURI || "inline"} (${e.sourceFile}:${e.lineNumber})`,
      );
    });
  });
  context.on("console", (message: { text(): string }) => {
    if (/content security policy|refused to /i.test(message.text())) violations.push(`console: ${message.text()}`);
  });
  return violations;
}

/** Counts what a page asks the network for, workers' requests included. */
function watch(page: Page) {
  const urls: string[] = [];
  page.context().on("request", (request) => urls.push(request.url()));
  return urls;
}

/** What the page says about how it started, read once the prompt is there. */
async function visit(page: Page, urls: string[]): Promise<Visit> {
  await expect(page.locator("body")).toHaveAttribute("data-state", "running", { timeout: 120_000 });
  await waitForPrompt(page, 60_000);
  await expect(page.locator("body")).toHaveAttribute("data-prompt-ms", /^\d+$/, { timeout: 30_000 });
  return page.evaluate((requests) => {
    const d = document.body.dataset;
    const report = JSON.parse(d.timings ?? "null") as { totalMs?: number; restore?: Record<string, number | string> } | null;
    return {
      start: d.start,
      reason: d.reason,
      promptMs: Number(d.promptMs),
      source: report?.restore?.source as string | undefined,
      workerMs: report?.totalMs,
      restore: report?.restore,
      chunksFetched: Number(d.chunksFetched ?? 0),
      requests,
      isolated: crossOriginIsolated,
    };
  }, urls.length);
}

test("the deployment sends the headers the page needs", async ({ request, page }) => {
  const root = await request.get("/");
  expect(root.status()).toBe(200);
  const h = root.headers();
  expect(h["cross-origin-opener-policy"]).toBe("same-origin");
  expect(h["cross-origin-embedder-policy"]).toBe("require-corp");
  expect(h["cross-origin-resource-policy"]).toBe("same-origin");
  expect(h["content-type"]).toContain("text/html");
  expect(h["cache-control"]).toBe("no-cache, no-transform");
  expect(h["etag"]).toBeTruthy();
  const csp = h["content-security-policy"] ?? "";
  for (const directive of ["default-src 'self'", "script-src 'self' 'wasm-unsafe-eval'", "worker-src 'self'", "frame-ancestors 'none'"]) {
    expect(csp, directive).toContain(directive);
  }
  // Revalidation is a 304.
  const again = await request.get("/", { headers: { "If-None-Match": h["etag"] ?? "" } });
  expect(again.status()).toBe(304);

  // The release the page names, and what is under it.
  const html = await root.text();
  const base = /<meta name="rvpod-base" content="(\/r\/[0-9a-f]{16}\/)"/.exec(html)?.[1];
  expect(base, "the page names its release").toBeTruthy();
  for (const [path, type] of [
    ["dist/main.js", "javascript"],
    ["dist/worker.js", "javascript"],
    ["dist/rvpod_web_bg.wasm", "application/wasm"],
    ["rootfs/manifest.json", "application/json"],
    ["snapshot/snapshot.json", "application/json"],
    ["snapshot/snapshot.bin", "application/octet-stream"],
    ["images/python/manifest.json", "application/json"],
    ["images/python/snapshot/snapshot.json", "application/json"],
    ["images/python/snapshot/snapshot.bin", "application/octet-stream"],
  ] as const) {
    const response = await request.head(`${base}${path}`);
    expect(response.status(), path).toBe(200);
    expect(response.headers()["content-type"], path).toContain(type);
    expect(response.headers()["cache-control"], path).toBe("public, max-age=31536000, immutable");
    expect(response.headers()["cross-origin-resource-policy"], path).toBe("same-origin");
  }
  expect((await request.get(`${base}nothing-here`)).status()).toBe(404);

  const violations = await watchPolicy(page.context());
  await page.goto("/");
  expect(await page.evaluate(() => crossOriginIsolated)).toBe(true);
  await expect(page.locator("body")).toHaveAttribute("data-state", "running", { timeout: 120_000 });
  expect(violations).toEqual([]);
});

test("a first visit boots to a shell, and a second load restores from the cache within the target", async ({ browser }, info) => {
  // A first visit in a fresh browser context: a shell that works.
  const first = await browser.newContext();
  const violations = await watchPolicy(first);
  const page1 = await first.newPage();
  const urls1 = watch(page1);
  const errors: string[] = [];
  page1.on("pageerror", (error) => errors.push(String(error)));
  await page1.goto("/");
  const cold = await visit(page1, urls1);
  await page1.locator("#terminal").click();
  const arch = await run(page1, "uname -m; echo smoke-$((6*7))", "smoke-42");
  expect(arch).toContain("riscv64");
  // The published snapshot is the one this build's emulator can restore: if it
  // were not, the page would cold boot, quietly, and only the target would suffer.
  expect(cold.start, `the first visit's start (${cold.reason ?? ""})`).toBe("restored");
  expect(cold.source, "a first visit restores from the network").toBe("network");
  await first.close();

  // Another fresh context, visited twice. The first load of it fills the
  // caches and is a first visit's time; the second is the warm one. The shell
  // is not used in between, so the disk's overlay stays empty.
  const context = await browser.newContext();
  const warmViolations = await watchPolicy(context);
  const page2 = await context.newPage();
  const urls2 = watch(page2);
  await page2.goto("/");
  const firstLoad = await visit(page2, urls2);
  expect(firstLoad.start, `the first load's start (${firstLoad.reason ?? ""})`).toBe("restored");
  await page2.close();

  const page3 = await context.newPage();
  const urls3 = watch(page3);
  page3.on("pageerror", (error) => errors.push(String(error)));
  await page3.goto("/");
  const warm = await visit(page3, urls3);

  // The warm load: restored, from OPFS, with nothing to fetch for the disk.
  expect(warm.start, `the warm load's start (${warm.reason ?? ""})`).toBe("restored");
  expect(warm.source).toBe("cache");
  expect(warm.isolated).toBe(true);
  await page3.locator("#terminal").click();
  const arch3 = await run(page3, "uname -m; echo warm-$((6*7))", "warm-42");
  expect(arch3).toContain("riscv64");
  expect(errors).toEqual([]);

  const r = warm.restore ?? {};
  const ms = (v: unknown) => (typeof v === "number" ? v.toFixed(0) : "-");
  figures["first visit (new browser context)"] = cold;
  figures["first load (caches filling)"] = firstLoad;
  figures["warm load"] = warm;
  const met = warm.promptMs <= TARGET_MS;
  note(
    [
      `### rvpod time to prompt (${info.project.use.baseURL})`,
      "",
      "| Load | Start | Prompt after navigation | Worker | Requests |",
      "| --- | --- | --- | --- | --- |",
      `| First visit, fresh browser | ${cold.start} | ${cold.promptMs} ms | ${ms(cold.workerMs)} ms | ${cold.requests} |`,
      `| First load, caches filling | ${firstLoad.start} (${firstLoad.source ?? "-"}) | ${firstLoad.promptMs} ms | ${ms(firstLoad.workerMs)} ms | ${firstLoad.requests} |`,
      `| **Warm load** | **${warm.start}** (${warm.source}) | **${warm.promptMs} ms** | ${ms(warm.workerMs)} ms | ${warm.requests} |`,
      "",
      `Warm restore: descriptor ${ms(r.descriptorMs)}, fetch ${ms(r.fetchMs)}, verify ${ms(r.verifyMs)}, layout ${ms(r.layoutMs)}, ` +
        `overlay ${ms(r.overlayMs)}, state ${ms(r.stateMs)}, write ${ms(r.writeMs)}, restore ${ms(r.restoreMs)}, reseed ${ms(r.reseedMs)} ms.`,
      "",
      `Exit criterion (an interactive shell within ${TARGET_MS / 1000} s of page load, warm): **${met ? "met" : "not met"}** (${warm.promptMs} ms).`,
    ].join("\n"),
  );
  // The policy fits the page: nothing was blocked, in the first visit or the
  // warm one. Checked after the figures are written, so they are kept.
  expect([...violations, ...warmViolations]).toEqual([]);
  expect(cold.promptMs).toBeLessThan(60_000);
  expect(warm.promptMs).toBeLessThan(LIMIT_MS);
  await context.close();
});

/**
 * What the page says about how a Python container came up, read once the
 * REPL's `>>> ` is on the terminal (the page records when, from navigation).
 */
async function replVisit(page: Page, urls: string[], timeout: number): Promise<Visit> {
  await expect(page.locator("body")).toHaveAttribute("data-container", "running", { timeout });
  await expect
    .poll(async () => (await screenLines(page)).some((line) => line.startsWith(">>> ")), {
      message: "the REPL's prompt",
      timeout,
      intervals: [250],
    })
    .toBe(true);
  await expect(page.locator("body")).toHaveAttribute("data-prompt-ms", /^\d+$/, { timeout: 30_000 });
  return page.evaluate((requests) => {
    const d = document.body.dataset;
    const report = JSON.parse(d.timings ?? "null") as { totalMs?: number; restore?: Record<string, number | string> } | null;
    return {
      start: d.start,
      reason: d.reason,
      promptMs: Number(d.promptMs),
      source: report?.restore?.source as string | undefined,
      workerMs: report?.totalMs,
      restore: report?.restore,
      chunksFetched: Number(d.chunksFetched ?? 0),
      requests,
      isolated: crossOriginIsolated,
    };
  }, urls.length);
}

/** A context that has chosen "Python 3 (container)", as a visitor does with the page's selector (remembered in localStorage). */
async function pythonContext(browser: import("@playwright/test").Browser) {
  const context = await browser.newContext();
  await context.addInitScript(() => {
    try {
      localStorage.setItem("rvpod.machine", "python");
    } catch {
      // The page falls back to the Alpine shell, and the test says so.
    }
  });
  return context;
}

test("Python 3 (container): the REPL from a cold boot and from the snapshot, and 6*7 is 42", async ({ browser }, info) => {
  test.setTimeout(900_000);
  // Cold: `?snapshot=off` (the one public parameter) boots the guest, makes the
  // bundle from the image disk and starts the REPL: Python's files are read
  // from the image disk's chunks over the network.
  const coldContext = await pythonContext(browser);
  const violations = await watchPolicy(coldContext);
  const coldPage = await coldContext.newPage();
  const errors: string[] = [];
  coldPage.on("pageerror", (error) => errors.push(String(error)));
  const coldUrls = watch(coldPage);
  await coldPage.goto("/?snapshot=off");
  const cold = await replVisit(coldPage, coldUrls, 280_000);
  expect(cold.start).toBe("cold");
  await coldPage.locator("#terminal").click();
  await coldPage.keyboard.type("6*7\n");
  await expect.poll(async () => (await screenLines(coldPage)).includes("42"), { timeout: 60_000, intervals: [200] }).toBe(true);
  await coldContext.close();

  // From the snapshot: a fresh context's first load (the snapshot comes over
  // the network), then a warm one (it is in OPFS).
  const context = await pythonContext(browser);
  const warmViolations = await watchPolicy(context);
  const page1 = await context.newPage();
  const urls1 = watch(page1);
  page1.on("pageerror", (error) => errors.push(String(error)));
  await page1.goto("/");
  const first = await replVisit(page1, urls1, 120_000);
  expect(first.start, `the first load's start (${first.reason ?? ""})`).toBe("restored");
  expect(first.source).toBe("network");
  await page1.locator("#terminal").click();
  await page1.keyboard.type("6*7\n");
  await expect.poll(async () => (await screenLines(page1)).includes("42"), { timeout: 60_000, intervals: [200] }).toBe(true);
  await page1.close();

  const page2 = await context.newPage();
  const urls2 = watch(page2);
  page2.on("pageerror", (error) => errors.push(String(error)));
  await page2.goto("/");
  const warm = await replVisit(page2, urls2, 120_000);
  expect(warm.start, `the warm load's start (${warm.reason ?? ""})`).toBe("restored");
  expect(warm.source).toBe("cache");
  await page2.locator("#terminal").click();
  await page2.keyboard.type("6*7\n");
  await expect.poll(async () => (await screenLines(page2)).includes("42"), { timeout: 60_000, intervals: [200] }).toBe(true);
  expect(errors).toEqual([]);

  const ms = (v: unknown) => (typeof v === "number" ? v.toFixed(0) : "-");
  figures["python cold"] = cold;
  figures["python snapshot, first load"] = first;
  figures["python snapshot, warm"] = warm;
  note(
    [
      `### rvpod Python 3 (container): time to \`>>> \` (${info.project.use.baseURL})`,
      "",
      "| Load | Start | `>>> ` after navigation | Worker | Requests |",
      "| --- | --- | --- | --- | --- |",
      `| Cold boot (\`?snapshot=off\`) | ${cold.start} | ${cold.promptMs} ms | ${ms(cold.workerMs)} ms | ${cold.requests} |`,
      `| From snapshot, first load | ${first.start} (${first.source ?? "-"}) | ${first.promptMs} ms | ${ms(first.workerMs)} ms | ${first.requests} |`,
      `| **From snapshot, warm** | **${warm.start}** (${warm.source}) | **${warm.promptMs} ms** | ${ms(warm.workerMs)} ms | ${warm.requests} |`,
      "",
      "The snapshot has the REPL already running, so a restore needs no Python start-up; a cold boot starts the guest and Python from the image disk.",
    ].join("\n"),
  );
  expect([...violations, ...warmViolations]).toEqual([]);
  expect(warm.promptMs).toBeLessThan(LIMIT_MS);
  await context.close();
});
