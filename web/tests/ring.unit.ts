import assert from "node:assert/strict";
import { test } from "node:test";

import { probeTimedWaits, resetProbe, timedWaitsMode, timedWaitsWork } from "../src/ring.ts";

test("timed waits are not trusted until the probe has passed", () => {
  resetProbe();
  assert.equal(timedWaitsWork(), false);
  assert.equal(timedWaitsMode(), "fallback");
});

/** A `waitAsync` that settles at once as timed out, advancing `clock` by `each` ms per wait. */
function instantWaits(clock: { ms: number }, each: number): typeof Atomics.waitAsync {
  return (() => {
    clock.ms += each;
    return { async: true, value: Promise.resolve("timed-out") };
  }) as typeof Atomics.waitAsync;
}

test("an engine whose waitAsync keeps time passes the probe", async () => {
  // Mocked, so the verdict does not depend on how busy this machine is.
  const clock = { ms: 0 };
  resetProbe();
  assert.equal(await probeTimedWaits({ waitAsync: instantWaits(clock, 0), now: () => clock.ms }), true);
  assert.equal(timedWaitsMode(), "waitasync");
});

test("waits that each beat the per-wait limit but add up past 500 ms fail the probe", async () => {
  // Every wait takes 100 ms, well under the 250 ms limit for one, so only
  // the total-time check can fail this.
  const clock = { ms: 0 };
  resetProbe();
  assert.equal(await probeTimedWaits({ waitAsync: instantWaits(clock, 100), now: () => clock.ms }), false);
  assert.equal(timedWaitsMode(), "fallback");
  // And the same waits just inside the total pass: 32 waits of 15 ms is 480 ms.
  const quick = { ms: 0 };
  resetProbe();
  assert.equal(await probeTimedWaits({ waitAsync: instantWaits(quick, 15), now: () => quick.ms }), true);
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

/** A waitAsync whose `slow`th call settles after 400 ms, past the probe's 250 ms bound. */
function withOneSlowWait(slow: number): () => void {
  const saved = Atomics.waitAsync;
  let calls = 0;
  Atomics.waitAsync = (() => {
    const delay = ++calls === slow ? 400 : 10;
    return { async: true, value: new Promise((resolve) => setTimeout(() => resolve("timed-out"), delay)) };
  }) as typeof Atomics.waitAsync;
  return () => {
    Atomics.waitAsync = saved;
  };
}

for (const [name, slow] of [
  ["among the concurrent waits", 7],
  ["in the sequential waits", 28],
] as const) {
  test(`one slow wait ${name} fails the probe`, async () => {
    const restore = withOneSlowWait(slow);
    try {
      resetProbe();
      assert.equal(await probeTimedWaits(), false);
      assert.equal(timedWaitsMode(), "fallback");
    } finally {
      restore();
    }
  });
}
