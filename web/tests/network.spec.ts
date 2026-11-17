import { expect, test, type Page } from "./fixtures.ts";
import { run, screenLines, waitForPrompt } from "./helpers.ts";
import { BIG_SHA256, SMALL, TEST_NAME } from "../relay-dev.mjs";

// The guest's network, end to end in a browser: Alpine's `wget` and resolver,
// the kernel's TCP, virtio-net, the stack in the wasm, the WebSocket, the
// Worker's own relay session (relay-dev.mjs, which is that code) and a far end
// that is the dev server itself. No internet: the live site's own tests are in
// deploy-tests/. The page is told the test name with `?netallow=` (a
// development page only).

test.beforeEach(({}, info) => {
  test.skip(info.project.name.includes("not-isolated"), "one project per engine is enough");
});

const ALLOW = `netallow=${TEST_NAME}:80`;

async function ready(page: Page, url: string): Promise<void> {
  await page.goto(url);
  await waitForPrompt(page);
  await page.locator("#terminal").click();
}

/** Waits for the indicator to say the relay is up. */
async function networkUp(page: Page): Promise<void> {
  await expect(page.locator("body")).toHaveAttribute("data-network", "up", { timeout: 60_000 });
  await expect(page.locator("#network")).toHaveText("on");
}

test("the guest fetches from a far end through the relay, a small file and one of several windows", async ({ page }) => {
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(String(error)));
  await ready(page, `/?${ALLOW}`);
  await networkUp(page);

  const small = await run(page, `wget -qO- http://${TEST_NAME}/nettest/hello.txt; echo w-$((6*7))`, "w-42");
  expect(small).toContain(SMALL.trim());

  // 3 MiB is many times the protocol's 64 KiB window, so this is flow control
  // working in both directions, in a browser.
  const big = await run(
    page,
    `wget -qO- http://${TEST_NAME}/nettest/big | sha256sum | cut -d' ' -f1; echo b-$((6*7))`,
    "b-42",
    120_000,
  );
  expect(big).toContain(BIG_SHA256);
  expect(errors).toEqual([]);
});

test("what is not allowed is refused at once: another name, an address, another port", async ({ page }) => {
  await ready(page, `/?${ALLOW}`);
  await networkUp(page);

  // Not on the list: the guest's own lookup fails.
  let lines = await run(page, "wget -T 15 -qO- http://example.org/ 2>&1; echo n-$((6*7))", "n-42");
  expect(lines.some((line) => /bad address/i.test(line))).toBe(true);
  // An address, whatever it is: reset, not connected.
  lines = await run(page, "wget -T 15 -qO- http://93.184.216.34/ 2>&1; echo a-$((6*7))", "a-42", 90_000);
  expect(lines.join("\n")).not.toContain("Example Domain");
  // An allowed name on a port that is not.
  lines = await run(page, `wget -T 15 -qO- http://${TEST_NAME}:8080/ 2>&1; echo p-$((6*7))`, "p-42", 90_000);
  expect(lines.join("\n")).not.toContain(SMALL.trim());
});

test("a cold boot gets the network too, and the guest's clock is today's", async ({ page }) => {
  await ready(page, `/?snapshot=off&${ALLOW}`);
  await networkUp(page);
  const year = String(new Date().getUTCFullYear());
  // The clock is set by the agent shortly after it is up: TLS refuses a certificate from the future.
  await expect
    .poll(
      async () => {
        await page.keyboard.type("echo y-$(date -u +%Y)\n");
        return (await screenLines(page)).includes(`y-${year}`);
      },
      { message: `the guest's year being ${year}`, timeout: 60_000, intervals: [2000] },
    )
    .toBe(true);
  const small = await run(page, `wget -qO- http://${TEST_NAME}/nettest/hello.txt; echo c-$((6*7))`, "c-42");
  expect(small).toContain(SMALL.trim());
});

test("?network=off leaves the guest without one, and the page never asks the relay", async ({ page }) => {
  const asked: string[] = [];
  page.on("request", (request) => {
    if (request.url().includes("/relay")) asked.push(request.url());
  });
  await ready(page, `/?network=off&${ALLOW}`);
  await expect(page.locator("body")).toHaveAttribute("data-network", "off");
  await expect(page.locator("#network")).toHaveText("off");
  // The interface is there, and nothing answers: the lookup fails at once.
  const lines = await run(page, `wget -T 15 -qO- http://${TEST_NAME}/nettest/hello.txt 2>&1; echo o-$((6*7))`, "o-42");
  expect(lines.join("\n")).not.toContain(SMALL.trim());
  expect(asked).toEqual([]);
});
