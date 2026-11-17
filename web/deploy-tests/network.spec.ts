import { appendFileSync } from "node:fs";

import { expect, test } from "../tests/fixtures.ts";
import { run, waitForPrompt } from "../tests/helpers.ts";

// Phase 8's exit criterion, on the live site: `git clone` and `pip install`
// succeed in the browser, through the Worker's relay, to the real PyPI and
// GitHub. The guest's own TLS, resolver, TCP and tools; nothing is mocked.
//
// It uses the Alpine shell, not the Python container: a container has its own
// network namespace with only a loopback interface (see "Networking" in the
// README), so `pip` inside it has no network. Alpine's own `apk` (also through
// the relay, from dl-cdn.alpinelinux.org) brings `git` and `pip`, because the
// root disk carries neither. That makes this a test of all three allowed
// destinations at once, and it is slow: emulated RISC-V doing TLS and
// installing packages takes minutes, hence the generous bounds.
//
// It is its own job after the deploy's smoke test (`deploy.yml`), and is not a
// reason to roll a release back: a PyPI or GitHub outage is not the release's
// fault, and a missing relay key is a configuration step, not a bad deploy.

const MINUTE = 60_000;

function note(markdown: string): void {
  console.log(markdown);
  const summary = process.env.GITHUB_STEP_SUMMARY;
  if (summary) appendFileSync(summary, `${markdown}\n`);
}

test("the guest installs a package with pip and clones a repository with git, through the relay", async ({ page }) => {
  test.setTimeout(35 * MINUTE);
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(String(error)));

  await page.goto("/");
  await waitForPrompt(page, 5 * MINUTE);
  await page.locator("#terminal").click();
  // Not "unavailable": that is the relay having no key (`RELAY_TOKEN_KEY` on the
  // production environment), which is the one thing to configure for this to work.
  await expect(page.locator("body"), "the guest's network, which needs the relay's key").toHaveAttribute("data-network", "up", {
    timeout: MINUTE,
  });

  const timed = async (what: string, command: string, marker: string, timeout: number) => {
    const begun = Date.now();
    const lines = await run(page, command, marker, timeout);
    note(`- ${what}: ${((Date.now() - begun) / 1000).toFixed(0)} s`);
    return lines;
  };

  // The guest's clock must be right before TLS (set by the agent once it is up).
  await expect
    .poll(
      async () => {
        await page.keyboard.type("echo y-$(date -u +%Y)\n");
        return (await run(page, "true; echo z-$((6*7))", "z-42", 20_000)).includes(`y-${new Date().getUTCFullYear()}`);
      },
      { message: "the guest's clock", timeout: 2 * MINUTE, intervals: [3000] },
    )
    .toBe(true);

  note("### Networking on the live site");
  await timed("apk update, from dl-cdn.alpinelinux.org", "apk update >/dev/null 2>&1; echo u-$?-$((6*7))", "u-0-42", 8 * MINUTE);
  await timed("apk add git py3-pip", "apk add --no-progress git py3-pip >/dev/null 2>&1; echo a-$?-$((6*7))", "a-0-42", 15 * MINUTE);

  const cloned = await timed(
    "git clone --depth 1 https://github.com/octocat/Hello-World",
    "cd /tmp && git clone --depth 1 https://github.com/octocat/Hello-World 2>&1 | tail -1; cat Hello-World/README; echo g-$((6*7))",
    "g-42",
    8 * MINUTE,
  );
  expect(cloned, "the cloned file's content").toContain("Hello World!");

  const installed = await timed(
    "pip install six, from pypi.org and files.pythonhosted.org",
    "pip install --break-system-packages --no-cache-dir --root-user-action=ignore -q six 2>&1 | tail -2; python3 -c 'import six; print(\"six-\" + six.__version__[:1])'; echo p-$((6*7))",
    "p-42",
    10 * MINUTE,
  );
  expect(installed, "six imported after pip installed it").toContain("six-1");
  expect(errors).toEqual([]);
});
