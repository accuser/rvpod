import { expect, test, type Page } from "@playwright/test";

import type { Terminal } from "@xterm/xterm";

/** The text of the terminal's buffer, one string per line. */
async function screenLines(page: Page): Promise<string[]> {
  return page.evaluate(() => {
    const term = (window as unknown as { rvpodDemo: { term: Terminal } }).rvpodDemo.term;
    const buffer = term.buffer.active;
    const lines: string[] = [];
    for (let row = 0; row < buffer.length; row++) {
      lines.push(buffer.getLine(row)?.translateToString(true) ?? "");
    }
    return lines;
  });
}

/** Boots to the prompt, types `uname -m` and checks the answer and the page's status. */
async function bootAndRunUname(
  page: Page,
  url: string | undefined,
  label: string,
  isolated: boolean,
): Promise<void> {
  const warnings: string[] = [];
  page.on("console", (message) => {
    if (message.type() === "warning") warnings.push(message.text());
  });
  page.on("pageerror", (error) => {
    throw error;
  });

  const loaded = Date.now();
  await page.goto(url ?? "/");
  expect(await page.evaluate(() => crossOriginIsolated)).toBe(isolated);

  // The init script's prompt is `rvpod# `.
  await expect
    .poll(async () => (await screenLines(page)).some((line) => line.startsWith("rvpod# ")), {
      message: "the shell prompt",
      timeout: 200_000,
      intervals: [250],
    })
    .toBe(true);
  const bootSeconds = (Date.now() - loaded) / 1000;

  // Which path the console took is part of what is being tested.
  await expect(page.locator("body")).toHaveAttribute(
    "data-transport",
    isolated ? "rings" : "messages",
  );
  expect(warnings.some((text) => text.includes("not cross-origin isolated"))).toBe(!isolated);

  await page.locator("#terminal").click();

  // Input latency: the guest is idle, and each keystroke must wake it and
  // echo promptly. A lost wake-up shows as a character that waits for the
  // next one.
  let typed = "";
  for (const key of "abcde") {
    await page.keyboard.type(key);
    typed += key;
    await expect
      .poll(async () => (await screenLines(page)).includes(`rvpod# ${typed}`), {
        message: `${typed} echoing`,
        timeout: 500,
        intervals: [20],
      })
      .toBe(true);
    await page.waitForTimeout(300);
  }
  await page.keyboard.press("Control+u"); // clear the line

  await page.keyboard.type("uname -m\n");
  // The answer is a line of its own; the echoed command is `rvpod# uname -m`.
  await expect
    .poll(async () => (await screenLines(page)).includes("riscv64"), {
      message: "uname -m printing riscv64",
      timeout: 30_000,
    })
    .toBe(true);

  // The page's MIPS figure comes from the worker's counters.
  await expect
    .poll(async () => Number(await page.locator("body").getAttribute("data-mips")), {
      message: "a MIPS figure",
    })
    .toBeGreaterThan(0);
  const mips = await page.locator("#mips").textContent();

  // A guest shutdown reaches the page as a stopped machine.
  await page.keyboard.type("poweroff -f\n");
  await expect(page.locator("body")).toHaveAttribute("data-state", "stopped", { timeout: 30_000 });

  console.log(`[${label}] shell after ${bootSeconds.toFixed(1)} s; ${mips}`);
}

test("boots the initramfs to a busybox shell and runs uname -m", async ({ page, baseURL }, info) => {
  await bootAndRunUname(page, baseURL, info.project.name, info.project.name === "chromium-isolated");
});

// Firefox has no Atomics.waitAsync: the worker then sleeps with setTimeout and
// the page wakes it with a message. Chromium can exercise that path too.
test("boots and takes input without Atomics.waitAsync", async ({ page, baseURL }, info) => {
  test.skip(info.project.name !== "chromium-isolated", "needs the rings");
  await bootAndRunUname(page, `${baseURL}/?waitasync=off`, "no waitAsync", true);
});
