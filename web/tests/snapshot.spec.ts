import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { expect, test, type Page } from "./fixtures.ts";
import { counters, run, screenLines, waitForPrompt } from "./helpers.ts";

// Restoring a snapshot in the browser: the machine is made, the snapshot's
// overlay is imported and its RAM written, the guest is reseeded, and a
// prompt appears with nothing typed. The snapshot comes from
// `scripts/build-snapshot.sh` (the `web` CI job runs it). Each test gets a
// fresh browser context, so its OPFS is its own.

const here = dirname(fileURLToPath(import.meta.url));
const SNAPSHOT = join(here, "..", "..", "target", "web", "snapshot");
const VARIANTS = join(here, "..", "..", "target", "web", "snapshot-variants");

// Without a snapshot there is nothing to test; in CI that is a failure.
test.beforeAll(() => {
  const there = existsSync(join(SNAPSHOT, "snapshot.json"));
  if (!there && process.env.CI) throw new Error(`no snapshot in ${SNAPSHOT}: run scripts/build-snapshot.sh`);
  test.skip(!there, "no snapshot built (scripts/build-snapshot.sh)");
});

/** One isolated server is enough for all but the first test. */
test.beforeEach(({}, info) => {
  test.skip(
    info.project.name.includes("not-isolated") && !info.title.startsWith("restores"),
    "one project is enough",
  );
});

/** The page's record of how the machine came up. */
async function started(page: Page) {
  await expect(page.locator("body")).toHaveAttribute("data-state", "running", { timeout: 120_000 });
  return page.evaluate(() => {
    const d = document.body.dataset;
    return {
      start: d.start,
      reason: d.reason,
      reseed: d.reseed,
      overlayState: d.overlayState,
      promptMs: d.promptMs === undefined ? undefined : Number(d.promptMs),
      memoryBefore: Number(d.wasmMemoryBefore),
      memoryAfter: Number(d.wasmMemoryAfter),
      report: JSON.parse(d.timings ?? "null") as {
        totalMs: number;
        discardedBytes?: number;
        restore?: Record<string, number | string>;
      } | null,
      note: document.getElementById("start")?.textContent ?? "",
    };
  });
}

/** 16 bytes of the guest's `/dev/urandom`, in hex. */
async function urandom(page: Page, tag: string): Promise<string> {
  const lines = await run(
    page,
    `echo ${tag}-$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \\n')-end; echo ok-$((6*7))`,
    "ok-42",
  );
  const found = lines.map((l) => new RegExp(`^${tag}-([0-9a-f]{32})-end$`).exec(l)?.[1]).find(Boolean);
  if (!found) throw new Error(`no ${tag} line in ${lines.join("|")}`);
  return found;
}

function watch(page: Page) {
  const errors: string[] = [];
  const requests: string[] = [];
  page.on("pageerror", (error) => errors.push(String(error)));
  page.on("request", (request) => requests.push(request.url()));
  return { errors, requests, count: (part: string) => requests.filter((u) => u.includes(part)).length };
}

test("restores from the snapshot: a prompt with nothing typed, a reseeded guest, no kernel fetched", async ({ page }, info) => {
  const seen = watch(page);
  await page.goto("/");
  const s = await started(page);
  expect({ start: s.start, note: s.note }).toEqual({ start: "restored", note: expect.stringContaining("restored from snapshot") });
  expect(s.reason).toBe("");
  // Credited and reseeded: the agent made the kernel's generator reseed at once.
  expect(s.reseed).toBe("credited,reseeded");
  expect(s.overlayState).toBe("empty");

  // The prompt is the guest's own, printed in answer to a newline, and no key
  // has been pressed.
  await waitForPrompt(page, 30_000);
  expect(s.report?.restore?.source).toBe("network");
  const lines = await screenLines(page);
  expect(lines.some((l) => l.includes("restored from a snapshot"))).toBe(true);
  expect(lines.some((l) => l.startsWith("rvpod# "))).toBe(true);
  // A cold boot would have printed the kernel log: this did not.
  expect(lines.some((l) => l.includes("Linux version"))).toBe(false);

  await page.locator("#terminal").click();
  const arch = await run(page, "uname -m; echo u-$((6*7))", "u-42");
  expect(arch).toContain("riscv64");
  // The agent's channel is attached on this machine, as on a cold one.
  const hvc = await run(page, "ls /dev/hvc1 && echo hvc-$((6*7))", "hvc-42");
  expect(hvc).toContain("/dev/hvc1");

  // Nothing of the cold boot's assets was needed.
  expect(seen.count("/assets/Image")).toBe(0);
  expect(seen.count("/disk/chunks/")).toBe((await counters(page)).fetched);
  expect(seen.errors).toEqual([]);

  // RAM was restored in place: linear memory grew by what the restore needs
  // (the snapshot's bytes, a scratch buffer, the frames kept from the first
  // pass), not by another copy of 256 MiB.
  const grew = s.memoryAfter - s.memoryBefore;
  expect(s.memoryBefore).toBeGreaterThan(256 << 20);
  expect(grew).toBeLessThan(64 << 20);

  // Recorded, not gated by the 2 s target (which 6c measures against the
  // published assets): only a generous bound, so a hang fails.
  // The page records the time when it first sees the prompt in the output.
  // `started` read the attributes the moment the machine was running, which
  // is before the guest has answered the newline (and later still when the
  // output comes by postMessage), so the figure is read once the prompt is
  // there, not assumed to be.
  await expect(page.locator("body")).toHaveAttribute("data-prompt-ms", /^\d+$/, { timeout: 30_000 });
  const promptMs = Number(await page.locator("body").getAttribute("data-prompt-ms"));
  expect(promptMs).toBeLessThan(10_000);
  const r = s.report?.restore ?? {};
  console.log(
    `[restore ${info.project.name}] prompt ${promptMs} ms after navigation; worker ${s.report?.totalMs.toFixed(0)} ms: ` +
      `descriptor ${Number(r.descriptorMs).toFixed(0)}, fetch ${Number(r.fetchMs).toFixed(0)}, verify ${Number(r.verifyMs).toFixed(0)}, ` +
      `layout ${Number(r.layoutMs).toFixed(0)}, check ${Number(r.checkMs).toFixed(0)}, overlay ${Number(r.overlayMs).toFixed(0)}, ` +
      `state ${Number(r.stateMs).toFixed(0)}, write ${Number(r.writeMs).toFixed(0)}, restore ${Number(r.restoreMs).toFixed(0)}, ` +
      `reseed ${Number(r.reseedMs).toFixed(0)} ms (${String(r.check)}); wasm memory ${(s.memoryBefore / 2 ** 20).toFixed(0)} -> ` +
      `${(s.memoryAfter / 2 ** 20).toFixed(0)} MiB`,
  );
});

test("a used overlay is never restored over; Reset starts clean and restores again", async ({ page }) => {
  const seen = watch(page);
  await page.goto("/");
  expect((await started(page)).start).toBe("restored");
  await waitForPrompt(page, 30_000);
  await page.locator("#terminal").click();
  await run(page, "echo kept > /root/kept.txt; sync; echo synced-$((6*7))", "synced-42");
  expect((await counters(page)).overlay).toBeGreaterThan(0);

  // A reload cold-boots, with the file still there.
  await page.reload();
  const cold = await started(page);
  expect(cold.start).toBe("cold");
  expect(cold.reason).toBe("overlay-in-use");
  expect(cold.overlayState).toBe("used");
  expect(cold.note).toContain("changes from an earlier session");
  await waitForPrompt(page);
  await page.locator("#terminal").click();
  const kept = await run(page, "cat /root/kept.txt; echo k-$((6*7))", "k-42");
  expect(kept).toContain("kept");
  // The descriptor said nothing was wrong with the snapshot, so it was not
  // downloaded again; and it was cached from the first load anyway.
  expect(seen.count("/snapshot/snapshot.bin")).toBe(1);

  // Reset deletes the overlay and its record: the snapshot restores again,
  // from OPFS this time.
  await page.locator("#reset").click();
  await expect(page.locator("body")).toHaveAttribute("data-start", "restored", { timeout: 120_000 });
  await waitForPrompt(page, 30_000);
  await page.locator("#terminal").click();
  const clean = await run(page, "cat /root/kept.txt; echo c-$((6*7))", "c-42");
  expect(clean.some((l) => l.includes("No such file"))).toBe(true);
  expect(seen.count("/snapshot/snapshot.bin")).toBe(1);
  expect(seen.errors).toEqual([]);
});

test("the snapshot is cached in OPFS, so a second machine does not download it", async ({ page }) => {
  const seen = watch(page);
  await page.goto("/?machine=one");
  const first = await started(page);
  expect(first.start).toBe("restored");
  expect(first.report?.restore?.source).toBe("network");
  await waitForPrompt(page, 30_000);
  const a = await (async () => {
    await page.locator("#terminal").click();
    return urandom(page, "ra");
  })();

  // A fresh overlay (another machine) restores, from the cache. This is also
  // two loads of one snapshot: their guests' random numbers differ, which
  // they would not without the reseed.
  await page.goto("/?machine=two");
  const second = await started(page);
  expect(second.start).toBe("restored");
  expect(second.report?.restore?.source).toBe("cache");
  expect(second.reseed).toBe("credited,reseeded");
  await waitForPrompt(page, 30_000);
  await page.locator("#terminal").click();
  const b = await urandom(page, "rb");
  expect(b).not.toBe(a);
  expect(seen.count("/snapshot/snapshot.bin")).toBe(1);
  expect(seen.errors).toEqual([]);
});

test("?snapshot=off cold boots and says it was asked to", async ({ page }) => {
  await page.goto("/?snapshot=off");
  const s = await started(page);
  expect(s.start).toBe("cold");
  expect(s.reason).toBe("disabled");
  expect(s.note).toContain("snapshots are turned off");
  await waitForPrompt(page);
  // The agent's channel is on a cold boot too: its `Ready` reaches the page.
  await expect(page.locator("body")).toHaveAttribute("data-agent", "ready", { timeout: 30_000 });
});

/** A copy of the snapshot, changed, in a directory the dev server serves. */
async function variant(
  name: string,
  change: (descriptor: Record<string, unknown>, snapshot: Buffer) => void,
  { rehash }: { rehash: boolean },
): Promise<string> {
  const descriptor = JSON.parse(await readFile(join(SNAPSHOT, "snapshot.json"), "utf8")) as Record<string, unknown>;
  const snapshot = Buffer.from(await readFile(join(SNAPSHOT, "snapshot.bin")));
  change(descriptor, snapshot);
  if (rehash) descriptor["sha256"] = createHash("sha256").update(snapshot).digest("hex");
  const dir = join(VARIANTS, name);
  await mkdir(dir, { recursive: true });
  await writeFile(join(dir, "snapshot.json"), JSON.stringify(descriptor));
  await writeFile(join(dir, "snapshot.bin"), snapshot);
  return `/snapshot-variants/${name}/snapshot.json`;
}

const CASES: {
  name: string;
  reason: string;
  note: RegExp;
  /** The snapshot file is fetched and the restore attempted (so the machine is discarded and remade). */
  restored?: boolean;
  make: () => Promise<string>;
}[] = [
  {
    name: "identity-in-the-descriptor",
    reason: "identity",
    note: /another build of the emulator/,
    make: () => variant("identity-descriptor", (d) => void (d["identity"] = "0123456789abcdef"), { rehash: false }),
  },
  {
    name: "identity-in-the-file",
    reason: "identity",
    note: /another build of the emulator/,
    restored: true,
    // The descriptor is honest about the file's hash, so the Rust decoder is
    // what refuses it: byte 16 starts the emulator identity in the header.
    make: () => variant("identity-file", (_, s) => void (s[16] = s[16]! ^ 1), { rehash: true }),
  },
  {
    name: "another-disk",
    reason: "disk",
    note: /another root disk/,
    make: () =>
      variant(
        "disk",
        (d) => void ((d["disks"] as { id: string }[])[0]!.id = "0".repeat(64)),
        { rehash: false },
      ),
  },
  {
    name: "another-ram-size",
    reason: "ram",
    note: /MiB of RAM/,
    make: () => variant("ram", (d) => void (d["ramMiB"] = 128), { rehash: false }),
  },
  {
    name: "bytes-that-fail-the-checksum",
    reason: "damaged",
    note: /snapshot is damaged/,
    make: () => variant("damaged-hash", (_, s) => void (s[s.length >> 1] = s[s.length >> 1]! ^ 0xff), { rehash: false }),
  },
  {
    name: "bytes-damaged-behind-an-honest-hash",
    reason: "damaged",
    note: /snapshot is damaged/,
    restored: true,
    // The container's own checksums are what find this one.
    make: () => variant("damaged-file", (_, s) => void (s[s.length >> 1] = s[s.length >> 1]! ^ 0xff), { rehash: true }),
  },
  {
    name: "a-descriptor-with-no-snapshot",
    reason: "unavailable",
    note: /no snapshot is published/,
    make: async () => {
      // The descriptor points at a file that is not there.
      const url = await variant("missing", () => undefined, { rehash: false });
      await rm(join(VARIANTS, "missing", "snapshot.bin"));
      return url;
    },
  },
];

for (const c of CASES) {
  test(`falls back to a cold boot when it is ${c.name}, and says why`, async ({ page }) => {
    const seen = watch(page);
    const url = await c.make();
    await page.goto(`/?snapshot=${encodeURIComponent(url)}`);
    const s = await started(page);
    expect(s.start).toBe("cold");
    expect(s.reason).toBe(c.reason);
    expect(s.note).toMatch(c.note);
    expect(s.overlayState).toBe("empty");
    // A snapshot that cannot be restored is not downloaded if the descriptor
    // already says so.
    if (!c.restored && c.reason !== "damaged" && c.reason !== "unavailable") {
      expect(seen.count("/snapshot-variants/")).toBe(1);
    }
    // The machine that comes up is a clean one, whatever happened to the
    // discarded one: it boots to a shell and runs a command.
    await waitForPrompt(page);
    await page.locator("#terminal").click();
    const lines = await run(page, "uname -m; echo f-$((6*7))", "f-42");
    expect(lines).toContain("riscv64");
    expect((await screenLines(page)).some((l) => l.includes("Linux version"))).toBe(true);
    expect(seen.errors).toEqual([]);
  });
}

test("a page that dies after importing the snapshot leaves an overlay that restores again, or boots clean", async ({
  page,
}) => {
  const seen = watch(page);
  // The page is closed right after the import, before the guest runs.
  await page.goto("/?stopafterrestore=1");
  await expect(page.locator("body")).toHaveAttribute("data-state", "error", { timeout: 60_000 });
  await expect.poll(async () => (await screenLines(page)).join("\n")).toContain("stopped after the restore");

  // The overlay holds the import and says it is the host's: a restore goes
  // ahead over it...
  await page.goto("/");
  const again = await started(page);
  expect(again.start).toBe("restored");
  expect(again.overlayState).toBe("imported");
  await waitForPrompt(page, 30_000);

  // ...and so does a cold boot, which first empties it.
  await page.goto("/?stopafterrestore=1&machine=other");
  await expect(page.locator("body")).toHaveAttribute("data-state", "error", { timeout: 60_000 });
  await page.goto("/?snapshot=off&machine=other");
  const cold = await started(page);
  expect(cold.start).toBe("cold");
  expect(cold.overlayState).toBe("imported");
  await waitForPrompt(page);
  // The cold boot started from the base image, so its overlay holds only
  // what it wrote itself (a snapshot's import holds 21 blocks; a boot's own
  // overlay is the same blocks again, but the page says it started clean).
  await expect(page.locator("#notice")).toHaveText("");
  expect(seen.errors).toEqual([]);
});

test("a leftover 'used' record on an empty overlay does not hide the restored guest's writes", async ({ page }) => {
  // The record says U and the overlay has no blocks: what a new root disk
  // (the overlay emptied as a new image) or a crash between the record and
  // the first block leaves behind. A cached "already marked" flag would let
  // the restored guest write unrecorded, and the next load would restore over
  // its changes.
  const seen = watch(page);
  await page.goto("/no-such-page");
  await page.evaluate(async () => {
    let dir = await navigator.storage.getDirectory();
    for (const name of ["rvpod", "machines", "default"]) dir = await dir.getDirectoryHandle(name, { create: true });
    const file = await dir.getFileHandle("rootfs.overlay.state", { create: true });
    const out = await file.createWritable();
    await out.write(new Uint8Array([0x55]));
    await out.close();
  });
  await page.goto("/");
  const first = await started(page);
  expect(first.start).toBe("restored");
  expect(first.overlayState).toBe("empty");
  await waitForPrompt(page, 30_000);
  await page.locator("#terminal").click();
  await run(page, "echo mine > /root/mine.txt; sync; echo synced-$((6*7))", "synced-42");

  await page.reload();
  const second = await started(page);
  expect(second.start).toBe("cold");
  expect(second.reason).toBe("overlay-in-use");
  await waitForPrompt(page);
  await page.locator("#terminal").click();
  expect(await run(page, "cat /root/mine.txt; echo m-$((6*7))", "m-42")).toContain("mine");
  expect(seen.errors).toEqual([]);
});

test("a failed reseed after the guest has written leaves nothing behind: cold boot, over an emptied overlay", async ({ page }) => {
  const seen = watch(page);
  await page.goto("/?reseedfail=1");
  const s = await started(page);
  expect(s.start).toBe("cold");
  expect(s.reason).toBe("reseed-failed");
  expect(s.note).toContain("could not be reseeded");
  // The guest's writes before the reseed were the host's: they were in the
  // overlay, which was emptied before the cold boot.
  expect(s.report?.discardedBytes ?? 0).toBeGreaterThan(0);
  await waitForPrompt(page);
  await page.locator("#terminal").click();
  // The file the failed guest wrote is not on the disk the cold boot got.
  const lines = await run(page, "ls /host-phase; echo h-$((6*7))", "h-42");
  expect(lines.some((l) => l.includes("No such file"))).toBe(true);
  expect(seen.errors).toEqual([]);
});

test("a trap in the wasm during the restore starts a fresh worker that cold boots and says why", async ({ page }) => {
  const seen = watch(page);
  await page.goto("/?traprestore=1");
  const s = await started(page);
  expect(s.start).toBe("cold");
  expect(s.reason).toBe("restore-failed");
  expect(s.note).toContain("failed while restoring");
  // The restore had imported the overlay: the cold boot emptied it.
  expect(s.report?.discardedBytes ?? 0).toBeGreaterThan(0);
  await waitForPrompt(page);
  await page.locator("#terminal").click();
  expect(await run(page, "uname -m; echo t-$((6*7))", "t-42")).toContain("riscv64");
  expect(seen.errors).toEqual([]);
});

test("a deployed origin ignores the address's assets and test hooks", async ({ page }, info) => {
  // `*.localhost` resolves to this machine in the engines, but is not one of
  // the names the page takes for a development host, so this is a deployment.
  const base = new URL(String(info.project.use.baseURL));
  const url = `http://rvpod.localhost:${base.port}/?base=http://attacker.invalid/x/&kernel=http://attacker.invalid/Image&crash=1&ram=64&reseedfail=1&machine=elsewhere&snapshot=off`;
  const seen = watch(page);
  await page.goto(url).catch(() => undefined);
  test.skip(!page.url().startsWith("http://rvpod.localhost"), "this engine does not resolve *.localhost");
  await expect(page.locator("body")).toHaveAttribute("data-params", "deployed");
  const ignored = await page.locator("body").getAttribute("data-params-ignored");
  for (const name of ["base", "kernel", "crash", "ram", "reseedfail", "machine"]) expect(ignored).toContain(name);
  expect(ignored).not.toContain("snapshot");
  // ?snapshot=off is the one that is read: the machine cold boots, from the
  // page's own assets, at the default RAM, and no hook crashed it.
  const s = await started(page);
  expect(s.start).toBe("cold");
  expect(s.reason).toBe("disabled");
  await waitForPrompt(page);
  expect(seen.requests.filter((u) => u.includes("attacker.invalid") && !u.startsWith("http://rvpod.localhost"))).toEqual([]);
  expect(seen.errors).toEqual([]);
});

test("an idle session stays pristine: after 30 s unattended a reload still restores", async ({ page }, info) => {
  test.setTimeout(180_000);
  await page.goto("/");
  expect((await started(page)).start).toBe("restored");
  await waitForPrompt(page, 30_000);
  await page.locator("#terminal").click();
  // Only reading: the guest's root is mounted noatime, so running `ls` and
  // `cat` is not a write.
  const mounts = await run(page, "grep ' / ' /proc/mounts | grep -c noatime; echo a-$((6*7))", "a-42");
  expect(mounts).toContain("1");
  await page.waitForTimeout(30_000);
  await page.reload();
  const again = await started(page);
  console.log(`[idle ${info.project.name}] reload after 30 s idle: ${again.start} (${again.reason || "ok"}), overlay ${again.overlayState}`);
  expect(again.start).toBe("restored");
  expect(again.overlayState).toBe("imported");
});
