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

import type { DiskInfo, Stats } from "./protocol.ts";
import { probeTimedWaits } from "./ring.ts";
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

/** The manifest `scripts/chunk-rootfs.sh` makes and the dev server serves. */
const MANIFEST_URL = "/disk/manifest.json";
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

const params = new URLSearchParams(location.search);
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
    kernel: "/assets/Image",
    initrd: fromDisk ? undefined : "/assets/initramfs.cpio",
    disk: fromDisk
      ? {
          manifestUrl: MANIFEST_URL,
          machine: params.get("machine") ?? "default",
          fetchTimeoutMs: params.has("fetchtimeout") ? Number(params.get("fetchtimeout")) : undefined,
        }
      : undefined,
    cmdline: fromDisk ? DISK_CMDLINE : undefined,
    // The spec's default for a machine on a disk; the initramfs is unpacked
    // into RAM and needs more.
    ramMiB: Number(params.get("ram") ?? (fromDisk ? 256 : 512)),
    workerUrl: "/dist/worker.js",
    wasmUrl: "/dist/rvpod_web_bg.wasm",
    withoutWaitAsync: params.get("waitasync") === "off",
    crashForTesting: params.get("crash") === "1",
    transport: params.get("transport") === "messages" ? "messages" : "auto",
  },
  {
    onStarted: (bootMs, disk) => {
      setState("running");
      element("boot").textContent = `kernel loaded in ${(bootMs / 1000).toFixed(2)} s`;
      describeDisk(disk);
    },
    onWaits: (mode) => {
      document.body.dataset.timedWaits = mode;
    },
    onStats: (stats) => {
      showStats(stats);
      showDisk(stats);
    },
    onReset: () => term.reset(),
    onExit: (reason, message) => {
      setState(reason === "error" ? "error" : "stopped");
      term.write(`\r\n\x1b[33mrvpod: ${reason}${message ? `: ${message}` : ""}\x1b[0m\r\n`);
    },
  },
);
vm.attach(term);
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
