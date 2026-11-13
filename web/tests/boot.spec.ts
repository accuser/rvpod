import { expect, test, type Page } from "./fixtures.ts";

import { screenLines } from "./helpers.ts";

/** Boots to the prompt, types `uname -m` and checks the answer and the page's status. */
async function bootAndRunUname(
  page: Page,
  url: string | undefined,
  label: string,
  isolated: boolean,
  timedWaits?: "waitasync" | "fallback",
): Promise<void> {
  const warnings: string[] = [];
  page.on("console", (message) => {
    if (message.type() === "warning") warnings.push(message.text());
  });
  const pageErrors: string[] = [];
  page.on("pageerror", (error) => pageErrors.push(String(error)));

  const loaded = Date.now();
  await page.goto(url ?? "/?boot=initramfs");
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

  // The early boot log (SBI earlycon) ends lines with a bare "\n". Without
  // the terminal's `convertEol` it staircases across the screen, so a line
  // would start with spaces instead of at column 0.
  const earlyLine = (await screenLines(page)).find((line) => line.includes("Unpacking initramfs"));
  expect(earlyLine, "the early boot log").toBeDefined();
  expect(earlyLine).toMatch(/^\[/);

  // Which path the console took is part of what is being tested.
  await expect(page.locator("body")).toHaveAttribute(
    "data-transport",
    isolated ? "rings" : "messages",
  );
  expect(warnings.some((text) => text.includes("not cross-origin isolated"))).toBe(!isolated);

  await page.locator("#terminal").click();

  // The page must report what the worker's start-up probe chose. Which verdict
  // an engine gets is not asserted here, because a probe that sees a healthy
  // `waitAsync` stumble under load (or a flaky one pass by luck) is not a bug:
  // the echo checks below guard the symptom either way. Drift is caught
  // elsewhere: the probe's unit tests check that a misbehaving `waitAsync` is
  // detected; the test below runs the probe repeatedly in Chromium and Firefox,
  // where it must pass at least once; and the benchmark's report flags a
  // `fallback` there. The verdict is recorded so any drift stays visible. Only
  // a run with `waitAsync` removed has a verdict that is certain.
  if (isolated) {
    const body = page.locator("body");
    await expect(body).toHaveAttribute("data-timed-waits", timedWaits ?? /^(waitasync|fallback)$/, {
      timeout: 10_000,
    });
    const verdict = await body.getAttribute("data-timed-waits");
    test.info().annotations.push({ type: "timed-waits", description: `${label}: ${verdict}` });
    console.log(`[${label}] timed waits: ${verdict}`);
  }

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

  // A burst of output, well over the 256 KiB the ring and the message window
  // hold, must get through (the guest is paused while the page catches up)
  // and leave the shell responsive.
  await page.keyboard.type("head -c 400000 /dev/zero | base64; echo done-$((6*7))\n");
  await expect
    .poll(async () => (await screenLines(page)).includes("done-42"), {
      message: "the burst finishing",
      timeout: 90_000,
    })
    .toBe(true);

  // A guest shutdown reaches the page as a stopped machine.
  await page.keyboard.type("poweroff -f\n");
  await expect(page.locator("body")).toHaveAttribute("data-state", "stopped", { timeout: 30_000 });

  expect(pageErrors).toEqual([]);

  console.log(`[${label}] shell after ${bootSeconds.toFixed(1)} s; ${mips}`);
}

test("boots the initramfs to a busybox shell and runs uname -m", async ({ page, baseURL }, info) => {
  await bootAndRunUname(page, `${baseURL}/?boot=initramfs`, info.project.name,
    !info.project.name.includes("not-isolated"),
  );
});

// Where `Atomics.waitAsync` is missing (older Firefox) or cannot time out
// (WebKit), the worker sleeps with setTimeout and the page wakes it with a
// message. This takes that path in every engine, whatever it has natively.
test("boots and takes input without Atomics.waitAsync", async ({ page, baseURL }, info) => {
  test.skip(info.project.name.includes("not-isolated"), "needs the rings");
  await bootAndRunUname(page, `${baseURL}/?waitasync=off&boot=initramfs`, "no waitAsync", true, "fallback");
});

// A panic in the machine is a wasm trap. The page must say so and stop,
// rather than hang on a frozen terminal.
test("reports a crashed machine instead of hanging", async ({ page, baseURL }, info) => {
  const pageErrors: string[] = [];
  page.on("pageerror", (error) => pageErrors.push(String(error)));
  await page.goto(`${baseURL}/?crash=1&boot=initramfs`);
  await expect(page.locator("body")).toHaveAttribute("data-state", "error", { timeout: 60_000 });
  await expect
    .poll(async () => (await screenLines(page)).join("\n"), { timeout: 5_000 })
    .toContain("the machine crashed");
  // Rust's panic message comes through, not a bare "unreachable".
  expect(await page.locator("#terminal").innerText()).toContain("panic requested by the test hook");
  expect(pageErrors, `[${info.project.name}]`).toEqual([]);
});

// A probe that always said `fallback` would pass every other test (the
// fallback works) and quietly cost the idle guest its efficient sleeps. In a
// healthy engine one pass in several tries is certain, so this runs the probe
// in the page five times and needs one. WebKit is left out: its verdict is not
// asserted, because its `waitAsync` is the broken one.
test("the timed-wait probe passes in a healthy engine", async ({ page, baseURL }, info) => {
  test.skip(info.project.name.includes("not-isolated"), "needs shared memory");
  test.skip(info.project.name.startsWith("webkit"), "WebKit's waitAsync timeouts are not reliable");
  await page.goto(`${baseURL}/?boot=initramfs`);
  await page.waitForFunction(() => (window as unknown as { rvpodDemo?: unknown }).rvpodDemo !== undefined);
  const results = await page.evaluate(async () => {
    const demo = (window as unknown as { rvpodDemo: { probeTimedWaits(): Promise<boolean> } }).rvpodDemo;
    const out: boolean[] = [];
    for (let i = 0; i < 5; i++) out.push(await demo.probeTimedWaits());
    return out;
  });
  info.annotations.push({ type: "probe-passes", description: `${info.project.name}: ${results.join(",")}` });
  console.log(`[${info.project.name}] probe in the page: ${results.join(", ")}`);
  expect(results, "at least one of five probes passes").toContain(true);
});
