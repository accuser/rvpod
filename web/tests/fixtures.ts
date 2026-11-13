/**
 * The tests' `test` and `expect`: Playwright's, with one change for WebKit.
 *
 * WebKit gives the Origin Private File System only to a context with
 * persistent storage: in a private (ephemeral) one, as Safari's Private
 * Browsing is and as Playwright makes by default, `getDirectory()` fails with
 * "UnknownError". A machine on a disk cannot run there, and the page says so
 * (see `opfs.ts`). The tests that boot from a disk are about the persistent
 * case, so for WebKit each context is made with `launchPersistentContext` in
 * a fresh temporary profile: still one clean OPFS per test, as in the other
 * engines.
 */

import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { test as base, type Browser, type BrowserContext } from "@playwright/test";

export { expect } from "@playwright/test";
export type { Page } from "@playwright/test";

export const test = base.extend<object, { browser: Browser }>({
  browser: [
    async ({ playwright, browser }, use, workerInfo) => {
      const project = workerInfo.project.use;
      if (project.browserName !== "webkit") {
        await use(browser);
        return;
      }
      const profiles: string[] = [];
      const contexts: BrowserContext[] = [];
      const wrapped = new Proxy(browser, {
        get(target, property) {
          if (property === "newContext") {
            return async (options: Record<string, unknown> = {}) => {
              const profile = await mkdtemp(join(tmpdir(), "rvpod-webkit-"));
              profiles.push(profile);
              const context = await playwright.webkit.launchPersistentContext(profile, {
                ...options,
                ...(project.launchOptions ?? {}),
              });
              contexts.push(context);
              return context;
            };
          }
          const value = Reflect.get(target, property, target) as unknown;
          return typeof value === "function" ? value.bind(target) : value;
        },
      });
      await use(wrapped);
      for (const context of contexts) await context.close().catch(() => undefined);
      for (const profile of profiles) await rm(profile, { recursive: true, force: true });
    },
    { scope: "worker" },
  ],
});
