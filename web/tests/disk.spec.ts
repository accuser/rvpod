import { webkit } from "@playwright/test";

import { expect, test, type Page } from "./fixtures.ts";
import { counters, run, screenLines, waitForPrompt } from "./helpers.ts";

// These tests boot Alpine from its root disk: chunks fetched on demand from
// the dev server, verified, cached in OPFS, with the guest's writes in an
// overlay there. Each test gets a fresh browser context, so its OPFS is its own.

/** Every test but the first needs only one of the two servers. */
test.beforeEach(({}, info) => {
  test.skip(
    info.project.name.includes("not-isolated") && !info.title.startsWith("boots Alpine"),
    "one project is enough",
  );
});

const CONTENT = "hello from rvpod 5b";

/**
 * These tests are about the cold boot from the disk, so they ask for one:
 * with a snapshot built, a fresh machine would restore it instead. The
 * snapshot's own tests are in `snapshot.spec.ts`.
 */
const COLD = "/?snapshot=off";

/** Boots a page from the disk and returns the seconds it took to reach a prompt. */
async function boot(page: Page, url = COLD): Promise<number> {
  const begun = Date.now();
  await page.goto(url);
  await expect(page.locator("body")).toHaveAttribute("data-boot", "disk");
  await waitForPrompt(page);
  return (Date.now() - begun) / 1000;
}

/** Chunk requests the page makes to the server. */
function watchChunkRequests(page: Page): string[] {
  const urls: string[] = [];
  page.on("request", (request) => {
    if (request.url().includes("/disk/chunks/")) urls.push(request.url());
  });
  return urls;
}

test("boots Alpine from the root disk, fetching chunks on demand", async ({ page }) => {
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(String(error)));
  const chunkRequests = watchChunkRequests(page);

  const seconds = await boot(page);
  await page.locator("#terminal").click();
  const lines = await run(page, "cat /etc/alpine-release; echo r-$((6*7))", "r-42");
  expect(lines.some((line) => /^3\.24\.\d+$/.test(line))).toBe(true);
  // Not the initramfs: the root is the disk.
  const mounts = await run(page, "grep -c '^/dev/root / ext4' /proc/mounts; echo m$((6*7))", "m42");
  expect(mounts).toContain("1");

  // First use is not news: no notice about a discarded overlay.
  await expect(page.locator("body")).toHaveAttribute("data-overlay", "created");
  await expect(page.locator("#notice")).toHaveText("");

  const c = await counters(page);
  // Some of the image was fetched, but far from all: most is zero or unread.
  expect(c.fetched).toBeGreaterThan(0);
  expect(c.fetched).toBe(chunkRequests.length);
  expect(await page.locator("#disk").textContent()).toMatch(/\d+ chunks cached \(fetched on demand\), \d+ fetched this session/);
  expect(await page.locator("#overlay").textContent()).toMatch(/\d+ KiB/);
  expect(errors).toEqual([]);
  console.log(
    `[disk cold] shell after ${seconds.toFixed(1)} s; ${c.fetched} chunks, ` +
      `${(c.bytes / 1e6).toFixed(1)} MB fetched; ${c.mips.toFixed(1)} MIPS; overlay ${c.overlay} bytes`,
  );
});

test("a file created in the guest is still there after a reload", async ({ page }) => {
  await boot(page);
  await page.locator("#terminal").click();
  await run(page, `echo '${CONTENT}' > /root/persist.txt; sync; echo synced-$((6*7))`, "synced-42");
  expect((await counters(page)).overlay).toBeGreaterThan(0);

  // Close the tab's machine without any shutdown: the guest never knew.
  await page.reload();
  await expect(page.locator("body")).toHaveAttribute("data-boot", "disk");
  await waitForPrompt(page);
  await page.locator("#terminal").click();
  const lines = await run(page, "cat /root/persist.txt; echo done-$((6*7))", "done-42");
  expect(lines).toContain(CONTENT);
});

test("the second boot is served from the OPFS cache, with no chunk requests", async ({ page }) => {
  const chunkRequests = watchChunkRequests(page);
  await boot(page);
  await page.locator("#terminal").click();
  await run(page, "cat /etc/alpine-release; echo a-$((6*7))", "a-42");
  const first = await counters(page);
  expect(first.fetched).toBeGreaterThan(0);
  // A clean shutdown. Remounting read-only checkpoints and closes ext4's
  // journal. Without it the next boot replays the journal, which reads a
  // chunk this boot never touched, and that is a fetch of its own.
  await page.keyboard.type("mount -o remount,ro / && poweroff -f\n");
  await expect(page.locator("body")).toHaveAttribute("data-state", "stopped", { timeout: 30_000 });

  chunkRequests.length = 0;
  const begun = Date.now();
  await page.reload();
  await waitForPrompt(page);
  const warmSeconds = (Date.now() - begun) / 1000;
  await page.locator("#terminal").click();
  await run(page, "cat /etc/alpine-release; echo b-$((6*7))", "b-42");

  const second = await counters(page);
  expect(second.fetched).toBe(0);
  expect(second.bytes).toBe(0);
  expect(chunkRequests).toEqual([]);
  expect(second.cached).toBeGreaterThanOrEqual(first.fetched);
  console.log(
    `[disk warm] shell after ${warmSeconds.toFixed(1)} s; ${second.cached} chunks cached, ` +
      `${second.fetched} fetched; ${second.mips.toFixed(1)} MIPS`,
  );
});

test("Reset deletes the overlay and boots a clean machine", async ({ page }) => {
  await boot(page);
  await page.locator("#terminal").click();
  await run(page, `echo '${CONTENT}' > /root/persist.txt; sync; echo synced-$((6*7))`, "synced-42");
  const before = await counters(page);
  expect(before.overlay).toBeGreaterThan(0);

  // Slow the stop down, as a busy runner does: for a while the old machine's
  // prompt is on the screen and the old terminal still takes keystrokes.
  await page.evaluate(() => {
    const vm = (window as unknown as { rvpodDemo: { vm: { stop(): Promise<void> } } }).rvpodDemo.vm;
    const stop = vm.stop.bind(vm);
    vm.stop = async () => {
      await new Promise((resolve) => setTimeout(resolve, 2500));
      return stop();
    };
  });
  await page.locator("#reset").click();
  // The old machine's prompt is still on the screen until the page has
  // stopped it and cleared the terminal, so a prompt cannot be taken to mean
  // the new boot. The notice appears only when the new machine has started.
  await expect(page.locator("#notice")).toContainText("clean base image", { timeout: 60_000 });
  await waitForPrompt(page);
  await page.locator("#terminal").click();
  const lines = await run(page, "cat /root/persist.txt; echo done-$((6*7))", "done-42");
  expect(lines.some((line) => line.includes("No such file"))).toBe(true);
  expect(lines).not.toContain(CONTENT);

  // The chunk cache is not the guest's data: it survives, so the clean
  // machine boots without fetching anything.
  const after = await counters(page);
  expect(after.fetched).toBe(0);
  expect(after.cached).toBeGreaterThan(0);

  // And it stays clean across a reload.
  await page.reload();
  await waitForPrompt(page);
  await page.locator("#terminal").click();
  const again = await run(page, "cat /root/persist.txt; echo done-$((6*7))", "done-42");
  expect(again).not.toContain(CONTENT);
});

test("a chunk that fails its SHA-256 stops the machine and is never cached", async ({ page }) => {
  let corrupted = 0;
  await page.route("**/disk/chunks/*", async (route) => {
    const response = await route.fetch();
    const body = await response.body();
    const at = body.length >> 1;
    body.writeUInt8(body.readUInt8(at) ^ 0xff, at);
    corrupted++;
    await route.fulfill({ response, body });
  });
  await page.goto(COLD);
  await expect(page.locator("body")).toHaveAttribute("data-state", "error", { timeout: 120_000 });
  await expect
    .poll(async () => (await screenLines(page)).join("\n"), { timeout: 5_000 })
    .toContain("does not match its SHA-256");
  expect(corrupted).toBeGreaterThan(0);

  // Nothing bad was cached: with an honest server the next boot works.
  await page.unroute("**/disk/chunks/*");
  await page.reload();
  await waitForPrompt(page);
  expect((await counters(page)).cached).toBeGreaterThan(0);
});

test("a second tab on the same machine says so instead of corrupting it", async ({ page, context }) => {
  await boot(page);
  await page.locator("#terminal").click();

  const other = await context.newPage();
  await other.goto(COLD);
  await expect(other.locator("body")).toHaveAttribute("data-state", "error", { timeout: 30_000 });
  await expect
    .poll(async () => (await screenLines(other)).join("\n"))
    .toContain("open in another tab");
  await other.close();

  // The first tab is undisturbed.
  const lines = await run(page, "echo still-$((6*7))", "still-42");
  expect(lines).toContain("still-42");
});

test("a damaged overlay map is reported as damaged, not as a new image", async ({ page }) => {
  await boot(page);
  await page.locator("#terminal").click();
  await run(page, "echo x > /root/x; sync; echo synced-$((6*7))", "synced-42");
  await page.keyboard.type("poweroff -f\n");
  await expect(page.locator("body")).toHaveAttribute("data-state", "stopped", { timeout: 30_000 });

  // The worker has released its files, so the page may damage the map. It
  // does so from a worker of its own: WebKit has no OPFS on the main thread,
  // and a sync handle works the same in every engine.
  await page.evaluate(async () => {
    const source = `
      onmessage = async () => {
        const root = await navigator.storage.getDirectory();
        const dir = await (await (await root.getDirectoryHandle("rvpod")).getDirectoryHandle("machines")).getDirectoryHandle("default");
        const file = await dir.getFileHandle("rootfs.overlay.map");
        const handle = await file.createSyncAccessHandle();
        handle.truncate(0);
        handle.write(new Uint8Array([1, 2, 3, 4, 5]), { at: 0 });
        handle.flush();
        handle.close();
        postMessage("done");
      };`;
    const worker = new Worker(URL.createObjectURL(new Blob([source])));
    await new Promise<void>((resolve, reject) => {
      worker.onmessage = () => resolve();
      worker.onerror = (event) => reject(new Error(event.message));
      worker.postMessage(null);
    });
    worker.terminate();
  });

  await page.reload();
  await waitForPrompt(page);
  await expect(page.locator("body")).toHaveAttribute("data-overlay", "damaged");
  await expect(page.locator("#notice")).toContainText("damaged");
  await expect(page.locator("#notice")).not.toContainText("new disk image");
});

test("a chunk fetch that stalls is abandoned and retried", async ({ page }) => {
  let stalled = 0;
  await page.route("**/disk/chunks/*", async (route) => {
    // The first request never answers; the page's timeout must notice.
    if (stalled++ === 0) return;
    await route.continue();
  });
  await page.goto(`${COLD}&fetchtimeout=2000`);
  await waitForPrompt(page);
  expect(stalled).toBeGreaterThan(1);
  expect((await counters(page)).fetched).toBeGreaterThan(0);
});

test("a server that stalls for good stops the machine with a message, not a hang", async ({ page }) => {
  await page.route("**/disk/chunks/*", () => {
    // Never answered.
  });
  await page.goto(`${COLD}&fetchtimeout=500`);
  await expect(page.locator("body")).toHaveAttribute("data-state", "error", { timeout: 60_000 });
  await expect
    .poll(async () => (await screenLines(page)).join("\n"), { timeout: 5_000 })
    .toContain("cannot fetch chunk");
});

test("what a guest flush costs in OPFS", async ({ page }) => {
  await boot(page);
  await page.locator("#terminal").click();
  const boots = await counters(page);
  const at = async () =>
    page.evaluate(() => ({
      flushes: Number(document.body.dataset.flushes),
      flushMs: Number(document.body.dataset.flushMs),
    }));
  const idle = await at();
  const guestFlushes = async (tag: string) => {
    // Field 16 of /sys/block/vda/stat is the number of flush requests the guest completed.
    const lines = await run(page, `awk '{print "f${tag}", $16}' /sys/block/vda/stat; echo g${tag}-$((6*7))`, `g${tag}-42`);
    return Number(lines.find((l) => l.startsWith(`f${tag} `))?.split(" ")[1]);
  };
  const guestBefore = await guestFlushes("a");
  // 100 appends of 4 KiB, each followed by `sync`: a journal commit and a FLUSH.
  const begun = Date.now();
  await run(page, "i=0; while [ $i -lt 100 ]; do head -c 4096 /dev/urandom >> /root/f; sync; i=$((i+1)); done; echo dd-$((6*7))", "dd-42");
  const seconds = (Date.now() - begun) / 1000;
  // The worker posts its counters between slices, and an idle guest has
  // none: a keystroke after a pause makes it post them.
  await page.waitForTimeout(700);
  await run(page, "echo s-$((6*7))", "s-42");
  await page.waitForTimeout(300);
  const after = await at();
  const guestAfter = await guestFlushes("b");
  const flushes = after.flushes - idle.flushes;
  expect(guestAfter - guestBefore).toBeGreaterThan(0);
  expect(flushes).toBeGreaterThan(0);
  console.log(`guest saw ${guestAfter - guestBefore} flush requests during the dd`);
  console.log(
    `[flush cost] boot: ${idle.flushes} flushes, ${idle.flushMs.toFixed(1)} ms (${boots.fetched} chunks fetched); ` +
      `100 x (append 4 KiB; sync): ${flushes} flushes, ${(after.flushMs - idle.flushMs).toFixed(1)} ms in OPFS ` +
      `(${((after.flushMs - idle.flushMs) / Math.max(flushes, 1)).toFixed(2)} ms each), ${seconds.toFixed(1)} s wall`,
  );
});

// WebKit's Private Browsing (and Playwright's default, ephemeral WebKit
// context) gives no OPFS: `getDirectory()` fails. The page must say so in
// words, not with "UnknownError". This needs the ephemeral context that the
// other tests avoid (see fixtures.ts), so it makes its own.
test("a private WebKit context, with no OPFS, says so instead of failing obscurely", async ({ baseURL }, info) => {
  test.skip(!info.project.name.startsWith("webkit"), "only WebKit refuses OPFS in private browsing");
  const browser = await webkit.launch();
  try {
    const page = await (await browser.newContext({ baseURL })).newPage();
    await page.goto(COLD);
    await expect(page.locator("body")).toHaveAttribute("data-state", "error", { timeout: 30_000 });
    await expect
      .poll(async () => (await screenLines(page)).join("\n"), { timeout: 5_000 })
      .toContain("would not open its private file system");
    // The way out the message names works: the initramfs needs no storage.
    await page.goto("/?boot=initramfs");
    await waitForPrompt(page);
  } finally {
    await browser.close();
  }
});

// Every engine counts a sparse file at its full length against the origin's
// quota (Chromium 539 MiB, Firefox 275 MiB after a boot, with the first
// layout, which put unit `i` at byte `i` × unit). The cache and the overlay
// now keep units in the order they arrive, so storage costs what was
// written. The image is 256 MiB; a boot should cost a few MiB.
test("storage costs what was written, not the size of the image", async ({ page }, info) => {
  await boot(page);
  await page.locator("#terminal").click();
  await run(page, "echo x > /root/x; sync; echo synced-$((6*7))", "synced-42");
  const c = await counters(page);
  expect(c.fetched).toBeGreaterThan(0);
  const usage = async () => (await page.evaluate(() => navigator.storage.estimate())).usage ?? 0;
  // The estimate is made lazily, so wait for it to notice the files.
  await expect.poll(usage, { message: "storage usage showing", timeout: 30_000 }).toBeGreaterThan(1 << 20);
  const used = await usage();
  console.log(
    `[storage ${info.project.name}] ${(used / 2 ** 20).toFixed(1)} MiB used for ${c.fetched} chunks ` +
      `and a ${(c.overlay / 1024).toFixed(0)} KiB overlay (image: 256 MiB)`,
  );
  // An absolute bound with plenty of headroom (a boot costs 3 to 7 MiB, and
  // engines pad differently), and one relative to the image: a sparse layout
  // costs the image's size, so staying under a quarter of it is the property
  // that matters, whatever an engine's padding.
  const IMAGE_BYTES = 256 << 20;
  expect(used).toBeLessThan(48 << 20);
  expect(used).toBeLessThan(IMAGE_BYTES / 4);
});
