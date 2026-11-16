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

import type { ContainerSession } from "./vm.ts";
import type { BootReport, DiskInfo, NetworkState, Stats } from "./protocol.ts";
import { resolveParams } from "./params.ts";
import { probeTimedWaits } from "./ring.ts";
import { coldNote } from "./snapshot.ts";
import { RvpodVm } from "./vm.ts";

declare global {
  interface Window {
    rvpodDemo?: {
      /** The main terminal: the Alpine shell, or the container. */
      term: Terminal;
      /** The serial console's terminal: the same as `term` for the Alpine shell, a second pane for a container. */
      consoleTerm: Terminal;
      vm: RvpodVm;
      session?: ContainerSession;
      probeTimedWaits: typeof probeTimedWaits;
    };
  }
}

/** What the page runs: the Alpine shell, or an image's container. */
type MachineChoice = "alpine" | "python";
const MACHINE_KEY = "rvpod.machine";

/** The remembered choice. Storage can be missing or throw (private windows, blocked site data). */
function rememberedMachine(): MachineChoice | undefined {
  try {
    const value = localStorage.getItem(MACHINE_KEY);
    return value === "python" || value === "alpine" ? value : undefined;
  } catch {
    return undefined;
  }
}

function remember(choice: MachineChoice): void {
  try {
    localStorage.setItem(MACHINE_KEY, choice);
  } catch {
    // Not remembered; the next visit starts with the default.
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

/** The indicator: what the guest's network is doing, in words, and in the DOM for the tests. */
function showNetwork(state: NetworkState, detail?: string): void {
  const words: Record<NetworkState, string> = {
    off: "off",
    connecting: "connecting\u2026",
    up: "on",
    failed: "unreachable, retrying",
    unavailable: "not available here",
  };
  const indicator = element("network");
  indicator.textContent = words[state];
  indicator.dataset.network = state;
  indicator.title = detail ? `${words[state]}: ${detail}` : (indicator.title.split(" \u2014 ")[0] ?? "");
  document.body.dataset.network = state;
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
/**
 * The Python image's disk, chunked (`scripts/build-image-web.sh`), and the
 * snapshot taken with it and its REPL running, beside it.
 */
const IMAGE_MANIFEST_URL = params.get("image") ?? under("images/python/manifest.json", "/image/manifest.json");
const IMAGE_SNAPSHOT_URL = new URL("snapshot/snapshot.json", new URL(IMAGE_MANIFEST_URL, location.href)).href;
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
    if (container) {
      // Python's start-up is most of a minute of emulated work, and the
      // terminal is blank until then: say so, and what to expect.
      element("start").textContent += `. Python takes about ${COLD_PYTHON_NOTE} to start without a snapshot`;
      document.body.dataset.coldContainer = "true";
    }
  }
}

/** How long Python takes from a cold boot, as the page tells a visitor (measured: 2 minutes in CI). */
const COLD_PYTHON_NOTE = "two minutes";

/** The prompt, as the guest prints it, for the time-to-prompt figure. */
const PROMPT = "rvpod# ";
/** The Python REPL's, for a container. */
const REPL_PROMPT = ">>> ";
let promptSeen = false;
let promptTail = "";
/** Watches guest output for the first prompt and records when it appeared. */
function watchForPrompt(bytes: Uint8Array, prompt: string): void {
  if (promptSeen) return;
  promptTail = (promptTail + new TextDecoder("latin1").decode(bytes)).slice(-4096);
  if (!promptTail.includes(prompt)) return;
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
const hasImage =
  fromDisk && (await fetch(IMAGE_MANIFEST_URL, { method: "HEAD" }).catch(() => undefined))?.ok === true;
const requested = params.get("machine");
const choice: MachineChoice =
  hasImage && ((requested ?? rememberedMachine()) === "python") ? "python" : "alpine";
const container = choice === "python";
document.body.dataset.boot = fromDisk ? "disk" : "initramfs";
document.body.dataset.machine = choice;
const machineSelect = element("machine") as HTMLSelectElement;
machineSelect.value = choice;
(machineSelect.querySelector('option[value="python"]') as HTMLOptionElement).disabled = !hasImage;
machineSelect.addEventListener("change", () => {
  remember(machineSelect.value === "python" ? "python" : "alpine");
  // A different machine is a different set of disks: start the page over.
  location.reload();
});
if (wantDisk && !hasDisk) {
  showNotice("No root disk to boot (run scripts/chunk-rootfs.sh): booting the initramfs instead.");
}
// `convertEol`: the early boot log (SBI earlycon) ends lines with a bare
// "\n", which the guest's tty has not yet translated, so without it the
// log staircases across the terminal.
const makeTerminal = (host: HTMLElement) => {
  const terminal = new Terminal({ convertEol: true, cursorBlink: true, fontSize: 14 });
  const fitting = new FitAddon();
  terminal.loadAddon(fitting);
  terminal.open(host);
  fitting.fit();
  addEventListener("resize", () => fitting.fit());
  return { terminal, fitting };
};
// In the Alpine shell's page the serial console is the one terminal. With a
// container it is a second pane, behind a toggle, and the main terminal is the
// container's, which the agent's pty session carries.
const { terminal: term, fitting: fit } = makeTerminal(element("terminal"));
const consolePane = element("console-pane");
const consoleToggle = element("console-toggle") as HTMLButtonElement;
consoleToggle.hidden = !container;
const secondary = container ? makeTerminal(element("console")) : undefined;
const consoleTerm = secondary?.terminal ?? term;
const showConsole = (shown: boolean) => {
  consolePane.hidden = !shown;
  consoleToggle.setAttribute("aria-pressed", String(shown));
  document.body.dataset.consoleShown = String(shown);
  if (shown) {
    secondary?.fitting.fit();
    consoleTerm.focus();
  } else term.focus();
};
showConsole(false);
consoleToggle.addEventListener("click", () => showConsole(Boolean(consolePane.hidden)));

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
    images: hasImage
      ? { python: { manifestUrl: IMAGE_MANIFEST_URL, name: "python", snapshot: { descriptorUrl: IMAGE_SNAPSHOT_URL } } }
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
    // On by default. `?network=off` turns it off. `?netallow=name:port,...` (a
    // development page only: see params.ts) adds names to the guest's allow-list,
    // for the tests' own server.
    network:
      params.get("network") === "off"
        ? false
        : {
            extraRules: (params.get("netallow") ?? "")
              .split(",")
              .filter((rule) => /^[a-z0-9.-]+:\d+$/.test(rule))
              .map((rule) => rule.replace(":", " "))
              .join("\n"),
          },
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
    onNetwork: showNetwork,
    onWaits: (mode) => {
      document.body.dataset.timedWaits = mode;
    },
    onStats: (stats) => {
      showStats(stats);
      showDisk(stats);
    },
    onReset: () => {
      term.reset();
      consoleTerm.reset();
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
    if (!container) watchForPrompt(data, PROMPT);
    consoleTerm.write(data, callback);
  },
  onData: (listener) => consoleTerm.onData(listener),
});
const demo: NonNullable<Window["rvpodDemo"]> = { term, consoleTerm, vm, probeTimedWaits };
window.rvpodDemo = demo;

const againButton = element("again") as HTMLButtonElement;

/** Draws the container's terminal; the REPL's prompt is what time-to-prompt measures. */
function terminalFor(session: ContainerSession) {
  return {
    write: (data: Uint8Array, callback?: () => void) => {
      watchForPrompt(data, REPL_PROMPT);
      term.write(data, callback);
    },
    onData: (listener: (data: string) => void) => term.onData(listener),
    session,
  };
}

/** Runs the image's container, with the terminal's own size, and connects its terminal. */
async function runPython(): Promise<void> {
  againButton.hidden = true;
  delete document.body.dataset.container;
  const session = await vm.runContainer({ image: "python", rows: term.rows, cols: term.cols });
  demo.session = session;
  session.attach(terminalFor(session));
  document.body.dataset.container = "starting";
  session.started.then(
    () => {
      document.body.dataset.container = "running";
    },
    (error: unknown) => {
      document.body.dataset.container = "failed";
      term.write(`\r\n\x1b[31mrvpod: ${String(error)}\x1b[0m\r\n`);
    },
  );
  session.onExit((status) => {
    document.body.dataset.container = "exited";
    document.body.dataset.containerStatus = String(status);
    term.write(`\r\n\x1b[33mrvpod: the container exited (status ${status})\x1b[0m\r\n`);
    againButton.hidden = false;
  });
}
// The terminal's size is the container's: the program is told when it changes.
term.onResize(({ rows, cols }) => demo.session?.resize(rows, cols));
againButton.addEventListener("click", () => {
  promptSeen = false;
  promptTail = "";
  term.reset();
  runPython().catch((error: unknown) => term.write(`\r\n\x1b[31mrvpod: ${String(error)}\x1b[0m\r\n`));
});

const resetButton = element("reset") as HTMLButtonElement;
resetButton.hidden = !fromDisk;
resetButton.addEventListener("click", () => {
  setState("booting");
  resetButton.disabled = true;
  vm.reset()
    .then(() => (container ? runPython() : undefined))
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
// `?run=manual` (a development page only: see params.ts) leaves the machine
// unstarted, for a script to call `vm.runContainer` itself as the first thing
// that is asked of a restored machine (tests/container.spec.ts).
const manualRun = container && params.get("run") === "manual";
(manualRun ? Promise.resolve() : container ? runPython() : vm.start())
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
