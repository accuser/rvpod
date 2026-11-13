// Run with `npm run test:unit` (Node's built-in runner, which strips the types).

import assert from "node:assert/strict";
import { test } from "node:test";

import { afterSlice, OutputWindow, Status } from "../src/schedule.ts";

test("a full slice runs again", () => {
  assert.deepEqual(afterSlice(Status.Slice, false, 0), { kind: "run" });
  assert.deepEqual(afterSlice(Status.Slice, true, 0), { kind: "run" });
});

test("idle with nothing delivered sleeps until input", () => {
  assert.deepEqual(afterSlice(Status.Idle, false, 0), { kind: "sleep", ms: null });
});

test("idle with input delivered this iteration runs instead of sleeping", () => {
  assert.deepEqual(afterSlice(Status.Idle, true, 0), { kind: "run" });
});

test("waiting sleeps to the deadline unless input was just delivered", () => {
  assert.deepEqual(afterSlice(Status.Waiting, false, 12.5), { kind: "sleep", ms: 12.5 });
  assert.deepEqual(afterSlice(Status.Waiting, true, 12.5), { kind: "run" });
});

test("shutdown, reboot and errors stop, whatever input arrived", () => {
  assert.deepEqual(afterSlice(Status.Shutdown, true, 0), { kind: "stop", reason: "shutdown" });
  assert.deepEqual(afterSlice(Status.Reboot, false, 0), { kind: "stop", reason: "reboot" });
  assert.deepEqual(afterSlice(Status.Error, false, 0), { kind: "stop", reason: "error" });
});

test("the output window pauses at its limit and resumes on acknowledgement", () => {
  const window = new OutputWindow(1000);
  assert.equal(window.canSend(), true);
  window.sent(600);
  assert.equal(window.canSend(), true);
  window.sent(600); // a chunk may overshoot the limit
  assert.equal(window.canSend(), false);
  window.acked(600);
  assert.equal(window.canSend(), true);
  window.acked(10_000); // never negative
  assert.equal(window.unacked, 0);
});
