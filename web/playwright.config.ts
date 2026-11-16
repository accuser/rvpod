import { defineConfig } from "@playwright/test";

/** The dev server, in the two modes the smoke test covers. */
const ISOLATED_PORT = 4173;
const PLAIN_PORT = 4174;

const ENGINES = ["chromium", "firefox", "webkit"] as const;

/** Chromium refuses to run as root (as in a container) without `--no-sandbox`. */
function launch(engine: (typeof ENGINES)[number]) {
  const args = engine === "chromium" && process.getuid?.() === 0 ? ["--no-sandbox"] : [];
  return { launchOptions: { args } };
}

export default defineConfig({
  testDir: "tests",
  // Booting Linux in an interpreter takes a while, and two machines at once
  // would only slow each other down.
  timeout: 240_000,
  workers: 1,
  retries: 0,
  reporter: [["list"], ["html", { open: "never" }]],
  use: {
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },
  // Each engine runs against both servers: `<engine>-isolated` is the one
  // that sends COOP/COEP (so the page can use shared memory), and
  // `<engine>-not-isolated` is the one that does not (the postMessage path).
  projects: ENGINES.flatMap((engine) => [
    {
      name: `${engine}-isolated`,
      use: { browserName: engine, baseURL: `http://127.0.0.1:${ISOLATED_PORT}`, ...launch(engine) },
    },
    {
      name: `${engine}-not-isolated`,
      use: { browserName: engine, baseURL: `http://127.0.0.1:${PLAIN_PORT}`, ...launch(engine) },
    },
  ]),
  webServer: [
    {
      command: `node serve.mjs --port ${ISOLATED_PORT} --relay`,
      url: `http://127.0.0.1:${ISOLATED_PORT}/`,
      reuseExistingServer: false,
    },
    {
      command: `node serve.mjs --port ${PLAIN_PORT} --no-isolation --relay`,
      url: `http://127.0.0.1:${PLAIN_PORT}/`,
      reuseExistingServer: false,
    },
  ],
});
