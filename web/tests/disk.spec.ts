import { expect, test, type Page } from "@playwright/test";

import { counters, run, screenLines, waitForPrompt } from "./helpers.ts";

// These tests boot Alpine from its root disk: chunks fetched on demand from
// the dev server, verified, cached in OPFS, with the guest's writes in an
// overlay there. Each test gets a fresh browser context, so its OPFS is its own.

/** Every test but the first needs only one of the two servers. */
test.beforeEach(({}, info) => {
  test.skip(
    info.project.name !== "chromium-isolated" && !info.title.startsWith("boots Alpine"),
    "one project is enough",
  );
});

const CONTENT = "hello from rvpod 5b";

/** Boots a page from the disk and returns the seconds it took to reach a prompt. */
async function boot(page: Page, url = "/"): Promise<number> {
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

  const c = await counters(page);
  // Some of the image was fetched, but far from all: most is zero or unread.
  expect(c.fetched).toBeGreaterThan(0);
  expect(c.fetched).toBe(chunkRequests.length);
  expect(await page.locator("#disk").textContent()).toMatch(/\d+ fetched .* \d+\/\d+ cached/);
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

  await page.locator("#reset").click();
  await waitForPrompt(page);
  await expect(page.locator("#notice")).toContainText("clean base image");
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
  await page.goto("/");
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
  await other.goto("/");
  await expect(other.locator("body")).toHaveAttribute("data-state", "error", { timeout: 30_000 });
  await expect
    .poll(async () => (await screenLines(other)).join("\n"))
    .toContain("open in another tab");
  await other.close();

  // The first tab is undisturbed.
  const lines = await run(page, "echo still-$((6*7))", "still-42");
  expect(lines).toContain("still-42");
});
