/**
 * Fetching the base image's chunks for the worker.
 *
 * The machine never blocks on a chunk: a guest disk request whose chunks are
 * missing stays queued in virtio-blk, and the Rust side lists what it needs.
 * After each slice the worker calls [`ChunkFetcher.pump`], which fetches
 * those chunks (a few at a time) and hands each to Rust. Rust checks the
 * SHA-256 against the manifest before using or caching the bytes, and
 * retries the guest's request once a chunk is in. Verification lives in
 * Rust on purpose: this file moves bytes and never decides whether they are
 * good.
 */

import type { WebVm } from "../pkg/rvpod_web.js";
import { storageStats } from "./opfs.ts";
import type { DiskStats } from "./protocol.ts";

/** Chunks fetched at once. HTTP/2 multiplexes them; more only adds queueing. */
const MAX_IN_FLIGHT = 6;
/**
 * How long one attempt to fetch a chunk may take, headers and body, before
 * it is abandoned and retried. Without it a server that stalls would hold
 * the machine, and an in-flight slot, for ever.
 */
export const FETCH_TIMEOUT_MS = 15_000;
/**
 * The cache's map is made durable when the fetches catch up, and also after
 * this many chunks or this long since the last time, whichever comes first,
 * while fetching goes on. A tab closed mid-fetch then loses at most 8 chunks
 * (2 MiB) or 2 s of fetching: they are fetched again, nothing worse.
 */
const PERSIST_EVERY_CHUNKS = 8;
const PERSIST_EVERY_MS = 2000;
/** Attempts per chunk before giving up on the network. */
const ATTEMPTS = 4;
const RETRY_BASE_MS = 250;

export interface FetcherHooks {
  /** Something changed that the run loop may be sleeping through. */
  progress(): void;
  /** The disk cannot continue; the machine should stop with this message. */
  fatal(message: string): void;
}

export class ChunkFetcher {
  private readonly queue: number[] = [];
  private active = 0;
  private closed = false;
  private bytesFetched = 0;
  private lastReport = 0;
  private unsaved = 0;
  private lastSaved = performance.now();

  /** `disk` is the machine's disk this fetches for: 0 the root disk, 1 the image disk. */
  constructor(
    private readonly vm: WebVm,
    private readonly baseUrl: string,
    private readonly hooks: FetcherHooks,
    private readonly timeoutMs = FETCH_TIMEOUT_MS,
    private readonly disk: 0 | 1 = 0,
  ) {}

  /** Stops fetching; completions that arrive later are ignored. */
  close(): void {
    this.closed = true;
    this.queue.length = 0;
  }

  /** Asks Rust what is missing and starts fetching it. Cheap when nothing is. */
  pump(): void {
    if (this.closed) return;
    for (const index of this.vm.takeWantedChunks(this.disk)) this.queue.push(index);
    while (this.active < MAX_IN_FLIGHT && this.queue.length > 0) {
      const index = this.queue.shift();
      if (index !== undefined) void this.fetchOne(index);
    }
  }

  /** The counters for the page. */
  stats(): DiskStats | undefined {
    if (this.closed) return undefined;
    const [cached, fetched, total, overlay, outstanding] = this.vm.diskStats(this.disk);
    if (total === undefined) return undefined;
    return {
      chunksCached: cached ?? 0,
      chunksFetched: fetched ?? 0,
      chunksTotal: total,
      bytesFetched: this.bytesFetched,
      outstanding: outstanding ?? 0,
      overlayBytes: overlay ?? 0,
      storage: { ...storageStats },
    };
  }

  private async download(name: string): Promise<Uint8Array> {
    let delay = RETRY_BASE_MS;
    for (let attempt = 1; ; attempt++) {
      try {
        const response = await fetch(`${this.baseUrl}${name}`, {
          signal: AbortSignal.timeout(this.timeoutMs),
        });
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        return new Uint8Array(await response.arrayBuffer());
      } catch (error) {
        if (attempt >= ATTEMPTS || this.closed) throw error;
        await new Promise((resolve) => setTimeout(resolve, delay));
        delay *= 2;
      }
    }
  }

  private async fetchOne(index: number): Promise<void> {
    this.active++;
    try {
      const name = this.vm.chunkName(this.disk, index);
      if (name === undefined) throw new Error(`chunk ${index} has no name`);
      let bytes: Uint8Array;
      try {
        bytes = await this.download(name);
      } catch (error) {
        if (!this.closed) this.vm.giveUpChunk(this.disk, index);
        throw new Error(`cannot fetch chunk ${index} (${name.slice(0, 12)}…): ${String(error)}`, {
          cause: error,
        });
      }
      if (this.closed) return;
      this.bytesFetched += bytes.length;
      // Rust verifies the hash here, and throws if it does not match.
      this.vm.supplyChunk(this.disk, index, bytes);
    } catch (error) {
      if (!this.closed) this.hooks.fatal(String(error instanceof Error ? error.message : error));
      return;
    } finally {
      this.active--;
    }
    // The chunk is in and the guest's request has been retried; that may
    // have needed more chunks. When everything has arrived, make the cache
    // durable (data, then the map that names it).
    this.pump();
    this.unsaved++;
    const caughtUp = this.active === 0 && this.queue.length === 0;
    if (
      caughtUp ||
      this.unsaved >= PERSIST_EVERY_CHUNKS ||
      performance.now() - this.lastSaved >= PERSIST_EVERY_MS
    ) {
      this.unsaved = 0;
      this.lastSaved = performance.now();
      try {
        this.vm.persistDisk(this.disk);
      } catch (error) {
        this.hooks.fatal(`cannot save the disk cache: ${String(error)}`);
      }
    }
    this.hooks.progress();
  }

  /** True while chunks are queued or being fetched. */
  get busy(): boolean {
    return this.active > 0 || this.queue.length > 0;
  }

  /** For throttling reports to the page: true at most every `ms`. */
  due(ms: number): boolean {
    const now = performance.now();
    if (now - this.lastReport < ms) return false;
    this.lastReport = now;
    return true;
  }
}
