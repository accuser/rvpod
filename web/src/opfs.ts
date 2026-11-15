/**
 * The Origin Private File System, as the machine's storage.
 *
 * `FileSystemSyncAccessHandle` gives synchronous reads and writes, which
 * suit virtio-blk's synchronous `Disk`, but only in a worker, and opening
 * one is asynchronous. So the worker opens every file the disk needs before
 * the machine boots and keeps them in a table; the Rust side calls the
 * `rvpodFiles` functions below by number (`rvpod-web`'s `OpfsFile`).
 *
 * A sync handle is exclusive. A second tab therefore fails to open the files
 * and says so (`DiskInUseError`). That holds for any machine, not just the
 * same one: the chunk cache is shared, so one tab at a time can run a
 * machine. Per-machine caches would lift that, at the cost of fetching the
 * image again for each machine.
 *
 * Layout, under the origin's private root:
 *
 * ```
 * rvpod/cache/<disk>.data, <disk>.map                 chunks fetched so far
 * rvpod/machines/<machine>/<disk>.overlay, .overlay.map   the guest's writes
 * rvpod/machines/<machine>/<disk>.overlay.state           whether the overlay is pristine
 * rvpod/snapshots/<sha-256>.bin                           the snapshot, by its hash
 * ```
 *
 * The cache is shared by every machine; each machine has its own overlay.
 * The `.state` file is one byte that the machine (Rust, `overlay_state.rs`)
 * keeps: it says whether a snapshot may be restored over the overlay.
 */

/** Another tab (or a worker not yet dead) holds the disk's files. */
export class DiskInUseError extends Error {
  constructor(machine: string, cause?: unknown) {
    // The browser's own words stay in the message and as the cause, so a
    // refusal that was not a lock after all is still diagnosable.
    const detail = cause instanceof Error ? ` (the browser said ${cause.name}: ${cause.message})` : "";
    super(
      `the disk of machine "${machine}" is open in another tab or window: only one tab can run ` +
        `a machine at a time. Close the other tab and reload this one${detail}`,
      { cause },
    );
    this.name = "DiskInUseError";
  }
}

/**
 * The browser would not hand out its private file system. WebKit does this
 * in Private Browsing, where `getDirectory()` fails with an "unknown
 * transient reason" that tells a user nothing, and a browser with site data
 * blocked may do the same. A machine on a disk cannot run without it, so the
 * page says what to do instead.
 */
export class StorageUnavailableError extends Error {
  constructor(cause?: unknown) {
    super(
      "this browser would not open its private file system, which a machine with a disk needs " +
        "(Private Browsing and blocked site data both do this). Use a normal window, or add " +
        `?boot=initramfs to the address to run without a disk, keeping nothing${
          cause instanceof Error ? ` (${cause.name}: ${cause.message})` : ""
        }`,
      { cause },
    );
    this.name = "StorageUnavailableError";
  }
}

/** The files of one disk, as numbers in the handle table. */
export interface DiskFileIds {
  cacheData: number;
  cacheMap: number;
  overlayData: number;
  overlayMap: number;
  /** The one-byte record of whether the overlay is pristine. */
  overlayState: number;
}

const handles: FileSystemSyncAccessHandle[] = [];

/**
 * How long to wait, in all, for handles that someone else (perhaps a dying
 * worker) holds. One deadline covers every file one call opens (and the
 * overlay's deletion on a reset), so a locked machine reports after about
 * this long, not this long per file.
 */
const LOCK_PATIENCE_MS = 3000;

/** What the machine has asked of storage, for the page's cost figures. */
export const storageStats = { flushes: 0, flushMs: 0, writes: 0, writeBytes: 0, writeMs: 0 };

function handle(id: number): FileSystemSyncAccessHandle {
  const found = handles[id];
  if (!found) throw new Error(`file ${id} is not open`);
  return found;
}

/** The functions Rust imports (`js_namespace = rvpodFiles`). */
export const rvpodFiles = {
  size: (id: number): number => handle(id).getSize(),
  read(id: number, offset: number, buf: Uint8Array): void {
    const got = handle(id).read(buf, { at: offset });
    // Past the end of the file reads as zeros, as in a sparse file.
    if (got < buf.length) buf.fill(0, got);
  },
  write(id: number, offset: number, data: Uint8Array): void {
    const begun = performance.now();
    const wrote = handle(id).write(data, { at: offset });
    storageStats.writes++;
    storageStats.writeBytes += data.length;
    storageStats.writeMs += performance.now() - begun;
    if (wrote !== data.length) throw new Error("short write: the browser's storage is full");
  },
  truncate: (id: number, length: number): void => handle(id).truncate(length),
  flush(id: number): void {
    const begun = performance.now();
    handle(id).flush();
    storageStats.flushes++;
    storageStats.flushMs += performance.now() - begun;
  },
};

/** Makes the functions visible to the wasm module's imports. */
export function installFiles(): void {
  (globalThis as unknown as { rvpodFiles: typeof rvpodFiles }).rvpodFiles = rvpodFiles;
}

async function directory(path: string[]): Promise<FileSystemDirectoryHandle> {
  let dir: FileSystemDirectoryHandle;
  try {
    dir = await navigator.storage.getDirectory();
  } catch (error) {
    throw new StorageUnavailableError(error);
  }
  for (const name of path) dir = await dir.getDirectoryHandle(name, { create: true });
  return dir;
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/**
 * Whether `error` is the browser refusing because another handle is open:
 * `NoModificationAllowedError`, in Chromium and Firefox.
 */
function isLocked(error: unknown): boolean {
  return error instanceof DOMException && error.name === "NoModificationAllowedError";
}

/**
 * WebKit reports the same refusal as `InvalidStateError` (Playwright's
 * WebKit 26), a name that can mean other things too. It is retried like a
 * lock, because a lock that is about to be released does clear, but it is
 * never taken for one on the name alone: see {@link whileLocked}.
 */
function isMaybeLocked(error: unknown): boolean {
  return error instanceof DOMException && error.name === "InvalidStateError";
}

/** A deadline shared by every wait of one call. */
interface Patience {
  deadline: number;
}

/**
 * Retries `action` while its files are locked, until `patience` runs out.
 * `NoModificationAllowedError` is a lock. `InvalidStateError` is retried
 * too, and if it is still there at the deadline it is reported as a disk in
 * use (the usual cause, and what WebKit says for a second tab), with the
 * browser's own error kept as the cause and quoted in the message.
 */
async function whileLocked<T>(
  machine: string,
  patience: Patience,
  action: () => Promise<T>,
): Promise<T> {
  const { deadline } = patience;
  for (;;) {
    try {
      return await action();
    } catch (error) {
      if (!isLocked(error) && !isMaybeLocked(error)) throw error;
      if (performance.now() >= deadline) throw new DiskInUseError(machine, error);
      await sleep(100);
    }
  }
}

async function open(
  dir: FileSystemDirectoryHandle,
  name: string,
  machine: string,
  patience: Patience,
): Promise<number> {
  const file = await dir.getFileHandle(name, { create: true });
  const sync = await whileLocked(machine, patience, () => file.createSyncAccessHandle());
  handles.push(sync);
  return handles.length - 1;
}

/** Deletes a machine's overlay files, if they exist. */
async function removeOverlay(machine: string, disk: string, patience: Patience): Promise<void> {
  const dir = await directory(["rvpod", "machines", machine]);
  for (const name of [`${disk}.overlay`, `${disk}.overlay.map`, `${disk}.overlay.state`]) {
    await whileLocked(machine, patience, async () => {
      try {
        await dir.removeEntry(name);
      } catch (error) {
        if (!(error instanceof DOMException && error.name === "NotFoundError")) throw error;
      }
    });
  }
}

/**
 * Opens (creating, if need be) the four files of `disk` for `machine`. With
 * `reset`, the machine's overlay is deleted first.
 */
export async function openDiskFiles(
  machine: string,
  disk: string,
  reset: boolean,
): Promise<DiskFileIds> {
  if (
    !navigator.storage?.getDirectory ||
    typeof FileSystemFileHandle === "undefined" ||
    typeof FileSystemFileHandle.prototype.createSyncAccessHandle !== "function"
  ) {
    throw new StorageUnavailableError();
  }
  const patience = { deadline: performance.now() + LOCK_PATIENCE_MS };
  try {
    if (reset) await removeOverlay(machine, disk, patience);
    const cache = await directory(["rvpod", "cache"]);
    const overlay = await directory(["rvpod", "machines", machine]);
    return {
      cacheData: await open(cache, `${disk}.data`, machine, patience),
      cacheMap: await open(cache, `${disk}.map`, machine, patience),
      overlayData: await open(overlay, `${disk}.overlay`, machine, patience),
      overlayMap: await open(overlay, `${disk}.overlay.map`, machine, patience),
      overlayState: await open(overlay, `${disk}.overlay.state`, machine, patience),
    };
  } catch (error) {
    // Do not leave the files that did open held: the next attempt, or the
    // tab that has them locked for real, would find them in use.
    closeFiles();
    throw error;
  }
}

/**
 * Opens (creating, if need be) the two cache files of the image disk `disk`:
 * the chunks fetched so far and the map that names them. An image disk is
 * read-only and its overlay is in memory, so these are all it keeps. Closed
 * with the rest by [`closeFiles`].
 */
export async function openImageFiles(
  machine: string,
  disk: string,
): Promise<{ cacheData: number; cacheMap: number }> {
  const patience = { deadline: performance.now() + LOCK_PATIENCE_MS };
  try {
    const cache = await directory(["rvpod", "cache"]);
    return {
      cacheData: await open(cache, `${disk}.data`, machine, patience),
      cacheMap: await open(cache, `${disk}.map`, machine, patience),
    };
  } catch (error) {
    closeFiles();
    throw error;
  }
}

/** Where the snapshot is cached. */
const SNAPSHOTS = ["rvpod", "snapshots"];

/**
 * The snapshot with this SHA-256, if it is cached. The bytes are whatever is
 * in the file: the caller checks them against the hash, as it does for a
 * download, so a file that was torn or tampered with is just a miss.
 */
export async function cachedSnapshot(sha256: string, group = "root"): Promise<Uint8Array | undefined> {
  try {
    const dir = await directory(SNAPSHOTS);
    const file = await (await dir.getFileHandle(`${group}.${sha256}.bin`)).getFile();
    return new Uint8Array(await file.arrayBuffer());
  } catch {
    // Not there, or storage is unavailable: either way, fetch it.
    return undefined;
  }
}

/**
 * Keeps `bytes` as the cached snapshot for `sha256`, and deletes every other
 * snapshot of its `group` (an old build's: one group per machine, the Alpine
 * shell's and each image's), so the cache holds one of each. Best effort: a
 * cache that cannot be written only costs the next load a download. It returns
 * whether it kept it.
 */
export async function cacheSnapshot(sha256: string, bytes: Uint8Array, group = "root"): Promise<boolean> {
  try {
    const dir = await directory(SNAPSHOTS);
    const name = `${group}.${sha256}.bin`;
    const file = await dir.getFileHandle(name, { create: true });
    const sync = await file.createSyncAccessHandle();
    try {
      sync.truncate(0);
      const wrote = sync.write(bytes, { at: 0 });
      sync.flush();
      if (wrote !== bytes.length) throw new Error("short write");
    } finally {
      sync.close();
    }
    for await (const [other] of (dir as unknown as { entries(): AsyncIterable<[string, unknown]> }).entries()) {
      // Another group's snapshot is kept; so is a file from before groups
      // (its name has no group), which nothing reads and which is removed.
      if (other !== name && (other.startsWith(`${group}.`) || /^[0-9a-f]{64}\.bin$/.test(other))) {
        await dir.removeEntry(other).catch(() => undefined);
      }
    }
    return true;
  } catch {
    return false;
  }
}

/** Closes every open file, releasing the machine for the next tab or boot. */
export function closeFiles(): void {
  for (const sync of handles.splice(0)) {
    try {
      sync.close();
    } catch {
      // Already closed.
    }
  }
}
