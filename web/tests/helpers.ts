import { expect, type Page } from "@playwright/test";

import type { Terminal } from "@xterm/xterm";

/**
 * The text of the terminal's buffer, one string per line. Empty until the
 * page's script has made the terminal: `goto` returns at the load event,
 * which WebKit fires before a module that awaits at its top level (as
 * `main.ts` does, for the disk's manifest) has finished.
 */
export async function screenLines(page: Page): Promise<string[]> {
  return page.evaluate(() => {
    const term = (window as unknown as { rvpodDemo?: { term: Terminal } }).rvpodDemo?.term;
    if (!term) return [];
    const buffer = term.buffer.active;
    const lines: string[] = [];
    for (let row = 0; row < buffer.length; row++) {
      lines.push(buffer.getLine(row)?.translateToString(true) ?? "");
    }
    return lines;
  });
}

/** Waits for the guest's shell prompt (`rvpod# `, with nothing typed after it). */
export async function waitForPrompt(page: Page, timeout = 200_000): Promise<void> {
  await expect
    .poll(async () => (await screenLines(page)).some((line) => line.startsWith("rvpod# ")), {
      message: "the shell prompt",
      timeout,
      intervals: [250],
    })
    .toBe(true);
}

/**
 * Types `command` and waits for `marker`, a line the command prints on a line
 * of its own. The shell echoes the command, so the marker must be something
 * the echo does not contain: compute it (`$((6*7))`) rather than write it.
 */
export async function run(page: Page, command: string, marker: string, timeout = 60_000): Promise<string[]> {
  await page.keyboard.type(`${command}\n`);
  await expect
    .poll(async () => (await screenLines(page)).includes(marker), {
      message: `${marker} after ${command}`,
      timeout,
      intervals: [200],
    })
    .toBe(true);
  return screenLines(page);
}

/** The page's disk counters, which the header also shows. */
export async function counters(page: Page) {
  return page.evaluate(() => {
    const data = document.body.dataset;
    return {
      fetched: Number(data.chunksFetched ?? NaN),
      cached: Number(data.chunksCached ?? NaN),
      bytes: Number(data.bytesFetched ?? NaN),
      overlay: Number(data.overlayBytes ?? NaN),
      mips: Number(data.mips ?? NaN),
    };
  });
}
