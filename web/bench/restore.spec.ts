/**
 * The restore's cost in each browser: how long a page takes to show a
 * prompt from a snapshot, step by step, cold (nothing cached) and warm (the
 * snapshot in OPFS), and for each way of checking RAM.
 *
 * It is a record, not a gate: the 2 s target is measured here and gated
 * nowhere (phase 6c measures it against the published assets). It does fail
 * if a load does not restore, so a figure is never recorded for a cold boot.
 *
 * Results go to `bench-results/restore/<project>.json`.
 */

import { existsSync } from "node:fs";
import { mkdir, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { expect, test, type Page } from "../tests/fixtures.ts";
import { waitForPrompt } from "../tests/helpers.ts";

const here = dirname(fileURLToPath(import.meta.url));
const OUT = join(process.env.RVPOD_BENCH_OUT ?? join(here, "..", "bench-results"), "restore");
const LOADS = Number(process.env.RVPOD_RESTORE_LOADS ?? 7);
const MODES = ["two-pass", "retain", "skip"] as const;

interface Load {
  promptMs: number;
  workerMs: number;
  descriptorMs: number;
  fetchMs: number;
  verifyMs: number;
  layoutMs: number;
  checkMs: number;
  overlayMs: number;
  stateMs: number;
  writeMs: number;
  restoreMs: number;
  reseedMs: number;
  source: string;
  memoryGrowthMiB: number;
}

const median = (values: number[]) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)] ?? NaN;

async function load(page: Page, query: string): Promise<Load> {
  await page.goto(`/?${query}`);
  await expect(page.locator("body")).toHaveAttribute("data-state", "running", { timeout: 120_000 });
  const d = await page.evaluate(() => ({
    start: document.body.dataset.start,
    reason: document.body.dataset.reason,
    timings: JSON.parse(document.body.dataset.timings ?? "null"),
    before: Number(document.body.dataset.wasmMemoryBefore),
    after: Number(document.body.dataset.wasmMemoryAfter),
  }));
  expect({ start: d.start, reason: d.reason }, `how ${query} started`).toEqual({ start: "restored", reason: "" });
  await waitForPrompt(page, 60_000);
  const promptMs = Number(await page.locator("body").getAttribute("data-prompt-ms"));
  const r = d.timings.restore;
  return {
    promptMs,
    workerMs: d.timings.totalMs,
    descriptorMs: r.descriptorMs,
    fetchMs: r.fetchMs,
    verifyMs: r.verifyMs,
    layoutMs: r.layoutMs,
    checkMs: r.checkMs,
    overlayMs: r.overlayMs,
    stateMs: r.stateMs,
    writeMs: r.writeMs,
    restoreMs: r.restoreMs,
    reseedMs: r.reseedMs,
    source: r.source,
    memoryGrowthMiB: (d.after - d.before) / 2 ** 20,
  };
}

test("benchmark: restore to a prompt, cold and warm, for each RAM check", async ({ page, browser, browserName }, info) => {
  test.skip(!existsSync(join(here, "..", "..", "target", "web", "snapshot", "snapshot.json")), "no snapshot built");
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(String(error)));

  // First visit: the snapshot comes from the network (and the chunk cache is empty).
  const first = await load(page, "machine=first&snapshotcheck=retain");
  expect(first.source).toBe("network");

  const modes: Record<string, { median: Load; loads: Load[] }> = {};
  for (const mode of MODES) {
    const loads: Load[] = [];
    for (let i = 0; i < LOADS; i++) {
      const l = await load(page, `machine=${mode}-${i}&snapshotcheck=${mode}`);
      expect(l.source).toBe("cache");
      loads.push(l);
    }
    const med = {} as Record<string, number | string>;
    for (const key of Object.keys(loads[0]!) as (keyof Load)[]) {
      med[key] = key === "source" ? "cache" : median(loads.map((l) => l[key] as number));
    }
    modes[mode] = { median: med as unknown as Load, loads };
  }

  // The cold boot from the same disk, for comparison (its chunks are cached by now: the warm figure).
  await page.goto("/?snapshot=off&machine=cold");
  await expect(page.locator("body")).toHaveAttribute("data-state", "running", { timeout: 120_000 });
  await waitForPrompt(page);
  const coldBootPromptMs = Number(await page.locator("body").getAttribute("data-prompt-ms"));

  expect(errors).toEqual([]);
  const result = { engine: browserName, version: browser.version(), loads: LOADS, first, modes, coldBootPromptMs };
  await mkdir(OUT, { recursive: true });
  await writeFile(join(OUT, `${info.project.name}.json`), `${JSON.stringify(result, null, 2)}\n`);
  const f = (n: number) => n.toFixed(0).padStart(4);
  console.log(
    `[restore ${info.project.name}] first visit ${first.promptMs.toFixed(0)} ms; cold boot (warm cache) ${coldBootPromptMs.toFixed(0)} ms\n` +
      "  mode      prompt worker  fetch verify layout check overlay state write restore reseed  mem+MiB\n" +
      MODES.map((m) => {
        const x = modes[m]!.median;
        return (
          `  ${m.padEnd(9)} ${f(x.promptMs)}   ${f(x.workerMs)}   ${f(x.fetchMs)}   ${f(x.verifyMs)}   ${f(x.layoutMs)}  ${f(x.checkMs)}    ${f(x.overlayMs)}  ${f(x.stateMs)}  ${f(x.writeMs)}    ${f(x.restoreMs)}  ${f(x.reseedMs)}  ${x.memoryGrowthMiB.toFixed(1)}`
        );
      }).join("\n"),
  );
});
