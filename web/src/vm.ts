/**
 * The page's side of rvpod: start a machine in a worker and connect a
 * terminal to its console.
 *
 * ```ts
 * const vm = new RvpodVm({ kernel: "/assets/Image", initrd: "/assets/initramfs.cpio" });
 * vm.attach(terminal);          // an xterm.js Terminal, or anything TerminalLike
 * await vm.start();
 * ```
 *
 * The main thread only moves bytes and draws; the machine lives in the
 * worker (`worker.ts`).
 *
 * Known limitation: where `Atomics.waitAsync` is missing (older Firefox), the page
 * drains the output ring on a 10 ms `setInterval`. Browsers throttle timers
 * in background tabs to about once a second, so a chatty guest can fill the
 * 256 KiB ring there, and the worker then pauses it until the tab is visible
 * again. A guest that is quiet in the background is unaffected.
 */

import type {
  BootReport,
  ContainerRequest,
  DiskInfo,
  ExitReason,
  NetworkState,
  RamCheck,
  FromWorker,
  StartMessage,
  Stats,
  TimedWaits,
  ToWorker,
} from "./protocol.ts";
import { hasWaitAsync, INPUT_RING_BYTES, OUTPUT_RING_BYTES, Ring } from "./ring.ts";

/**
 * The part of an xterm.js `Terminal` that rvpod uses.
 *
 * Embedders should create the terminal with `convertEol: true`: the guest's
 * early boot log (SBI earlycon) ends lines with a bare `\n`, before the
 * guest's tty driver translates them, and without it the log staircases
 * across the terminal.
 */
export interface TerminalLike {
  /**
   * Writes guest output. `callback` must be called once the terminal has
   * taken the data (xterm.js does): it is how the page paces a guest that
   * writes faster than the terminal can draw, when there are no rings.
   */
  write(data: Uint8Array, callback?: () => void): void;
  onData(listener: (data: string) => void): { dispose(): void };
}

/** How console bytes travel between the page and the worker. */
export type Transport = "rings" | "messages";

export interface VmOptions {
  /**
   * The kernel `Image`: a URL, or the bytes. A URL is fetched by the worker,
   * and only if the machine has to boot: a restored one does not need it.
   */
  kernel: string | ArrayBuffer;
  /** The initramfs: a URL, or the bytes. */
  initrd?: string | ArrayBuffer;
  /**
   * The root disk: a chunked base image (made by `rvpod chunk-image`) whose
   * chunks are fetched on first read, verified and cached in OPFS, with the
   * guest's writes kept in an overlay there. Boot it with
   * `root=/dev/vda` in `cmdline`.
   */
  disk?: {
    /** The manifest's URL; the chunks are in `chunks/` beside it. */
    manifestUrl: string;
    /** Which machine's overlay to use. Defaults to `"default"`. */
    machine?: string;
    /** The disk's name, for its file names. Defaults to `"rootfs"`. */
    name?: string;
    /** For tests: how long a chunk fetch may take before it is retried. */
    fetchTimeoutMs?: number;
  };
  /**
   * A snapshot to restore instead of booting, if it fits the machine and the
   * disk's overlay is pristine (see the README). Needs `disk`. Whatever is
   * wrong, the machine cold boots and says why (`onStarted`'s report).
   */
  snapshot?: {
    /** The URL of the descriptor `rvpod snapshot --json` writes beside the snapshot. */
    descriptorUrl: string;
    /** `false` always cold boots (the page's `?snapshot=off`). Defaults to `true`. */
    enabled?: boolean;
    /** How RAM's frames are checked first. Defaults to what the README's measurements chose. */
    check?: RamCheck;
    /** For `"retain"`: the budget in MiB. */
    retainMiB?: number;
  };
  /**
   * Images the machine can run a container from, by name (see
   * [`RvpodVm.runContainer`]). Each is a disk made by `rvpod image build` and
   * cut into chunks; the machine that runs one has it as a read-only second
   * disk. Needs `disk`.
   */
  images?: Record<string, ImageOptions>;
  /**
   * The guest's network, through the relay on this site (the Worker's
   * `/relay`, see "Networking" in the README). On by default: `false` turns it
   * off, and the guest then has an interface that nothing answers on (its
   * lookups fail at once). The other fields are for embedders and tests.
   */
  network?:
    | false
    | {
        /** Where to `POST` for a token. Defaults to `/relay/token` on this origin. */
        tokenUrl?: string | URL;
        /** The relay's WebSocket. Defaults to `/relay` on this origin (`wss:` on `https:`). */
        relayUrl?: string | URL;
        /** For tests: more allow-list rules, one `name port` per line, for the guest's stack. */
        extraRules?: string;
      };
  /** Kernel command line. */
  cmdline?: string;
  /** Guest RAM in MiB. The Alpine initramfs is unpacked into RAM, so it needs room. */
  ramMiB?: number;
  /** URL of the worker script. */
  workerUrl?: string | URL;
  /** URL of the wasm module. */
  wasmUrl?: string | URL;
  /**
   * `"auto"` uses shared-memory rings when the page is cross-origin isolated
   * and messages otherwise. `"messages"` forces the fallback.
   */
  transport?: "auto" | Transport;
  /**
   * For tests: make the page and the worker behave as if `Atomics.waitAsync`
   * did not exist, as in older Firefox.
   */
  withoutWaitAsync?: boolean;
  /** For tests: panic the machine after a few slices, to check the crash is reported. */
  crashForTesting?: boolean;
  /** For tests: stop straight after a restore has imported the overlay (see `StartMessage`). */
  stopAfterRestoreForTesting?: boolean;
  /** For tests: trap in the wasm after the restore call. */
  trapDuringRestoreForTesting?: boolean;
  /** For tests: let the guest write to its disk while it is reseeded, then fail the reseed. */
  failReseedForTesting?: boolean;
}

/** An image the machine can run a container from. */
export interface ImageOptions {
  /** The disk's manifest URL; the chunks are in `chunks/` beside it. */
  manifestUrl: string;
  /** The disk's name, for its cache's file names. Defaults to the image's name in `images`. */
  name?: string;
  /**
   * The snapshot taken with this image's disk attached (and, usually, its
   * container running): its descriptor's URL. It replaces `VmOptions.snapshot`'s
   * for a machine that has the image, since a snapshot is of one layout.
   */
  snapshot?: { descriptorUrl: string };
  /** For tests: how long a chunk fetch may take before it is retried. */
  fetchTimeoutMs?: number;
}

/** What to run: `docker run [--entrypoint] [-e] IMAGE [ARG...]`. */
export interface RunContainerOptions {
  /** A name in `VmOptions.images`. */
  image: string;
  /** Arguments: they replace the image's Cmd (or, with `entrypoint`, its whole command). */
  args?: string[];
  /** `args` is the whole command, replacing the image's Entrypoint too. */
  entrypoint?: boolean;
  /** Environment variables to add, or to replace the image's of the same name. */
  env?: Record<string, string>;
  /** The terminal's size, in characters. Defaults to 24 by 80; see [`ContainerSession.resize`]. */
  rows?: number;
  cols?: number;
}

/**
 * A running container's terminal.
 *
 * Output is held in the guest until it is taken: with a terminal attached the
 * guest is told it was taken when the terminal has written it, and with
 * `onData` listeners when they have returned, so a program that prints
 * faster than the page can draw waits (the protocol's 64 KiB window). Before
 * anything listens, the output waits too.
 */
export interface ContainerSession {
  /** Types into the container's terminal. A string is UTF-8 encoded. */
  write(data: string | Uint8Array): void;
  /** Sets the terminal's size; the program is signalled (`SIGWINCH`). */
  resize(rows: number, cols: number): void;
  /** Output, as it arrives. */
  onData(listener: (data: Uint8Array) => void): { dispose(): void };
  /** The program has ended, with its exit status. */
  onExit(listener: (status: number) => void): { dispose(): void };
  /** Connects an xterm.js `Terminal`: its keystrokes are written and the output drawn. */
  attach(terminal: TerminalLike): void;
  /** Kills the container (`SIGKILL`). */
  kill(): void;
  /** Resolves when the container is running; rejects if it could not be run. */
  readonly started: Promise<void>;
  /** Resolves with the exit status; rejects if the container could not be run or the machine stopped. */
  readonly exited: Promise<number>;
}

export interface VmEvents {
  /**
   * The machine is running: booted from its kernel, or restored from a
   * snapshot and reseeded. `boot` says which, why not if not, and what it cost.
   */
  onStarted?: (bootMs: number, disk?: DiskInfo, boot?: BootReport) => void;
  /** A cold-booted guest's agent has said `Ready`, which proves the channel to it works. */
  onAgent?: (event: "ready") => void;
  /** The guest's network changed state: `up` once the relay has said hello. `detail` says why not. */
  onNetwork?: (state: NetworkState, detail?: string) => void;
  onStats?: (stats: Stats) => void;
  /** The worker's start-up probe of `Atomics.waitAsync` timeouts has finished. */
  onWaits?: (mode: TimedWaits) => void;
  onExit?: (reason: ExitReason, message?: string) => void;
  /** `reset()` has stopped the machine and is about to delete the overlay and start again. */
  onReset?: () => void;
}

export const DEFAULT_CMDLINE = "console=ttyS0 earlycon=sbi";

/** What the worker is given for a URL: absolute, since the worker's own base is its script's. */
function absolute(url: string): string {
  return new URL(url, location.href).href;
}

/** The page's end of a container's session. */
class Session implements ContainerSession {
  private readonly encoder = new TextEncoder();
  private readonly dataListeners = new Set<(data: Uint8Array) => void>();
  private readonly exitListeners = new Set<(status: number) => void>();
  private terminal?: TerminalLike;
  private subscription?: { dispose(): void };
  /** Output that arrived before anything took it, unacknowledged. */
  private backlog: Uint8Array[] = [];
  private status?: number;
  readonly started: Promise<void>;
  readonly exited: Promise<number>;
  private resolveStarted!: () => void;
  private rejectStarted!: (error: Error) => void;
  private resolveExited!: (status: number) => void;
  private rejectExited!: (error: Error) => void;
  private settled = false;

  constructor(
    private readonly vm: RvpodVm,
    private readonly post: (message: ToWorker) => void,
    private readonly requested: ContainerRequest,
  ) {
    this.started = new Promise((resolve, reject) => {
      this.resolveStarted = resolve;
      this.rejectStarted = reject;
    });
    this.exited = new Promise((resolve, reject) => {
      this.resolveExited = resolve;
      this.rejectExited = reject;
    });
    // A session nobody awaits must not report an unhandled rejection.
    this.started.catch(() => undefined);
    this.exited.catch(() => undefined);
  }

  /** What the container was asked to be. */
  get request(): ContainerRequest {
    return this.requested;
  }

  write(data: string | Uint8Array): void {
    if (this.settled) return;
    const bytes = typeof data === "string" ? this.encoder.encode(data) : data.slice();
    this.post({ type: "session-input", data: bytes });
  }

  resize(rows: number, cols: number): void {
    if (this.settled) return;
    this.post({ type: "session-resize", rows, cols });
  }

  kill(): void {
    if (!this.settled) this.post({ type: "session-kill" });
  }

  onData(listener: (data: Uint8Array) => void): { dispose(): void } {
    this.dataListeners.add(listener);
    this.drain();
    return { dispose: () => this.dataListeners.delete(listener) };
  }

  onExit(listener: (status: number) => void): { dispose(): void } {
    this.exitListeners.add(listener);
    if (this.status !== undefined) listener(this.status);
    return { dispose: () => this.exitListeners.delete(listener) };
  }

  attach(terminal: TerminalLike): void {
    this.subscription?.dispose();
    this.terminal = terminal;
    this.subscription = terminal.onData((text) => this.write(text));
    this.drain();
  }

  /** The worker's output: shown if something is listening, held (unacknowledged) if not. */
  deliver(data: Uint8Array): void {
    this.backlog.push(data);
    this.drain();
  }

  private drain(): void {
    if (!this.terminal && this.dataListeners.size === 0) return;
    for (const data of this.backlog.splice(0)) {
      const bytes = data.length;
      const ack = () => this.post({ type: "session-ack", bytes });
      if (this.terminal) this.terminal.write(data, ack);
      if (this.dataListeners.size > 0) {
        for (const listener of this.dataListeners) listener(data);
        if (!this.terminal) ack();
      }
    }
  }

  /** No more output or exit is to come. */
  get isFinished(): boolean {
    return this.settled;
  }

  started_(): void {
    this.resolveStarted();
  }

  ended(status: number): void {
    if (this.settled) return;
    this.settled = true;
    this.status = status;
    this.resolveStarted();
    this.resolveExited(status);
    for (const listener of this.exitListeners) listener(status);
  }

  failed(message: string): void {
    if (this.settled) return;
    this.settled = true;
    const error = new Error(message);
    this.rejectStarted(error);
    this.rejectExited(error);
  }
}

export class RvpodVm {
  private worker?: Worker;
  private inputRing?: Ring;
  private outputRing?: Ring;
  private terminal?: TerminalLike;
  private subscription?: { dispose(): void };
  private reader?: ReturnType<typeof setInterval>;
  private readonly encoder = new TextEncoder();
  /** Keystrokes the input ring had no room for yet. */
  private backlog: Uint8Array = new Uint8Array(0);
  private retry?: ReturnType<typeof setTimeout>;
  private exited?: (reason: ExitReason) => void;
  /** Set from the first moment of `start()`, before any `await`, so a second call is refused. */
  private starting = false;
  /** Set if `stop()` came while `start()` was still fetching. */
  private cancelled = false;
  /** Concurrent `stop()` calls share this. */
  private stopping?: Promise<void>;
  /** The next start deletes the machine's overlay first. */
  private resetNext = false;
  /** The worker has begun restoring and has not yet started the guest. */
  private restoring = false;
  /** The machine has started. */
  private started = false;
  /** A worker that died while restoring has been replaced once already. */
  private retriedCold?: string;
  /** The image the machine was started with, and the container run in it. */
  private imageName?: string;
  private session?: Session;
  private readonly onHide = () => {
    if (document.visibilityState === "hidden") this.post({ type: "flush" });
  };
  /** The transport in use, once started. */
  transport?: Transport;
  /** How the worker sleeps to timers, once its probe has finished (rings only). */
  timedWaits?: TimedWaits;
  /** The guest's network, as last reported (`off` until the worker says). */
  networkState: NetworkState = "off";
  private probe?: Promise<TimedWaits>;

  constructor(
    private readonly options: VmOptions,
    private readonly events: VmEvents = {},
  ) {}

  /** Connects a terminal: guest output is written to it, and its keystrokes go to the guest. */
  attach(terminal: TerminalLike): void {
    this.subscription?.dispose();
    this.terminal = terminal;
    this.subscription = terminal.onData((text) => this.send(this.encoder.encode(text)));
  }

  /**
   * Fetches the boot assets, starts the worker and boots the guest. With
   * `image` (a name in `VmOptions.images`), the image's disk is attached as the
   * second disk; [`RvpodVm.runContainer`] does this for you.
   */
  async start(options: { image?: string } = {}): Promise<void> {
    if (this.starting || this.worker) throw new Error("the machine is already started");
    if (options.image !== undefined && !this.options.images?.[options.image]) {
      throw new Error(`no image called "${options.image}" in the machine's options`);
    }
    this.imageName = options.image;
    this.starting = true;
    this.cancelled = false;
    this.restoring = false;
    this.started = false;
    this.retriedCold = undefined;
    try {
      await this.launch();
    } catch (error) {
      this.starting = false;
      throw error;
    }
  }

  /**
   * Runs a container from one of the machine's `images`, as
   * `docker run [--entrypoint] [-e] IMAGE [ARG...]` would, and returns its
   * terminal. If the machine has not been started it is started with the
   * image's disk (restoring the image's snapshot if there is one, which can
   * have the container running already); if it was started with the same
   * image, the container starts in the running guest. One container runs at a
   * time.
   *
   * @example
   * ```ts
   * const python = await vm.runContainer({ image: "python" });
   * python.attach(terminal);          // or onData / write for your own
   * python.onExit((status) => console.log("exited", status));
   * ```
   */
  async runContainer(options: RunContainerOptions): Promise<ContainerSession> {
    if (!this.options.images?.[options.image]) {
      throw new Error(`no image called "${options.image}" in the machine's options`);
    }
    if (this.session && !this.session.isFinished) throw new Error("a container is already running");
    if (this.worker && this.imageName !== options.image) {
      throw new Error(
        this.imageName === undefined
          ? "the machine was started without an image: stop() it, then runContainer starts it with one"
          : `the machine was started with the image "${this.imageName}": stop() it first`,
      );
    }
    // Refused here, before anything is started, with the reason: the guest
    // would otherwise split an argument at a NUL (they travel joined by it),
    // fail an `entrypoint` with nothing to run as "could not prepare the
    // image", or truncate a size to 16 bits.
    const args = options.args;
    if (args?.some((arg) => typeof arg !== "string" || arg.includes("\0"))) {
      throw new Error("an argument must be a string with no NUL character");
    }
    if (options.entrypoint && (args?.length ?? 0) === 0) {
      throw new Error("entrypoint needs args: the command to run in place of the image's own");
    }
    for (const [name, value] of [["rows", options.rows], ["cols", options.cols]] as const) {
      if (value !== undefined && (!Number.isInteger(value) || value < 1 || value > 65535)) {
        throw new Error(`${name} must be a whole number from 1 to 65535, not ${String(value)}`);
      }
    }
    const env = Object.entries(options.env ?? {}).map(([name, value]) => {
      if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(name) || /[\r\n\0]/.test(value)) {
        throw new Error(`the environment variable ${JSON.stringify(name)} cannot be set`);
      }
      return `${name}=${value}`;
    });
    const request: ContainerRequest = {
      args: options.args,
      entrypoint: options.entrypoint,
      env: env.length > 0 ? env : undefined,
      rows: options.rows ?? 24,
      cols: options.cols ?? 80,
    };
    const session = new Session(this, (message) => this.post(message), request);
    this.session = session;
    if (this.worker) {
      this.post({ type: "container", ...request });
    } else {
      try {
        await this.start({ image: options.image });
      } catch (error) {
        this.session = undefined;
        throw error;
      }
    }
    return session;
  }

  private async launch(): Promise<void> {
    const { options } = this;
    const image = this.imageName === undefined ? undefined : options.images?.[this.imageName];
    const wanted = options.transport ?? "auto";
    const isolated = typeof crossOriginIsolated !== "undefined" && crossOriginIsolated;
    if (wanted === "rings" || (wanted === "auto" && isolated)) {
      if (!isolated || typeof SharedArrayBuffer === "undefined") {
        throw new Error("shared-memory rings need a cross-origin isolated page");
      }
      this.transport = "rings";
    } else {
      this.transport = "messages";
      if (wanted === "auto") {
        console.warn(
          "rvpod: this page is not cross-origin isolated (it needs Cross-Origin-Opener-Policy: " +
            "same-origin and Cross-Origin-Embedder-Policy: require-corp); the console falls " +
            "back to postMessage, which is slower",
        );
      }
    }

    if (options.withoutWaitAsync) Reflect.deleteProperty(Atomics, "waitAsync");

    // The worker fetches what it needs (the kernel only if it has to boot), so
    // that fetching, compiling the module and opening the disk go together.
    const kernel = typeof options.kernel === "string" ? absolute(options.kernel) : options.kernel;
    const initrd =
      typeof options.initrd === "string" ? absolute(options.initrd) : options.initrd;

    if (this.cancelled) {
      this.starting = false;
      return;
    }
    const worker = new Worker(options.workerUrl ?? new URL("worker.js", import.meta.url), {
      type: "module",
      name: "rvpod",
    });
    this.worker = worker;
    worker.onmessage = (event: MessageEvent<FromWorker>) => this.handle(event.data);
    worker.onerror = (event) => {
      if (this.retryWithoutSnapshot(`the worker failed: ${event.message}`)) return;
      this.finish("error", `the worker failed: ${event.message}`);
    };

    let rings: { input: SharedArrayBuffer; output: SharedArrayBuffer } | undefined;
    if (this.transport === "rings") {
      this.inputRing = Ring.create(INPUT_RING_BYTES);
      this.outputRing = Ring.create(OUTPUT_RING_BYTES);
      rings = { input: this.inputRing.buffer, output: this.outputRing.buffer };
      this.startReading();
    }

    const transfer: Transferable[] = [];
    if (typeof kernel !== "string") transfer.push(kernel);
    if (initrd && typeof initrd !== "string") transfer.push(initrd);
    let disk: StartMessage["disk"];
    if (options.disk) {
      disk = {
        manifestUrl: absolute(options.disk.manifestUrl),
        chunkBaseUrl: new URL("chunks/", new URL(options.disk.manifestUrl, location.href)).href,
        machine: options.disk.machine ?? "default",
        name: options.disk.name ?? "rootfs",
        reset: this.resetNext,
        fetchTimeoutMs: options.disk.fetchTimeoutMs,
      };
    }
    this.resetNext = false;
    let imageDisk: StartMessage["image"];
    if (disk && image && this.imageName !== undefined) {
      imageDisk = {
        manifestUrl: absolute(image.manifestUrl),
        chunkBaseUrl: new URL("chunks/", new URL(image.manifestUrl, location.href)).href,
        name: image.name ?? this.imageName,
        fetchTimeoutMs: image.fetchTimeoutMs,
      };
    }
    // A machine with an image disk restores the snapshot made with it, or none.
    const snapshotOptions = image ? image.snapshot && { ...options.snapshot, ...image.snapshot } : options.snapshot;
    if (rings) this.watchProbe(worker, options);
    // The tab may be closed once it is hidden: ask the worker to make the
    // disk durable. Best effort; the guest's own flushes are what count.
    document.addEventListener("visibilitychange", this.onHide);
    addEventListener("pagehide", this.onHide);
    this.post(
      {
        type: "start",
        kernel,
        initrd,
        disk,
        image: imageDisk,
        container: this.session?.request,
        snapshot:
          disk && snapshotOptions
            ? {
                enabled: options.snapshot?.enabled !== false,
                descriptorUrl: absolute(snapshotOptions.descriptorUrl),
                check: options.snapshot?.check,
                retainMiB: options.snapshot?.retainMiB,
                group: this.imageName,
                failedBefore: this.retriedCold,
              }
            : undefined,
        network: networkSpec(options.network),
        cmdline: options.cmdline ?? DEFAULT_CMDLINE,
        ramMiB: options.ramMiB ?? 512,
        wasmUrl: String(options.wasmUrl ?? new URL("rvpod_web_bg.wasm", import.meta.url)),
        rings,
        withoutWaitAsync: options.withoutWaitAsync,
        crashForTesting: options.crashForTesting,
        // The test hooks are for the first worker; its replacement is the
        // real thing.
        stopAfterRestoreForTesting: this.retriedCold ? undefined : options.stopAfterRestoreForTesting,
        trapDuringRestoreForTesting: this.retriedCold ? undefined : options.trapDuringRestoreForTesting,
        failReseedForTesting: this.retriedCold ? undefined : options.failReseedForTesting,
      },
      transfer,
    );
  }

  /**
   * Runs the `Atomics.waitAsync` probe in a worker of its own (once per page)
   * and gives the machine's worker the verdict when it arrives. Until then the
   * machine sleeps without timed waits, so a slow probe costs nothing.
   */
  private watchProbe(worker: Worker, options: VmOptions): void {
    this.probe ??= new Promise<TimedWaits>((resolve) => {
      const probe = new Worker(options.workerUrl ?? new URL("worker.js", import.meta.url), {
        type: "module",
        name: "rvpod-probe",
      });
      const done = (mode: TimedWaits) => {
        probe.terminate();
        resolve(mode);
      };
      probe.onmessage = (event: MessageEvent<FromWorker>) => {
        if (event.data.type === "waits") done(event.data.mode);
      };
      probe.onerror = () => done("fallback");
      probe.postMessage({ type: "probe", withoutWaitAsync: options.withoutWaitAsync } satisfies ToWorker);
    });
    void this.probe.then((mode) => {
      this.timedWaits = mode;
      if (this.worker === worker) worker.postMessage({ type: "probed", ok: mode === "waitasync" } satisfies ToWorker);
      this.events.onWaits?.(mode);
    });
  }

  /**
   * Stops the machine, deletes its overlay (what the guest has written to
   * its disk) and starts it again from the clean base image. The chunk cache
   * is kept: it holds the base image, not the guest's changes.
   */
  async reset(): Promise<void> {
    const image = this.imageName;
    await this.stop();
    this.events.onReset?.();
    this.resetNext = true;
    await this.start({ image });
  }

  /** Asks the machine to stop and resolves when the worker has exited. */
  stop(): Promise<void> {
    if (this.starting && !this.worker) this.cancelled = true;
    if (!this.worker) return Promise.resolve();
    this.stopping ??= this.doStop();
    return this.stopping;
  }

  private async doStop(): Promise<void> {
    const stopped = new Promise<void>((resolve) => {
      this.exited = () => resolve();
    });
    this.post({ type: "stop" });
    // A worker stuck in a long slice cannot hear `stop`; do not wait for ever.
    await Promise.race([stopped, new Promise((resolve) => setTimeout(resolve, 3000))]);
    this.teardown();
  }

  private post(message: ToWorker, transfer: Transferable[] = []): void {
    this.worker?.postMessage(message, transfer);
  }

  /** Sends keystrokes to the guest. */
  send(bytes: Uint8Array): void {
    if (!this.worker) return;
    if (!this.inputRing) {
      this.post({ type: "input", data: bytes }, [bytes.buffer]);
      return;
    }
    this.backlog = concat(this.backlog, bytes);
    this.flushInput();
  }

  private flushInput(): void {
    const ring = this.inputRing;
    if (!ring || this.backlog.length === 0) return;
    const written = ring.write(this.backlog);
    this.backlog = this.backlog.subarray(written);
    // A worker that sleeps without `waitAsync` has raised the flag: wake it.
    if (written > 0 && ring.isSleeping()) this.post({ type: "wake" });
    if (this.backlog.length > 0 && this.retry === undefined) {
      // The ring is full (a big paste). Try again shortly.
      this.retry = setTimeout(() => {
        this.retry = undefined;
        this.flushInput();
      }, 5);
    }
  }

  /** Moves guest output from the output ring to the terminal. */
  private startReading(): void {
    const ring = this.outputRing;
    if (!ring) return;
    const drain = () => {
      const bytes = ring.read();
      if (bytes.length > 0) this.terminal?.write(bytes);
    };
    if (hasWaitAsync()) {
      // Park on the ring (without blocking the page) and drain when woken.
      const loop = () => {
        drain();
        const waiting = ring.waitForData(Infinity);
        if (waiting && this.outputRing === ring) void waiting.then(loop);
      };
      loop();
    } else {
      this.reader = setInterval(drain, 10);
    }
  }

  private handle(message: FromWorker): void {
    switch (message.type) {
      case "stage":
        this.restoring = true;
        break;
      case "started":
        this.started = true;
        this.restoring = false;
        this.events.onStarted?.(message.bootMs, message.disk, message.boot);
        break;
      case "agent":
        this.events.onAgent?.(message.event);
        break;
      case "network":
        this.networkState = message.state;
        this.events.onNetwork?.(message.state, message.detail);
        break;
      case "session-output":
        this.session?.deliver(message.data);
        break;
      case "session-started":
        this.session?.started_();
        break;
      case "session-exit":
        this.session?.ended(message.status);
        break;
      case "session-failed":
        this.session?.failed(message.message);
        break;
      case "stats":
        this.events.onStats?.(message.stats);
        break;
      case "output": {
        const bytes = message.data.length;
        const ack = () => this.post({ type: "ack", bytes });
        if (this.terminal) this.terminal.write(message.data, ack);
        else ack();
        break;
      }
      case "exit":
        if (message.restoreTrap && this.retryWithoutSnapshot(message.message ?? "the worker stopped")) break;
        if (message.stats) this.events.onStats?.(message.stats);
        this.finish(message.reason, message.message);
        break;
    }
  }

  /**
   * A worker that dies while restoring (a trap in the wasm, say) is not a
   * failed start: the snapshot is the optimisation, and the machine can still
   * cold boot. Starts one fresh worker that does not try the snapshot and says
   * why. Returns whether it did; only once, so a second failure is reported.
   */
  private retryWithoutSnapshot(why: string): boolean {
    if (!this.restoring || this.started || this.retriedCold || this.stopping) return false;
    this.retriedCold = `the machine failed while restoring the snapshot (${why})`;
    this.teardown();
    this.starting = true;
    this.restoring = false;
    void this.launch().catch((error: unknown) => {
      this.starting = false;
      this.finish("error", `could not start: ${String(error)}`);
    });
    return true;
  }

  private finish(reason: ExitReason, message?: string): void {
    // The machine is gone, and the container with it.
    this.session?.failed(`the machine stopped${message ? `: ${message}` : ""}`);
    // Take whatever the guest wrote last before reporting the exit.
    const ring = this.outputRing;
    if (ring) {
      const bytes = ring.read();
      if (bytes.length > 0) this.terminal?.write(bytes);
    }
    this.exited?.(reason);
    this.events.onExit?.(reason, message);
    this.teardown();
  }

  private teardown(): void {
    document.removeEventListener("visibilitychange", this.onHide);
    removeEventListener("pagehide", this.onHide);
    this.worker?.terminate();
    this.worker = undefined;
    this.starting = false;
    this.stopping = undefined;
    this.outputRing = undefined;
    this.inputRing = undefined;
    if (this.reader !== undefined) clearInterval(this.reader);
    if (this.retry !== undefined) clearTimeout(this.retry);
    this.reader = undefined;
    this.retry = undefined;
    this.backlog = new Uint8Array(0);
  }
}

function concat(a: Uint8Array, b: Uint8Array): Uint8Array {
  if (a.length === 0) return b;
  const out = new Uint8Array(a.length + b.length);
  out.set(a);
  out.set(b, a.length);
  return out;
}

/** What the worker is told about the network: this site's relay unless it is off. */
function networkSpec(option: VmOptions["network"]): StartMessage["network"] {
  if (option === false) return undefined;
  const relay = new URL(String(option?.relayUrl ?? "/relay"), location.href);
  if (relay.protocol === "https:") relay.protocol = "wss:";
  else if (relay.protocol === "http:") relay.protocol = "ws:";
  return {
    tokenUrl: new URL(String(option?.tokenUrl ?? "/relay/token"), location.href).href,
    relayUrl: relay.href,
    extraRules: option?.extraRules,
  };
}
