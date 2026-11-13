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
 * ```
 *
 * The cache is shared by every machine; each machine has its own overlay.
 */

/** Another tab (or a worker not yet dead) holds the disk's files. */
export class DiskInUseError extends Error {
  constructor(machine: string) {
    super(
      `the disk of machine "${machine}" is open in another tab or window: only one tab can run ` +
        "a machine at a time. Close the other tab and reload this one",
    );
    this.name = "DiskInUseError";
  }
}

/** The files of one disk, as numbers in the handle table. */
export interface DiskFileIds {
  cacheData: number;
  cacheMap: number;
  overlayData: number;
  overlayMap: number;
}

const handles: FileSystemSyncAccessHandle[] = [];

/** How long to wait for a handle that someone else (perhaps a dying worker) holds. */
const LOCK_PATIENCE_MS = 3000;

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
    const wrote = handle(id).write(data, { at: offset });
    if (wrote !== data.length) throw new Error("short write: the browser's storage is full");
  },
  truncate: (id: number, length: number): void => handle(id).truncate(length),
  flush: (id: number): void => handle(id).flush(),
};

/** Makes the functions visible to the wasm module's imports. */
export function installFiles(): void {
  (globalThis as unknown as { rvpodFiles: typeof rvpodFiles }).rvpodFiles = rvpodFiles;
}

async function directory(path: string[]): Promise<FileSystemDirectoryHandle> {
  let dir = await navigator.storage.getDirectory();
  for (const name of path) dir = await dir.getDirectoryHandle(name, { create: true });
  return dir;
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/** Whether `error` is the browser refusing because another handle is open. */
function isLocked(error: unknown): boolean {
  return error instanceof DOMException && error.name === "NoModificationAllowedError";
}

/** Retries `action` while its files are locked, for a short while. */
async function whileLocked<T>(machine: string, action: () => Promise<T>): Promise<T> {
  const deadline = performance.now() + LOCK_PATIENCE_MS;
  for (;;) {
    try {
      return await action();
    } catch (error) {
      if (!isLocked(error)) throw error;
      if (performance.now() >= deadline) throw new DiskInUseError(machine);
      await sleep(100);
    }
  }
}

async function open(dir: FileSystemDirectoryHandle, name: string, machine: string): Promise<number> {
  const file = await dir.getFileHandle(name, { create: true });
  const sync = await whileLocked(machine, () => file.createSyncAccessHandle());
  handles.push(sync);
  return handles.length - 1;
}

/** Deletes a machine's overlay files, if they exist. */
async function removeOverlay(machine: string, disk: string): Promise<void> {
  const dir = await directory(["rvpod", "machines", machine]);
  for (const name of [`${disk}.overlay`, `${disk}.overlay.map`]) {
    await whileLocked(machine, async () => {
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
  if (!navigator.storage?.getDirectory) {
    throw new Error("this browser has no Origin Private File System");
  }
  if (reset) await removeOverlay(machine, disk);
  const cache = await directory(["rvpod", "cache"]);
  const overlay = await directory(["rvpod", "machines", machine]);
  return {
    cacheData: await open(cache, `${disk}.data`, machine),
    cacheMap: await open(cache, `${disk}.map`, machine),
    overlayData: await open(overlay, `${disk}.overlay`, machine),
    overlayMap: await open(overlay, `${disk}.overlay.map`, machine),
  };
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
