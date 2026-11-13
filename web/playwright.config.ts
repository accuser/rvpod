import { defineConfig } from "@playwright/test";

/** The dev server, in the two modes the smoke test covers. */
const ISOLATED_PORT = 4173;
const PLAIN_PORT = 4174;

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
    launchOptions: {
      // Chromium refuses to run as root without this (as in a container).
      args: process.getuid?.() === 0 ? ["--no-sandbox"] : [],
    },
  },
  projects: [
    {
      name: "chromium-isolated",
      use: { browserName: "chromium", baseURL: `http://127.0.0.1:${ISOLATED_PORT}` },
    },
    {
      name: "chromium-not-isolated",
      use: { browserName: "chromium", baseURL: `http://127.0.0.1:${PLAIN_PORT}` },
    },
  ],
  webServer: [
    {
      command: `node serve.mjs --port ${ISOLATED_PORT}`,
      url: `http://127.0.0.1:${ISOLATED_PORT}/`,
      reuseExistingServer: false,
    },
    {
      command: `node serve.mjs --port ${PLAIN_PORT} --no-isolation`,
      url: `http://127.0.0.1:${PLAIN_PORT}/`,
      reuseExistingServer: false,
    },
  ],
});
