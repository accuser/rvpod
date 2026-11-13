import { defineConfig } from "@playwright/test";

/**
 * The benchmark (`npm run bench`): one project per engine, against the
 * cross-origin isolated dev server, which is how the page is meant to run.
 * Kept apart from `playwright.config.ts` so an ordinary test run never
 * spends minutes measuring.
 */
const PORT = 4175;
const ENGINES = ["chromium", "firefox", "webkit"] as const;

export default defineConfig({
  testDir: "bench",
  timeout: 900_000,
  workers: 1,
  retries: 0,
  reporter: [["list"]],
  use: { baseURL: `http://127.0.0.1:${PORT}` },
  projects: ENGINES.map((engine) => ({
    name: engine,
    use: {
      browserName: engine,
      launchOptions: {
        // Chromium refuses to run as root (as in a container) without this.
        args: engine === "chromium" && process.getuid?.() === 0 ? ["--no-sandbox"] : [],
      },
    },
  })),
  webServer: {
    command: `node serve.mjs --port ${PORT}`,
    url: `http://127.0.0.1:${PORT}/`,
    reuseExistingServer: false,
  },
});
