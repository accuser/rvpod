/**
 * Running a container through the guest's agent, from the worker.
 *
 * The agent (`rvpod-agent`) speaks a framed protocol (`rvpod-agent-protocol`,
 * version 2). Rust encodes and decodes it; this file is the conversation: make
 * a bundle from the image disk, start the container as a session on a
 * terminal, and carry its bytes both ways under the protocol's credit
 * windows. It is a pure state machine over an [`AgentLink`], so the order of
 * messages and the windows are tested without a machine
 * (`tests/container.unit.ts`).
 *
 * The two windows (64 KiB each, `SESSION_WINDOW` in Rust):
 *
 * - Output. The agent sends at most a window of output the host has not
 *   acknowledged. The host acknowledges (`OutputTaken`) when the *page's
 *   terminal* has taken the bytes, not when they arrive here, so a program
 *   that prints faster than the terminal draws is held back by the agent's
 *   own terminal buffer and ends up waiting in the guest.
 * - Input. The host may have at most a window of input the agent has not
 *   confirmed (`InputTaken`). Keystrokes beyond it wait here.
 */

/** The agent's window each way, in bytes. */
export const SESSION_WINDOW = 64 * 1024;
/** The most one `Input` request carries, so that one paste is several. */
export const INPUT_CHUNK = 16 * 1024;
/** Where `rvpod-image-bundle` makes the bundle, and what the container is called. */
export const BUNDLE_DIR = "/run/image";
export const BUNDLE_PATH = `${BUNDLE_DIR}/bundle`;
export const CONTAINER_NAME = "image";
/** The container's terminal before the page has said how big its own is. */
export const DEFAULT_ROWS = 24;
export const DEFAULT_COLS = 80;
/** `SIGKILL`, which a container's first process cannot ignore. */
const SIGKILL = 9;

/**
 * What a link throws when the agent's channel has no room for a request. It
 * is not a failure of the container: the guest is running, and has only to
 * take what is there. The conversation keeps what it was sending and tries
 * again (see [`ContainerRun.retry`]).
 */
export class ChannelFull extends Error {}

/** What the conversation sends. Each call is one request to the agent. Any may throw [`ChannelFull`]. */
export interface AgentLink {
  run(id: number, argv: string[], timeoutMs: number): void;
  container(id: number, name: string, bundle: string, rows: number, cols: number): void;
  input(id: number, session: number, data: Uint8Array): void;
  outputTaken(session: number, bytes: number): void;
  resize(id: number, session: number, rows: number, cols: number): void;
  signal(id: number, session: number, signal: number): void;
  containerKill(id: number, name: string, signal: number): void;
}

/** What the agent says, as the worker reads it from the machine. */
export type AgentMessage =
  | { kind: "started"; id: number; session: number }
  | { kind: "output"; session: number; data: Uint8Array }
  | { kind: "inputTaken"; session: number; bytes: number }
  | { kind: "sessionExited"; session: number; status: number }
  | { kind: "exited"; id: number; status: number; stdout: Uint8Array; stderr: Uint8Array }
  | { kind: "failed"; id: number; message: string }
  | { kind: "done"; id: number };

/** What the container is to run: `docker run [--entrypoint] [-e] IMAGE [ARG...]`. */
export interface ContainerSpec {
  /** Arguments: they replace the image's Cmd, or with `entrypoint` its whole command. */
  args?: string[];
  /** `args` is the whole command, replacing the image's Entrypoint too. */
  entrypoint?: boolean;
  /** `NAME=value` entries added to the container's environment. */
  env?: string[];
}

/** A container the snapshot had already started (see `Descriptor.container`). */
export interface Adopted {
  session: number;
  name: string;
  bundle: string;
  /** What the terminal showed when the snapshot was taken, to draw again. */
  screen: Uint8Array;
}

export interface ContainerHooks {
  /** The container's terminal output, in order. Call `acknowledge` when the page has taken it. */
  output(data: Uint8Array): void;
  /** The program has ended. */
  exited(status: number): void;
  /** The container could not be run, or the agent refused something. */
  failed(message: string): void;
  /** The container is running (its session has started). */
  started(): void;
}

type Phase = "idle" | "clearing" | "bundling" | "starting" | "running" | "ended";

/** Whether `spec` asks for anything but the image's own command and environment. */
export function isCustom(spec: ContainerSpec): boolean {
  return (spec.args?.length ?? 0) > 0 || (spec.env?.length ?? 0) > 0 || spec.entrypoint === true;
}

/** The arguments of `rvpod-image-bundle` for `spec`. */
export function bundleArgv(spec: ContainerSpec): string[] {
  const argv = ["rvpod-image-bundle", "/dev/vdb", BUNDLE_DIR];
  for (const entry of spec.env ?? []) argv.push("--env", entry);
  if (spec.entrypoint) argv.push("--entrypoint");
  if ((spec.args?.length ?? 0) > 0) argv.push("--", ...(spec.args ?? []));
  return argv;
}

export class ContainerRun {
  private phase: Phase = "idle";
  private nextId = 100;
  private session = 0;
  private pending = new Uint8Array(0);
  /** Input sent and not yet confirmed. */
  private inFlight = 0;
  private waitingFor = 0;
  private rows = DEFAULT_ROWS;
  private cols = DEFAULT_COLS;
  private readonly link: AgentLink;
  private readonly hooks: ContainerHooks;
  private readonly spec: ContainerSpec;
  private readonly adopted?: Adopted;
  /** A kill was asked for before there was a container to kill. */
  private killRequested = false;
  /** Output taken by the page, not yet told to the agent (its channel was full). */
  private ackOwed = 0;
  /** A terminal size not yet sent (the channel was full). */
  private resizeOwed = false;
  /** A kill not yet sent (the channel was full). */
  private killOwed = false;
  /** Something is waiting for room in the agent's channel: [`ContainerRun.retry`] sends it. */
  private blockedOnChannel = false;
  /** Bytes of the terminal's old contents that were shown again: the agent never sent these, so they are not acknowledged. */
  private replayed = 0;
  /** While clearing the adopted container: `crun kill` has answered, and its session has ended. */
  private killAnswered = false;
  private oldEnded = false;

  // Not parameter properties: Node's type stripping (the unit tests) cannot erase those.
  constructor(link: AgentLink, spec: ContainerSpec, hooks: ContainerHooks, adopted?: Adopted) {
    this.link = link;
    this.spec = spec;
    this.hooks = hooks;
    this.adopted = adopted;
  }

  get running(): boolean {
    return this.phase === "running";
  }

  get finished(): boolean {
    return this.phase === "ended";
  }

  /** The session's number, once it has one. */
  get sessionId(): number {
    return this.session;
  }

  /**
   * Begins. A container the snapshot started, with the image's own command,
   * is adopted as it is. Anything else (the image disk's bundle made again,
   * with this command and environment) first clears the one that is there.
   */
  begin(rows: number, cols: number): void {
    this.rows = rows;
    this.cols = cols;
    if (this.adopted && !isCustom(this.spec)) {
      this.session = this.adopted.session;
      this.phase = "running";
      this.hooks.started();
      // The program is already running at a terminal of another size: tell it
      // the real one (it redraws on SIGWINCH), and show what it had shown.
      this.resize(rows, cols);
      if (this.adopted.screen.length > 0) {
        this.replayed = this.adopted.screen.length;
        this.hooks.output(this.adopted.screen.slice());
      }
      return;
    }
    if (this.adopted) {
      this.phase = "clearing";
      this.waitingFor = this.id();
      this.link.containerKill(this.waitingFor, this.adopted.name, SIGKILL);
      return;
    }
    this.bundle();
  }

  /** Both halves of the old container's end are in: make the new bundle, unless it was killed meanwhile. */
  private clearedMaybe(): void {
    if (!this.killAnswered || !this.oldEnded) return;
    if (this.killRequested) {
      // Asked to stop while the old one was being cleared away: there is
      // nothing to start. Ended as a `SIGKILL` ends a program.
      this.phase = "ended";
      this.hooks.exited(128 + SIGKILL);
      return;
    }
    this.bundle();
  }

  private id(): number {
    return this.nextId++;
  }

  private bundle(): void {
    this.phase = "bundling";
    this.waitingFor = this.id();
    this.link.run(this.waitingFor, bundleArgv(this.spec), 120_000);
  }

  /** Feeds one message from the agent. Returns whether it was this run's. */
  handle(message: AgentMessage): boolean {
    switch (message.kind) {
      case "exited":
        if (message.id !== this.waitingFor) return false;
        if (this.phase === "clearing") {
          // `crun kill` has answered; the old session's end is the other half.
          this.killAnswered = true;
          this.clearedMaybe();
          return true;
        }
        if (this.phase === "bundling") {
          if (message.status !== 0) {
            this.fail(`could not prepare the image: ${text(message.stderr) || text(message.stdout) || `status ${message.status}`}`);
          } else {
            this.phase = "starting";
            this.waitingFor = this.id();
            this.link.container(this.waitingFor, CONTAINER_NAME, BUNDLE_PATH, this.rows, this.cols);
          }
          return true;
        }
        return false;
      case "started":
        if (this.phase !== "starting" || message.id !== this.waitingFor) return false;
        this.session = message.session;
        this.phase = "running";
        this.hooks.started();
        if (this.killRequested) this.kill();
        this.pump();
        return true;
      case "failed":
        if (message.id !== this.waitingFor && message.id !== 0) return false;
        this.fail(message.message);
        return true;
      case "done":
        return message.id === this.waitingFor;
      case "output":
        if (message.session !== this.session || this.phase !== "running") return false;
        this.hooks.output(message.data);
        return true;
      case "inputTaken":
        if (message.session !== this.session) return false;
        this.inFlight = Math.max(0, this.inFlight - message.bytes);
        this.pump();
        return true;
      case "sessionExited":
        if (this.phase === "clearing" && this.adopted && message.session === this.adopted.session) {
          this.oldEnded = true;
          this.clearedMaybe();
          return true;
        }
        if (message.session !== this.session || this.session === 0 || this.phase === "ended") return false;
        this.phase = "ended";
        this.pending = new Uint8Array(0);
        this.hooks.exited(message.status);
        return true;
    }
  }

  /** Types into the container. */
  write(data: Uint8Array): void {
    if (this.phase === "ended" || data.length === 0) return;
    const joined = new Uint8Array(this.pending.length + data.length);
    joined.set(this.pending);
    joined.set(data, this.pending.length);
    this.pending = joined;
    this.pump();
  }

  private pump(): void {
    if (this.phase !== "running") return;
    while (this.pending.length > 0 && this.inFlight < SESSION_WINDOW) {
      const room = Math.min(SESSION_WINDOW - this.inFlight, INPUT_CHUNK, this.pending.length);
      const chunk = this.pending.slice(0, room);
      try {
        this.link.input(this.id(), this.session, chunk);
      } catch (error) {
        if (!(error instanceof ChannelFull)) throw error;
        // Not sent: it stays where it is, to go when there is room.
        this.blockedOnChannel = true;
        return;
      }
      this.pending = this.pending.subarray(room);
      this.inFlight += chunk.length;
    }
  }

  /** Whether something waits for room in the agent's channel, so that [`ContainerRun.retry`] is due. */
  get blocked(): boolean {
    return this.blockedOnChannel;
  }

  /**
   * Sends again what the channel had no room for: the terminal's size, the
   * acknowledgements, the kill and the typed input, in that order. The
   * worker calls it after every slice the guest has run while [`blocked`] is
   * true, so a full channel costs a slice, not the container.
   */
  retry(): void {
    this.blockedOnChannel = false;
    if (this.phase !== "running") return;
    if (this.resizeOwed) this.resize(this.rows, this.cols);
    this.flushAcknowledgements();
    if (this.killOwed) this.kill();
    this.pump();
  }

  /** Tells the agent of output the page has taken, if it has not been told. */
  private flushAcknowledgements(): void {
    if (this.ackOwed <= 0 || this.session === 0) return;
    try {
      this.link.outputTaken(this.session, this.ackOwed);
      this.ackOwed = 0;
    } catch (error) {
      if (!(error instanceof ChannelFull)) throw error;
      this.blockedOnChannel = true;
    }
  }

  /** The page's terminal has taken `bytes` of output: the agent may send that much more. */
  acknowledge(bytes: number): void {
    // The replay of an adopted container's screen comes first and was never the agent's.
    const owed = Math.min(bytes, this.replayed);
    this.replayed -= owed;
    bytes -= owed;
    if (this.session === 0 || bytes <= 0) return;
    this.ackOwed += bytes;
    this.flushAcknowledgements();
  }

  /** The terminal's size has changed. */
  resize(rows: number, cols: number): void {
    this.rows = rows;
    this.cols = cols;
    if (this.phase !== "running") return;
    try {
      this.link.resize(this.id(), this.session, rows, cols);
      this.resizeOwed = false;
    } catch (error) {
      if (!(error instanceof ChannelFull)) throw error;
      this.resizeOwed = true;
      this.blockedOnChannel = true;
    }
  }

  /** Signals the program (`SIGINT` is also what `^C` types, so this is for the others). */
  signal(signal: number): void {
    if (this.phase !== "running") return;
    try {
      this.link.signal(this.id(), this.session, signal);
    } catch (error) {
      // A signal that cannot be sent now is not worth sending late: `^C` is
      // typed, and `kill` is kept.
      if (!(error instanceof ChannelFull)) throw error;
    }
  }

  /**
   * Kills the container. If it has not started yet (it is being cleared
   * away, bundled or started), as soon as it has, or, if it was being cleared,
   * instead of starting it.
   */
  kill(): void {
    if (this.phase === "running") {
      try {
        this.link.containerKill(this.id(), CONTAINER_NAME, SIGKILL);
        this.killOwed = false;
      } catch (error) {
        if (!(error instanceof ChannelFull)) throw error;
        this.killOwed = true;
        this.blockedOnChannel = true;
      }
    } else if (this.phase === "clearing" || this.phase === "starting" || this.phase === "bundling") {
      this.killRequested = true;
    }
  }

  private fail(message: string): void {
    if (this.phase === "ended") return;
    this.phase = "ended";
    this.hooks.failed(message);
  }
}

function text(bytes: Uint8Array): string {
  return new TextDecoder().decode(bytes).trim();
}
