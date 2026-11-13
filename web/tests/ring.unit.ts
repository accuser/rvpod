import assert from "node:assert/strict";
import { test } from "node:test";

import { probeTimedWaits, resetProbe, timedWaitsMode, timedWaitsWork } from "../src/ring.ts";

test("timed waits are not trusted until the probe has passed", () => {
  resetProbe();
  assert.equal(timedWaitsWork(), false);
  assert.equal(timedWaitsMode(), "fallback");
});

test("an engine whose waitAsync keeps time passes the probe", async () => {
  resetProbe();
  const begun = performance.now();
  assert.equal(await probeTimedWaits(), true);
  assert.equal(timedWaitsMode(), "waitasync");
  assert.ok(performance.now() - begun < 500, "the probe is cheap");
});

test("without waitAsync the probe fails at once and the fallback is used", async () => {
  const saved = Atomics.waitAsync;
  Reflect.deleteProperty(Atomics, "waitAsync");
  try {
    resetProbe();
    assert.equal(await probeTimedWaits(), false);
    assert.equal(timedWaitsMode(), "fallback");
  } finally {
    Atomics.waitAsync = saved;
  }
});

test("a waitAsync that never times out fails the probe", async () => {
  const saved = Atomics.waitAsync;
  // As WebKit's sometimes does: a finite wait that never settles.
  Atomics.waitAsync = (() => ({ async: true, value: new Promise(() => undefined) })) as typeof Atomics.waitAsync;
  try {
    resetProbe();
    assert.equal(await probeTimedWaits(), false);
    assert.equal(timedWaitsMode(), "fallback");
  } finally {
    Atomics.waitAsync = saved;
  }
});
