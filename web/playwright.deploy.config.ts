import { defineConfig } from "@playwright/test";

/**
 * The smoke test of a deployment: `RVPOD_URL=https://rvpod.agilearn.co.uk npm run test:deployed`.
 * It runs against a real site (or the Worker under `wrangler dev`), so it
 * starts no server of its own. Chromium only: the engines are covered by the
 * main suite, and this checks the deployment, not the page.
 */
const url = process.env.RVPOD_URL;
if (!url) throw new Error("RVPOD_URL must be set to the address of the deployment");

export default defineConfig({
  testDir: "deploy-tests",
  // The smoke test, or (`RVPOD_NETWORK=1`, its own job) the guest's network on the live site: minutes
  // of emulated TLS and package installs, which a deploy's smoke test should not wait for.
  testMatch: process.env.RVPOD_NETWORK === "1" ? "network.spec.ts" : "deployed.spec.ts",
  timeout: 240_000,
  workers: 1,
  // A deployment that is down should fail the run, not pass the second time.
  retries: 0,
  reporter: [["list"], ["html", { open: "never", outputFolder: "playwright-report-deployed" }]],
  outputDir: "test-results-deployed",
  use: {
    baseURL: url,
    browserName: "chromium",
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
    // Chromium refuses to run as root (as in a container) without `--no-sandbox`.
    launchOptions: { args: process.getuid?.() === 0 ? ["--no-sandbox"] : [] },
  },
});
