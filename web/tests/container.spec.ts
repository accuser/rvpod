import { existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { expect, test, type Page } from "./fixtures.ts";
import { screenLines } from "./helpers.ts";

// A Python container in the browser: the page offers it beside the Alpine
// shell, the image's disk is the guest's second, read-only disk, and the
// REPL is the container's own command on a pty session of the guest's agent.
// The disk and its snapshot come from `scripts/build-image-web.sh`
// (the `web` CI job runs it). Each test has a fresh browser context, so its
// OPFS and localStorage are its own.

const here = dirname(fileURLToPath(import.meta.url));
const IMAGE = join(here, "..", "..", "target", "web", "images", "python");

test.beforeAll(() => {
  const there = existsSync(join(IMAGE, "snapshot", "snapshot.json"));
  if (!there && process.env.CI) throw new Error(`no image in ${IMAGE}: run scripts/build-image-web.sh`);
  test.skip(!there, "no image built (scripts/build-image-web.sh)");
});

/** One isolated server is enough for all but the first test. */
test.beforeEach(({}, info) => {
  test.skip(
    info.project.name.includes("not-isolated") && !info.title.startsWith("Python"),
    "one project is enough",
  );
});

/** The page's record of how the container came up. */
async function replUp(page: Page) {
  await expect(page.locator("body")).toHaveAttribute("data-container", "running", { timeout: 200_000 });
  await expect
    .poll(async () => (await screenLines(page)).some((line) => line.startsWith(">>> ")), {
      message: "the REPL's prompt",
      timeout: 200_000,
      intervals: [250],
    })
    .toBe(true);
  return page.evaluate(() => {
    const d = document.body.dataset;
    return {
      start: d.start,
      reason: d.reason,
      promptMs: d.promptMs === undefined ? undefined : Number(d.promptMs),
      note: document.getElementById("start")?.textContent ?? "",
    };
  });
}

/** Types an expression and waits for its value on a line of its own. */
async function evaluate(page: Page, expression: string, answer: string) {
  await page.keyboard.type(`${expression}\n`);
  await expect
    .poll(async () => (await screenLines(page)).includes(answer), {
      message: `${answer} after ${expression}`,
      timeout: 60_000,
      intervals: [200],
    })
    .toBe(true);
}

function watch(page: Page) {
  const errors: string[] = [];
  const requests: string[] = [];
  page.on("pageerror", (error) => errors.push(String(error)));
  page.on("request", (request) => requests.push(request.url()));
  return { errors, requests, count: (part: string) => requests.filter((u) => u.includes(part)).length };
}

test("Python from the snapshot: the REPL is already up, and 6*7 is 42", async ({ page }, info) => {
  const seen = watch(page);
  await page.goto("/?machine=python");
  const came = await replUp(page);
  expect(came.start, came.note).toBe("restored");
  await page.locator("#terminal").click();
  await evaluate(page, "6*7", "42");
  // The kernel is not fetched: the snapshot has the guest, and the REPL, up.
  expect(seen.count("/assets/Image")).toBe(0);
  expect(seen.count("/image/snapshot/snapshot.bin")).toBe(1);
  expect(seen.errors).toEqual([]);
  info.annotations.push({ type: "timing", description: `snapshot: >>> after ${Math.round(came.promptMs ?? NaN)} ms` });
  console.log(`${info.project.name}: python from snapshot, >>> after ${came.promptMs} ms`);
});

test("Python cold: the guest boots, the image is bundled and the REPL starts", async ({ page }, info) => {
  const seen = watch(page);
  await page.goto("/?machine=python&snapshot=off");
  const came = await replUp(page);
  expect(came.start).toBe("cold");
  expect(came.reason).toBe("disabled");
  // The page says what to expect, rather than leaving a blank terminal.
  expect(came.note).toContain("Python takes about two minutes");
  await page.locator("#terminal").click();
  await evaluate(page, "6*7", "42");
  expect(seen.count("/assets/Image")).toBe(1);
  // Python's files are read from the image disk, a chunk at a time, verified in Rust.
  expect(seen.count("/image/chunks/")).toBeGreaterThan(0);
  expect(seen.errors).toEqual([]);
  console.log(`${info.project.name}: python cold, >>> after ${came.promptMs} ms`);
});

test("the choice of machine is remembered, and the serial console is behind a toggle", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator("body")).toHaveAttribute("data-machine", "alpine");
  await page.selectOption("#machine", "python");
  await expect(page.locator("body")).toHaveAttribute("data-machine", "python");
  expect(await page.evaluate(() => localStorage.getItem("rvpod.machine"))).toBe("python");
  await replUp(page);
  // The serial console is hidden, and shows on request, with the guest's own shell.
  await expect(page.locator("#console-pane")).toBeHidden();
  await page.click("#console-toggle");
  await expect(page.locator("#console-pane")).toBeVisible();
  await expect
    .poll(
      () =>
        page.evaluate(() => {
          const t = (window as unknown as { rvpodDemo: { consoleTerm: import("@xterm/xterm").Terminal } }).rvpodDemo.consoleTerm;
          const b = t.buffer.active;
          let text = "";
          for (let i = 0; i < b.length; i++) text += `${b.getLine(i)?.translateToString(true) ?? ""}\n`;
          return text;
        }),
      { message: "the serial console shows the guest's shell", timeout: 60_000 },
    )
    .toContain("rvpod#");
  // And back to the Alpine shell by the same control.
  await page.selectOption("#machine", "alpine");
  await expect(page.locator("body")).toHaveAttribute("data-machine", "alpine");
  expect(await page.evaluate(() => localStorage.getItem("rvpod.machine"))).toBe("alpine");
});

test("runContainer takes arguments and an environment, after the REPL has exited", async ({ page }) => {
  await page.goto("/?machine=python");
  await replUp(page);
  await page.locator("#terminal").click();
  await page.keyboard.type("exit()\n");
  await expect(page.locator("body")).toHaveAttribute("data-container", "exited", { timeout: 60_000 });
  expect(await page.evaluate(() => document.body.dataset.containerStatus)).toBe("0");
  // The API, from the page's own machine: a command of our own, and a variable.
  const out = await page.evaluate(async () => {
    const demo = (window as unknown as { rvpodDemo: { vm: import("../src/vm.ts").RvpodVm } }).rvpodDemo;
    const session = await demo.vm.runContainer({
      image: "python",
      args: ["python3", "-c", "import os; print('got', os.environ['GREETING'], 6 * 7)"],
      entrypoint: true,
      env: { GREETING: "hello" },
    });
    const text: string[] = [];
    const decoder = new TextDecoder();
    session.onData((data) => text.push(decoder.decode(data)));
    const status = await session.exited;
    return { status, text: text.join("") };
  });
  expect(out.status).toBe(0);
  expect(out.text).toContain("got hello 42");
});

type Demo = { rvpodDemo: { vm: import("../src/vm.ts").RvpodVm } };

/**
 * The first thing a user of the API will try: the machine comes up from the
 * snapshot with the REPL already running, and the first `runContainer` asks for
 * a command of its own. The REPL is killed, its bundle taken apart (the guest's
 * `rvpod-image-bundle` waits for the mounts to be free) and made again with the
 * command and environment, and the new container runs. The REPL is not exited
 * first, as the test above does. Then the image's own command runs again on
 * the same machine, on a bundle made a second time over.
 */
test("runContainer with a command and an environment, as the first request of a restored machine", async ({ page }) => {
  test.setTimeout(300_000);
  const seen = watch(page);
  await page.goto("/?machine=python&run=manual");
  const first = await page.evaluate(async () => {
    const demo = (window as unknown as Demo).rvpodDemo;
    const session = await demo.vm.runContainer({
      image: "python",
      args: ["python3", "-c", "import os; print('got', os.environ['GREETING'], 6 * 7)"],
      entrypoint: true,
      env: { GREETING: "hello" },
    });
    const text: string[] = [];
    const decoder = new TextDecoder();
    session.onData((data) => text.push(decoder.decode(data)));
    const status = await session.exited;
    return { status, text: text.join("") };
  });
  expect(first.text).toContain("got hello 42");
  expect(first.status).toBe(0);
  // It was the snapshot's machine, not a cold boot.
  expect(await page.evaluate(() => document.body.dataset.start)).toBe("restored");
  expect(seen.count("/assets/Image")).toBe(0);

  // And again, on the same machine: the bundle is made over the one before
  // it, with another command and variable, and the old container is gone.
  const second = await page.evaluate(async () => {
    const demo = (window as unknown as Demo).rvpodDemo;
    const session = await demo.vm.runContainer({
      image: "python",
      args: ["python3", "-c", "import os; print(os.environ['GREETING'] + '!')"],
      env: { GREETING: "again" },
    });
    const text: string[] = [];
    const decoder = new TextDecoder();
    session.onData((data) => text.push(decoder.decode(data)));
    const status = await session.exited;
    return { status, text: text.join("") };
  });
  expect(second.text).toContain("again!");
  expect(second.status).toBe(0);
  expect(seen.errors).toEqual([]);
});

test("runContainer refuses what the guest could not take, before it starts anything", async ({ page }) => {
  await page.goto("/?machine=python&run=manual");
  const refusals = await page.evaluate(async () => {
    const vm = (window as unknown as Demo).rvpodDemo.vm;
    const attempts: Array<Parameters<typeof vm.runContainer>[0]> = [
      { image: "python", args: ["python3", "-c", "a\0b"] },
      { image: "python", entrypoint: true },
      { image: "python", entrypoint: true, args: [] },
      { image: "python", rows: 0 },
      { image: "python", cols: 70000 },
      { image: "python", rows: 24.5 },
      { image: "python", env: { "A B": "1" } },
    ];
    const said: string[] = [];
    for (const options of attempts) {
      try {
        await vm.runContainer(options);
        said.push("started");
      } catch (error) {
        said.push(String(error));
      }
    }
    return said;
  });
  expect(refusals[0]).toContain("NUL");
  expect(refusals[1]).toContain("entrypoint needs args");
  expect(refusals[2]).toContain("entrypoint needs args");
  expect(refusals[3]).toContain("rows must be");
  expect(refusals[4]).toContain("cols must be");
  expect(refusals[5]).toContain("rows must be");
  expect(refusals[6]).toContain("cannot be set");
});

test("a container on a machine started with another image is refused, with the reason", async ({ page }) => {
  await page.goto("/?machine=python");
  await replUp(page);
  const message = await page.evaluate(async () => {
    const demo = (window as unknown as { rvpodDemo: { vm: import("../src/vm.ts").RvpodVm } }).rvpodDemo;
    try {
      await demo.vm.runContainer({ image: "ruby" });
      return "no error";
    } catch (error) {
      return String(error);
    }
  });
  expect(message).toContain('no image called "ruby"');
  // One container at a time.
  const second = await page.evaluate(async () => {
    const demo = (window as unknown as { rvpodDemo: { vm: import("../src/vm.ts").RvpodVm } }).rvpodDemo;
    try {
      await demo.vm.runContainer({ image: "python" });
      return "no error";
    } catch (error) {
      return String(error);
    }
  });
  expect(second).toContain("already running");
});
