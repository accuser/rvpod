/**
 * The benchmark: how fast the emulator runs in each browser.
 *
 * It boots Alpine from its root disk, runs a fixed, deterministic shell
 * workload (`scripts/bench-workload.sh`, which the native benchmark in
 * `crates/rvpod-machine/tests/bench.rs` runs too), and records:
 *
 * - boot time to the prompt, cold (empty OPFS: every chunk is fetched) and
 *   warm (after a clean shutdown and a reload: nothing is fetched);
 * - "running" MIPS: instructions retired per second spent inside the
 *   interpreter, which leaves out the time the guest sleeps. That is the
 *   emulator's speed. It is measured over the boot and over the workload.
 *
 * It is a record, not a test of speed: nothing here fails for being slow.
 * It does fail if the workload does not finish or its output is wrong, so a
 * figure is never recorded for a run that did not do the work.
 *
 * Results go to `bench-results/<project>.json`; `report.mjs` joins them.
 */

import { mkdir, readFile, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { expect, test, type Page } from "../tests/fixtures.ts";
import { counters, screenLines, waitForPrompt } from "../tests/helpers.ts";

const here = dirname(fileURLToPath(import.meta.url));
const OUT = process.env.RVPOD_BENCH_OUT ?? join(here, "..", "bench-results");
/** Workload runs per boot. The first also warms the guest's page cache. */
const RUNS = 3;

interface Snapshot {
  instret: number;
  busyMs: number;
  wallMs: number;
}

async function snapshot(page: Page): Promise<Snapshot> {
  return page.evaluate(() => {
    const data = document.body.dataset;
    return {
      instret: Number(data.instret),
      busyMs: Number(data.busyMs),
      wallMs: Number(data.wallMs),
    };
  });
}

/**
 * The worker posts its counters between slices, and an idle guest has none:
 * an empty line makes the shell print a prompt, which wakes it. Returns the
 * first counters that are newer than `after`.
 */
async function freshSnapshot(page: Page, after?: Snapshot): Promise<Snapshot> {
  const floor = after ?? (await snapshot(page));
  await page.waitForTimeout(600);
  await page.keyboard.type("\n");
  await expect
    .poll(async () => (await snapshot(page)).wallMs, { message: "fresh counters", timeout: 30_000, intervals: [100] })
    .toBeGreaterThan(floor.wallMs + 500);
  return snapshot(page);
}

const mips = (from: Snapshot, to: Snapshot) =>
  (to.instret - from.instret) / ((to.busyMs - from.busyMs) / 1000) / 1e6;

/** Seconds the page took to show the prompt, counted from just before navigation. */
async function secondsToPrompt(page: Page, navigate: () => Promise<unknown>): Promise<number> {
  const begun = Date.now();
  await navigate();
  await waitForPrompt(page);
  return (Date.now() - begun) / 1000;
}

async function kernelLoadedSeconds(page: Page): Promise<number> {
  const text = (await page.locator("#boot").textContent()) ?? "";
  return Number(/([\d.]+) s/.exec(text)?.[1] ?? NaN);
}

test("benchmark: boot to the prompt, cold and warm, and a fixed workload", async ({ page, browser, browserName }, info) => {
  const workload = (await readFile(join(here, "..", "..", "scripts", "bench-workload.sh"), "utf8")).trim();
  const pageErrors: string[] = [];
  page.on("pageerror", (error) => pageErrors.push(String(error)));

  // Cold: nothing in this context's OPFS.
  const cold = {
    promptSeconds: await secondsToPrompt(page, () => page.goto("/?snapshot=off")),
    kernelLoadedSeconds: NaN,
    chunksFetched: 0,
    bytesFetched: 0,
  };
  await expect(page.locator("body")).toHaveAttribute("data-boot", "disk");
  cold.kernelLoadedSeconds = await kernelLoadedSeconds(page);
  await page.locator("#terminal").click();

  // The boot's own figures, over everything up to the prompt (and a moment past it).
  const atPrompt = await freshSnapshot(page);
  const boot = {
    instret: atPrompt.instret,
    busyMs: atPrompt.busyMs,
    mips: atPrompt.instret / (atPrompt.busyMs / 1000) / 1e6,
  };

  const runs: { instret: number; busyMs: number; wallMs: number; mips: number }[] = [];
  let last = atPrompt;
  for (let run = 0; run < RUNS; run++) {
    await page.keyboard.type(`${workload}\n`);
    await expect
      .poll(async () => (await screenLines(page)).filter((line) => line === "bench-end-42").length, {
        message: `workload run ${run + 1} finishing`,
        timeout: 180_000,
        intervals: [250],
      })
      .toBe(run + 1);
    const lines = await screenLines(page);
    // sha256 of 512 KiB of zeros, so a wrong answer is noticed.
    expect(lines, "the checksum of 512 KiB of zeros").toContain("07854d2fef297a06");
    const after = await freshSnapshot(page, last);
    runs.push({
      instret: after.instret - last.instret,
      busyMs: after.busyMs - last.busyMs,
      wallMs: after.wallMs - last.wallMs,
      mips: mips(last, after),
    });
    last = after;
  }
  const c = await counters(page);
  cold.chunksFetched = c.fetched;
  cold.bytesFetched = c.bytes;

  // Warm: a clean shutdown (so ext4 has no journal to replay, which would
  // read chunks this boot never touched), then a reload.
  await page.keyboard.type("mount -o remount,ro / && poweroff -f\n");
  await expect(page.locator("body")).toHaveAttribute("data-state", "stopped", { timeout: 30_000 });
  const warm = {
    promptSeconds: await secondsToPrompt(page, () => page.reload()),
    kernelLoadedSeconds: NaN,
    chunksFetched: -1,
  };
  warm.kernelLoadedSeconds = await kernelLoadedSeconds(page);
  warm.chunksFetched = (await counters(page)).fetched;
  expect(warm.chunksFetched, "a warm boot fetches nothing").toBe(0);

  // What the machine's own probe chose, as the page shows it (from the warm
  // boot's page, which probes again on every load).
  const timedWaits = await page.locator("body").getAttribute("data-timed-waits");
  const userAgent = await page.evaluate(() => navigator.userAgent);
  const result = {
    kind: "browser",
    engine: browserName,
    version: browser.version(),
    userAgent,
    timedWaits,
    boot,
    cold,
    warm,
    workload: { command: workload, runs },
  };
  expect(pageErrors).toEqual([]);

  await mkdir(OUT, { recursive: true });
  await writeFile(join(OUT, `${info.project.name}.json`), `${JSON.stringify(result, null, 2)}\n`);
  console.log(
    `[bench ${info.project.name}] cold ${cold.promptSeconds.toFixed(1)} s, warm ${warm.promptSeconds.toFixed(1)} s; ` +
      `boot ${boot.mips.toFixed(1)} MIPS; workload ${runs.map((r) => r.mips.toFixed(1)).join(", ")} MIPS`,
  );
});
