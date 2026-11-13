/**
 * The demo page: an xterm.js terminal on a booted initramfs.
 *
 * It also exposes `window.rvpodDemo` (the terminal and the machine) and keeps
 * the status line in the DOM, so the Playwright tests can read both.
 */

import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";

import type { Stats } from "./protocol.ts";
import { RvpodVm } from "./vm.ts";

declare global {
  interface Window {
    rvpodDemo?: { term: Terminal; vm: RvpodVm };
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
}

const params = new URLSearchParams(location.search);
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
    initrd: "/assets/initramfs.cpio",
    ramMiB: Number(params.get("ram") ?? 512),
    workerUrl: "/dist/worker.js",
    wasmUrl: "/dist/rvpod_web_bg.wasm",
    withoutWaitAsync: params.get("waitasync") === "off",
    crashForTesting: params.get("crash") === "1",
    transport: params.get("transport") === "messages" ? "messages" : "auto",
  },
  {
    onStarted: (bootMs) => {
      setState("running");
      element("boot").textContent = `kernel loaded in ${(bootMs / 1000).toFixed(2)} s`;
    },
    onStats: showStats,
    onExit: (reason, message) => {
      setState(reason === "error" ? "error" : "stopped");
      term.write(`\r\n\x1b[33mrvpod: ${reason}${message ? `: ${message}` : ""}\x1b[0m\r\n`);
    },
  },
);
vm.attach(term);
window.rvpodDemo = { term, vm };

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
