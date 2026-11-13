/**
 * The demo page: an xterm.js terminal on Alpine, booted from its root disk
 * (or, with `?boot=initramfs`, from the initramfs).
 *
 * It also exposes `window.rvpodDemo` (the terminal and the machine) and keeps
 * the status line in the DOM, so the Playwright tests can read both.
 */

import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";

import type { BootReport, DiskInfo, Stats } from "./protocol.ts";
import { resolveParams } from "./params.ts";
import { probeTimedWaits } from "./ring.ts";
import { coldNote } from "./snapshot.ts";
import { RvpodVm } from "./vm.ts";

declare global {
  interface Window {
    rvpodDemo?: { term: Terminal; vm: RvpodVm; probeTimedWaits: typeof probeTimedWaits };
  }
}

function element(id: string): HTMLElement {
  const found = document.getElementById(id);
  if (!found) throw new Error(`missing #${id}`);
  return found;
}

function setState(state: string): void {
  element("state").textContent = state;
  document.body.dataset.state = state;
}

function showStats(stats: Stats): void {
  // Two figures: instructions per second spent inside the interpreter (its
  // speed), and per second of wall time since boot (what the guest got, which
  // is lower while it sleeps).
  // Nothing to divide by before the first slice has run.
  const mips = (ms: number) =>
    ms > 0 && Number.isFinite(stats.instret) ? stats.instret / (ms / 1000) / 1e6 : undefined;
  const show = (value: number | undefined) => (value === undefined ? "\u2013" : value.toFixed(1));
  const busy = mips(stats.busyMs);
  element("mips").textContent =
    `${show(busy)} MIPS running, ${show(mips(stats.wallMs))} MIPS overall, ` +
    `guest clock ${stats.guestSeconds.toFixed(1)} s`;
  if (busy !== undefined) document.body.dataset.mips = busy.toFixed(2);
  // The raw counters, for the benchmark, which needs differences of them.
  const data = document.body.dataset;
  data.instret = String(stats.instret);
  data.busyMs = stats.busyMs.toFixed(2);
  data.wallMs = stats.wallMs.toFixed(2);
}

/**
 * What the address may say depends on where the page is served from: see
 * `params.ts`. On a deployment only `?snapshot=off` is read; the assets come
 * from `<meta name="rvpod-base">`.
 */
const params = resolveParams({
  search: location.search,
  hostname: location.hostname,
  origin: location.origin,
  href: location.href,
  meta: (name) => document.querySelector<HTMLMetaElement>(`meta[name="${name}"]`)?.content,
});
document.body.dataset.params = params.mode;
document.body.dataset.paramsIgnored = params.ignored.join(",");
if (params.ignored.length > 0) {
  console.warn(`rvpod: ignored the address's ${params.ignored.join(", ")} (see params.ts for what a page honours)`);
}

/**
 * Where the boot assets are. By default the dev server's own paths; with a
 * base (`<meta name="rvpod-base">` in the page, which the deploy sets, or
 * `?base=` on a development page) the same files are looked for under it:
 * `Image`, `initramfs.cpio`, `rootfs/manifest.json` and `snapshot/snapshot.json`.
 * Each can still be set on its own (`?kernel=`, `?disk=`, `?snapshot=`) on a
 * development page, to an allowed origin. A base on
 * another origin must send CORS headers, and `Cross-Origin-Resource-Policy:
 * cross-origin` for a page that is cross-origin isolated.
 */
const base = (
  params.get("base") ??
  document.querySelector<HTMLMetaElement>('meta[name="rvpod-base"]')?.content ??
  ""
).replace(/\/+$/, "");
const under = (path: string, dev: string) => (base ? `${base}/${path}` : dev);
const KERNEL_URL = params.get("kernel") ?? under("Image", "/assets/Image");
const INITRD_URL = under("initramfs.cpio", "/assets/initramfs.cpio");
/** The manifest `scripts/chunk-rootfs.sh` makes and the dev server serves. */
const MANIFEST_URL = params.get("disk") ?? under("rootfs/manifest.json", "/disk/manifest.json");
/** The descriptor `scripts/build-snapshot.sh` makes beside the snapshot. */
const snapshotParam = params.get("snapshot");
const SNAPSHOT_ENABLED = snapshotParam !== "off";
const SNAPSHOT_URL =
  snapshotParam && snapshotParam !== "off" ? snapshotParam : under("snapshot/snapshot.json", "/snapshot/snapshot.json");
const DISK_CMDLINE = "console=ttyS0 earlycon=sbi root=/dev/vda rw init=/sbin/rvpod-init";

function showDisk(stats: Stats): void {
  const disk = stats.disk;
  if (!disk) return;
  const mib = (bytes: number) => (bytes / (1 << 20)).toFixed(1);
  // Chunks are fetched on demand, so the cache is normally a small part of
  // the image: say so, rather than showing a fraction that reads as unfinished.
  element("disk").textContent =
    `${disk.chunksCached} chunks cached (fetched on demand), ` +
    `${disk.chunksFetched} fetched this session (${mib(disk.bytesFetched)} MiB)`;
  element("overlay").textContent = `${(disk.overlayBytes / 1024).toFixed(0)} KiB`;
  // For the tests, which read the counters from the page.
  const data = document.body.dataset;
  data.chunksFetched = String(disk.chunksFetched);
  data.chunksCached = String(disk.chunksCached);
  data.bytesFetched = String(disk.bytesFetched);
  data.overlayBytes = String(disk.overlayBytes);
  data.flushes = String(disk.storage.flushes);
  data.flushMs = disk.storage.flushMs.toFixed(2);
  data.writes = String(disk.storage.writes);
  data.writeMs = disk.storage.writeMs.toFixed(2);
}

/** The seconds a figure of milliseconds is, for the header. */
function seconds(ms: number): string {
  return (ms / 1000).toFixed(2);
}

/** Says how this machine came up: restored from a snapshot, or cold booted and why. */
function describeStart(report: BootReport | undefined): void {
  if (!report) return;
  const data = document.body.dataset;
  data.start = report.mode;
  data.reason = report.reason ?? "";
  data.timings = JSON.stringify(report);
  data.overlayState = report.overlay ?? "";
  if (report.mode === "restored" && report.restore) {
    const r = report.restore;
    element("start").textContent =
      `restored from snapshot in ${seconds(report.totalMs)} s ` +
      `(${(r.bytes / 1e6).toFixed(1)} MB from ${r.source === "cache" ? "OPFS" : "the network"}, ` +
      `restore ${seconds(r.restoreMs)} s, reseed ${seconds(r.reseedMs)} s)`;
    data.reseed = report.reseed ? `${report.reseed.credited ? "credited" : "mixed"},${report.reseed.reseeded ? "reseeded" : "queued"}` : "";
    if (report.memory) {
      data.wasmMemoryBefore = String(report.memory.before);
      data.wasmMemoryAfter = String(report.memory.after);
    }
  } else {
    element("start").textContent = coldNote(report.reason ?? "disabled", report.detail);
  }
}

/** The prompt, as the guest prints it, for the time-to-prompt figure. */
const PROMPT = "rvpod# ";
let promptSeen = false;
let promptTail = "";
/** Watches guest output for the first prompt and records when it appeared. */
function watchForPrompt(bytes: Uint8Array): void {
  if (promptSeen) return;
  promptTail = (promptTail + new TextDecoder("latin1").decode(bytes)).slice(-4096);
  if (!promptTail.includes(PROMPT)) return;
  promptSeen = true;
  // Milliseconds since the navigation began: what a visitor waited.
  const ms = performance.now();
  document.body.dataset.promptMs = ms.toFixed(0);
  element("start").textContent += ` \u2013 prompt after ${seconds(ms)} s`;
}

function showNotice(text: string): void {
  element("notice").textContent = text;
}

/** Says what opening the disk found, when it is not the ordinary case. */
function describeDisk(info: DiskInfo | undefined): void {
  if (!info) return;
  if (info.cleared) showNotice("Started from the clean base image: the overlay was deleted.");
  else if (info.overlay === "new-image")
    showNotice("This is a new disk image, so the earlier overlay was discarded.");
  else if (info.overlay === "damaged")
    showNotice(
      "The saved overlay was damaged (its record of written blocks could not be read), " +
        "so it was discarded and the disk starts from the base image.",
    );
  else if (info.cache === "damaged")
    showNotice("The chunk cache was damaged and was discarded; chunks are fetched again.");
  else showNotice("");
  document.body.dataset.overlay = info.overlay;
  document.body.dataset.cache = info.cache;
}

// Boot from the root disk when the dev server has its manifest, unless asked
// for the initramfs.
const wantDisk = params.get("boot") !== "initramfs";
const hasDisk = wantDisk && (await fetch(MANIFEST_URL, { method: "HEAD" }).catch(() => undefined))?.ok === true;
const fromDisk = wantDisk && hasDisk;
document.body.dataset.boot = fromDisk ? "disk" : "initramfs";
if (wantDisk && !hasDisk) {
  showNotice("No root disk to boot (run scripts/chunk-rootfs.sh): booting the initramfs instead.");
}
// `convertEol`: the early boot log (SBI earlycon) ends lines with a bare
// "\n", which the guest's tty has not yet translated, so without it the
// log staircases across the terminal.
const term = new Terminal({ convertEol: true, cursorBlink: true, fontSize: 14 });
const fit = new FitAddon();
term.loadAddon(fit);
term.open(element("terminal"));
fit.fit();
addEventListener("resize", () => fit.fit());

const vm = new RvpodVm(
  {
    kernel: KERNEL_URL,
    initrd: fromDisk ? undefined : INITRD_URL,
    disk: fromDisk
      ? {
          manifestUrl: MANIFEST_URL,
          machine: params.get("machine") ?? "default",
          fetchTimeoutMs: params.has("fetchtimeout") ? Number(params.get("fetchtimeout")) : undefined,
        }
      : undefined,
    snapshot: fromDisk
      ? {
          descriptorUrl: SNAPSHOT_URL,
          enabled: SNAPSHOT_ENABLED,
          check: ["two-pass", "retain", "skip"].find((c) => c === params.get("snapshotcheck")) as
            | "two-pass"
            | "retain"
            | "skip"
            | undefined,
        }
      : undefined,
    cmdline: fromDisk ? DISK_CMDLINE : undefined,
    // The spec's default for a machine on a disk; the initramfs is unpacked
    // into RAM and needs more.
    ramMiB: Number(params.get("ram") ?? (fromDisk ? 256 : 512)),
    // `worker.js` and the wasm module are looked for beside this bundle
    // (`RvpodVm`'s defaults), so a deployment can put the bundle anywhere.
    withoutWaitAsync: params.get("waitasync") === "off",
    crashForTesting: params.get("crash") === "1",
    stopAfterRestoreForTesting: params.get("stopafterrestore") === "1",
    trapDuringRestoreForTesting: params.get("traprestore") === "1",
    failReseedForTesting: params.get("reseedfail") === "1",
    transport: params.get("transport") === "messages" ? "messages" : "auto",
  },
  {
    onStarted: (bootMs, disk, report) => {
      setState("running");
      element("boot").textContent =
        report?.mode === "restored"
          ? `restored in ${(bootMs / 1000).toFixed(2)} s`
          : `kernel loaded in ${(bootMs / 1000).toFixed(2)} s`;
      describeDisk(disk);
      describeStart(report);
    },
    onAgent: (event) => {
      document.body.dataset.agent = event;
    },
    onWaits: (mode) => {
      document.body.dataset.timedWaits = mode;
    },
    onStats: (stats) => {
      showStats(stats);
      showDisk(stats);
    },
    onReset: () => {
      term.reset();
      // The next machine's prompt is the one that counts.
      promptSeen = false;
      promptTail = "";
      delete document.body.dataset.promptMs;
    },
    onExit: (reason, message) => {
      setState(reason === "error" ? "error" : "stopped");
      term.write(`\r\n\x1b[33mrvpod: ${reason}${message ? `: ${message}` : ""}\x1b[0m\r\n`);
    },
  },
);
vm.attach({
  write: (data, callback) => {
    watchForPrompt(data);
    term.write(data, callback);
  },
  onData: (listener) => term.onData(listener),
});
window.rvpodDemo = { term, vm, probeTimedWaits };

const resetButton = element("reset") as HTMLButtonElement;
resetButton.hidden = !fromDisk;
resetButton.addEventListener("click", () => {
  setState("booting");
  resetButton.disabled = true;
  vm.reset()
    .catch((error: unknown) => {
      setState("error");
      term.write(`\r\n\x1b[31mrvpod: ${String(error)}\x1b[0m\r\n`);
    })
    .finally(() => {
      resetButton.disabled = false;
      term.focus();
    });
});

setState("booting");
vm.start()
  .then(() => {
    element("transport").textContent =
      vm.transport === "rings" ? "shared-memory rings" : "postMessage (not cross-origin isolated)";
    document.body.dataset.transport = vm.transport;
    document.body.dataset.isolated = String(crossOriginIsolated);
    term.focus();
  })
  .catch((error: unknown) => {
    setState("error");
    term.write(`\r\n\x1b[31mrvpod: ${String(error)}\x1b[0m\r\n`);
  });
