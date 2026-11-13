// Joins the benchmark's results into one JSON record and a Markdown table.
//
//   node bench/report.mjs [RESULTS_DIR] [--summary]
//
// RESULTS_DIR (default `bench-results`) holds `<engine>.json` from the
// browser benchmark and `native.json` from the native one. This writes
// `bench.json` there, prints the table, and with `--summary` appends the
// table to $GITHUB_STEP_SUMMARY as well.

import { appendFile, readdir, readFile, writeFile } from "node:fs/promises";
import { cpus, totalmem } from "node:os";
import { join } from "node:path";

const args = process.argv.slice(2);
const dir = args.find((arg) => !arg.startsWith("--")) ?? "bench-results";

const median = (values) => {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.floor(sorted.length / 2)];
};

const files = (await readdir(dir)).filter((name) => name.endsWith(".json") && name !== "bench.json");
const results = [];
for (const name of files.sort()) results.push(JSON.parse(await readFile(join(dir, name), "utf8")));
// Native last, so it reads as the yardstick.
results.sort((a, b) => Number(a.kind === "native") - Number(b.kind === "native"));
if (results.length === 0) throw new Error(`no results in ${dir}`);

const record = {
  date: new Date().toISOString().slice(0, 10),
  commit: process.env.GITHUB_SHA ?? null,
  runner: {
    label: process.env.RUNNER_NAME ? `${process.env.RUNNER_OS ?? ""} ${process.env.RUNNER_ARCH ?? ""} (${process.env.ImageOS ?? "hosted"})`.trim() : "local",
    cpu: cpus()[0]?.model ?? "unknown",
    cores: cpus().length,
    memoryGiB: Math.round(totalmem() / 2 ** 30),
  },
  results: results.map((r) => ({
    engine: r.engine,
    version: r.version,
    timedWaits: r.timedWaits ?? null,
    bootColdSeconds: r.cold?.promptSeconds ?? null,
    bootWarmSeconds: r.warm?.promptSeconds ?? null,
    bootRunningMips: r.boot.mips,
    workloadRunningMips: median(r.workload.runs.map((run) => run.mips)),
    workloadRunsMips: r.workload.runs.map((run) => run.mips),
    workloadMillionInstructions: median(r.workload.runs.map((run) => run.instret)) / 1e6,
  })),
};

const n = (value, digits = 1) => (value === null || value === undefined ? "n/a" : value.toFixed(digits));
const lines = [
  "### rvpod benchmark",
  "",
  `${record.date}, commit \`${(record.commit ?? "local").slice(0, 12)}\`, ${record.runner.label}: ` +
    `${record.runner.cpu}, ${record.runner.cores} cores, ${record.runner.memoryGiB} GiB.`,
  "",
  "| Engine | Version | Boot cold (s) | Boot warm (s) | Boot MIPS | Workload MIPS | Workload (M instr) |",
  "| --- | --- | ---: | ---: | ---: | ---: | ---: |",
  ...record.results.map(
    (r) =>
      `| ${r.engine} | ${r.version} | ${n(r.bootColdSeconds)} | ${n(r.bootWarmSeconds)} | ` +
      `${n(r.bootRunningMips)} | ${n(r.workloadRunningMips)} | ${n(r.workloadMillionInstructions, 0)} |`,
  ),
  "",
  "MIPS is instructions retired per second spent inside the interpreter (idle sleep excluded); " +
    "the workload figure is the median of three runs. Boot times are to the shell prompt: cold fetches " +
    "the chunks it needs, warm finds them in OPFS (native has no network or cache, so its boot is warm).",
  "",
];
// Not a failure: a healthy Chromium or Firefox that reports `fallback` has
// lost the efficient idle sleep (or its probe missed once), which is worth a look.
const drift = record.results.filter((r) => ["chromium", "firefox"].includes(r.engine) && r.timedWaits === "fallback");
if (drift.length > 0) {
  const names = drift.map((r) => r.engine).join(" and ");
  lines.push(`> **Check:** ${names} reported \`fallback\` for timed waits, where \`waitasync\` is expected.`, "");
  console.log(`::warning title=Timed waits::${names} reported fallback for timed waits (expected waitasync)`);
}
const markdown = lines.join("\n");

await writeFile(join(dir, "bench.json"), `${JSON.stringify(record, null, 2)}\n`);
console.log(markdown);
if (args.includes("--summary") && process.env.GITHUB_STEP_SUMMARY) {
  await appendFile(process.env.GITHUB_STEP_SUMMARY, `${markdown}\n`);
}
