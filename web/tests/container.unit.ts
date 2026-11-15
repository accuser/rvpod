// Run with `npm run test:unit` (Node's built-in runner, which strips the types).
//
// The container's conversation with the agent, against a fake agent: the order
// of requests, and the two 64 KiB credit windows.

import assert from "node:assert/strict";
import { test } from "node:test";

import {
  type AgentLink,
  BUNDLE_PATH,
  bundleArgv,
  ChannelFull,
  ContainerRun,
  type ContainerSpec,
  INPUT_CHUNK,
  SESSION_WINDOW,
} from "../src/container.ts";

/** Records every request, as `["run", ...]`. */
function fake(): { link: AgentLink; sent: unknown[][] } {
  const sent: unknown[][] = [];
  const link: AgentLink = {
    run: (id, argv, timeout) => sent.push(["run", id, argv, timeout]),
    container: (id, name, bundle, rows, cols) => sent.push(["container", id, name, bundle, rows, cols]),
    input: (id, session, data) => sent.push(["input", id, session, data]),
    outputTaken: (session, bytes) => sent.push(["outputTaken", session, bytes]),
    resize: (id, session, rows, cols) => sent.push(["resize", id, session, rows, cols]),
    signal: (id, session, signal) => sent.push(["signal", id, session, signal]),
    containerKill: (id, name, signal) => sent.push(["kill", id, name, signal]),
  };
  return { link, sent };
}

function hooks() {
  const seen = { output: [] as Uint8Array[], exited: [] as number[], failed: [] as string[], started: 0 };
  return {
    seen,
    hooks: {
      output: (data: Uint8Array) => seen.output.push(data),
      exited: (status: number) => seen.exited.push(status),
      failed: (message: string) => seen.failed.push(message),
      started: () => seen.started++,
    },
  };
}

const none = new Uint8Array(0);
const kinds = (sent: unknown[][]) => sent.map((r) => r[0]);

/** Brings a run up to "running" in session 7. */
function running(spec: ContainerSpec = {}) {
  const { link, sent } = fake();
  const h = hooks();
  const run = new ContainerRun(link, spec, h.hooks);
  run.begin(30, 100);
  const bundle = sent[0] as [string, number];
  run.handle({ kind: "exited", id: bundle[1], status: 0, stdout: none, stderr: none });
  const start = sent[1] as [string, number];
  run.handle({ kind: "started", id: start[1], session: 7 });
  sent.length = 0;
  return { run, sent, ...h };
}

test("the bundle is made, then the container started on it, with the terminal's size", () => {
  const { link, sent } = fake();
  const h = hooks();
  const run = new ContainerRun(link, { args: ["python3", "-c", "print(1)"], entrypoint: true, env: ["A=1"] }, h.hooks);
  run.begin(30, 100);
  assert.deepEqual(sent[0]?.slice(2), [
    ["rvpod-image-bundle", "/dev/vdb", "/run/image", "--env", "A=1", "--entrypoint", "--", "python3", "-c", "print(1)"],
    120_000,
  ]);
  run.handle({ kind: "exited", id: sent[0]?.[1] as number, status: 0, stdout: none, stderr: none });
  assert.deepEqual(sent[1]?.slice(2), ["image", BUNDLE_PATH, 30, 100]);
  assert.equal(h.seen.started, 0, "not running until the agent says so");
  run.handle({ kind: "started", id: sent[1]?.[1] as number, session: 3 });
  assert.equal(h.seen.started, 1);
  assert.equal(run.running, true);
});

test("the image's own command needs no arguments to the bundle script", () => {
  assert.deepEqual(bundleArgv({}), ["rvpod-image-bundle", "/dev/vdb", "/run/image"]);
});

test("a bundle that fails ends the run with what the script said", () => {
  const { link, sent } = fake();
  const h = hooks();
  const run = new ContainerRun(link, {}, h.hooks);
  run.begin(24, 80);
  run.handle({
    kind: "exited",
    id: sent[0]?.[1] as number,
    status: 1,
    stdout: none,
    stderr: new TextEncoder().encode("rvpod-image-bundle: /dev/vdb is not a block device\n"),
  });
  assert.deepEqual(h.seen.failed, ["could not prepare the image: rvpod-image-bundle: /dev/vdb is not a block device"]);
  assert.equal(run.finished, true);
  assert.deepEqual(kinds(sent), ["run"], "no container is started");
});

test("output is passed on in order and only acknowledged when the page says so", () => {
  const { run, sent, seen } = running();
  run.handle({ kind: "output", session: 7, data: new Uint8Array([1, 2, 3]) });
  run.handle({ kind: "output", session: 7, data: new Uint8Array([4]) });
  assert.deepEqual(seen.output.map((d) => Array.from(d)), [[1, 2, 3], [4]]);
  assert.deepEqual(sent, [], "nothing is acknowledged until the terminal has taken it");
  run.acknowledge(3);
  run.acknowledge(1);
  assert.deepEqual(sent, [["outputTaken", 7, 3], ["outputTaken", 7, 1]]);
});

test("other sessions' messages are not this run's", () => {
  const { run, seen } = running();
  assert.equal(run.handle({ kind: "output", session: 9, data: new Uint8Array([1]) }), false);
  assert.equal(run.handle({ kind: "sessionExited", session: 9, status: 0 }), false);
  assert.deepEqual(seen.output, []);
  assert.deepEqual(seen.exited, []);
});

test("input beyond the window waits for the agent to take what it has", () => {
  const { run, sent } = running();
  const big = new Uint8Array(SESSION_WINDOW + 5000).fill(65);
  run.write(big);
  const sentBytes = () => sent.filter((r) => r[0] === "input").reduce((n, r) => n + (r[3] as Uint8Array).length, 0);
  assert.equal(sentBytes(), SESSION_WINDOW, "exactly one window is in flight");
  assert.ok(sent.every((r) => (r[3] as Uint8Array).length <= INPUT_CHUNK), "in chunks");
  run.handle({ kind: "inputTaken", session: 7, bytes: INPUT_CHUNK });
  assert.equal(sentBytes(), SESSION_WINDOW + INPUT_CHUNK > big.length ? big.length : SESSION_WINDOW + INPUT_CHUNK);
  run.handle({ kind: "inputTaken", session: 7, bytes: SESSION_WINDOW });
  assert.equal(sentBytes(), big.length, "all of it, and no more");
});

test("input typed before the container has started is sent when it has", () => {
  const { link, sent } = fake();
  const h = hooks();
  const run = new ContainerRun(link, {}, h.hooks);
  run.begin(24, 80);
  run.write(new TextEncoder().encode("6*7\n"));
  assert.deepEqual(kinds(sent), ["run"], "nothing yet");
  run.handle({ kind: "exited", id: sent[0]?.[1] as number, status: 0, stdout: none, stderr: none });
  run.handle({ kind: "started", id: sent[1]?.[1] as number, session: 2 });
  assert.deepEqual(kinds(sent), ["run", "container", "input"]);
  assert.deepEqual(Array.from(sent[2]?.[3] as Uint8Array), Array.from(new TextEncoder().encode("6*7\n")));
});

test("resize and signals go to the session; the end is reported once", () => {
  const { run, sent, seen } = running();
  run.resize(40, 120);
  run.signal(2);
  assert.deepEqual(sent.map((r) => [r[0], ...r.slice(2)]), [["resize", 7, 40, 120], ["signal", 7, 2]]);
  run.handle({ kind: "sessionExited", session: 7, status: 3 });
  run.handle({ kind: "sessionExited", session: 7, status: 4 });
  assert.deepEqual(seen.exited, [3]);
  sent.length = 0;
  run.write(new Uint8Array([1]));
  assert.deepEqual(sent, [], "an ended session takes no input");
});

test("kill before the container has started kills it as soon as it has", () => {
  const { link, sent } = fake();
  const h = hooks();
  const run = new ContainerRun(link, {}, h.hooks);
  run.begin(24, 80);
  run.kill();
  assert.deepEqual(kinds(sent), ["run"]);
  run.handle({ kind: "exited", id: sent[0]?.[1] as number, status: 0, stdout: none, stderr: none });
  run.handle({ kind: "started", id: sent[1]?.[1] as number, session: 5 });
  assert.deepEqual(sent[2]?.slice(2), ["image", 9]);
});

test("a container the snapshot started is adopted: resized, and its screen drawn again unacknowledged", () => {
  const { link, sent } = fake();
  const h = hooks();
  const screen = new TextEncoder().encode("Python 3.15\r\n>>> ");
  const run = new ContainerRun(link, {}, h.hooks, { session: 1, name: "image", bundle: BUNDLE_PATH, screen });
  run.begin(30, 100);
  assert.equal(run.running, true);
  assert.equal(h.seen.started, 1);
  assert.deepEqual(sent.map((r) => [r[0], ...r.slice(2)]), [["resize", 1, 30, 100]]);
  assert.equal(new TextDecoder().decode(h.seen.output[0]), "Python 3.15\r\n>>> ");
  // The page acknowledges the replay: the agent never sent it, so it is not passed on.
  run.acknowledge(screen.length);
  assert.equal(sent.length, 1);
  run.handle({ kind: "output", session: 1, data: new Uint8Array([65]) });
  run.acknowledge(1);
  assert.deepEqual(sent[1], ["outputTaken", 1, 1]);
});

test("a custom command replaces the adopted container: it is killed, then the bundle made again", () => {
  const { link, sent } = fake();
  const h = hooks();
  const run = new ContainerRun(link, { args: ["sh"] }, h.hooks, {
    session: 1,
    name: "image",
    bundle: BUNDLE_PATH,
    screen: none,
  });
  run.begin(24, 80);
  assert.deepEqual(sent[0]?.slice(2), ["image", 9]);
  run.handle({ kind: "exited", id: sent[0]?.[1] as number, status: 0, stdout: none, stderr: none });
  assert.deepEqual(kinds(sent), ["kill"], "the old session's end is awaited too");
  run.handle({ kind: "sessionExited", session: 1, status: 137 });
  assert.deepEqual(kinds(sent), ["kill", "run"]);
  assert.deepEqual(h.seen.exited, [], "the old one's end is not this run's");
});

test("a kill while the adopted container is being cleared away ends the run instead of starting a new one", () => {
  const { link, sent } = fake();
  const h = hooks();
  const run = new ContainerRun(link, { args: ["sh"] }, h.hooks, { session: 1, name: "image", bundle: BUNDLE_PATH, screen: none });
  run.begin(24, 80);
  run.kill();
  run.handle({ kind: "exited", id: sent[0]?.[1] as number, status: 0, stdout: none, stderr: none });
  run.handle({ kind: "sessionExited", session: 1, status: 137 });
  assert.deepEqual(kinds(sent), ["kill"], "no bundle was made");
  assert.deepEqual(h.seen.exited, [137]);
  assert.equal(run.finished, true);
});

/** A link whose input, acknowledgements, resizes and kills throw `ChannelFull` while `full` is set. */
function crowded() {
  const state = { full: false };
  const { link, sent } = fake();
  const guarded = <T extends unknown[]>(send: (...args: T) => void) => (...args: T) => {
    if (state.full) throw new ChannelFull("agent channel is full");
    send(...args);
  };
  const crowdedLink: AgentLink = {
    ...link,
    input: guarded(link.input),
    outputTaken: guarded(link.outputTaken),
    resize: guarded(link.resize),
    containerKill: guarded(link.containerKill),
  };
  return { state, link: crowdedLink, sent };
}

function runningCrowded() {
  const c = crowded();
  const h = hooks();
  const run = new ContainerRun(c.link, {}, h.hooks);
  run.begin(30, 100);
  run.handle({ kind: "exited", id: c.sent[0]?.[1] as number, status: 0, stdout: none, stderr: none });
  run.handle({ kind: "started", id: c.sent[1]?.[1] as number, session: 7 });
  c.sent.length = 0;
  return { run, ...c, ...h };
}

test("a full channel holds input, acknowledgements, a resize and a kill until there is room, and loses none", () => {
  const { run, state, sent, seen } = runningCrowded();
  state.full = true;
  run.write(new TextEncoder().encode("1+1\n"));
  run.acknowledge(10);
  run.resize(40, 120);
  run.kill();
  assert.equal(sent.length, 0);
  assert.deepEqual(seen.failed, [], "the container is still running");
  assert.equal(run.running, true);
  assert.equal(run.blocked, true);
  state.full = false;
  run.retry();
  assert.equal(run.blocked, false);
  assert.deepEqual(kinds(sent), ["resize", "outputTaken", "kill", "input"]);
  assert.deepEqual(sent[0]?.slice(2), [7, 40, 120]);
  assert.deepEqual(sent[1], ["outputTaken", 7, 10]);
  assert.equal(new TextDecoder().decode(sent[3]?.[3] as Uint8Array), "1+1\n");
  // And the input is not sent twice.
  run.retry();
  assert.equal(sent.length, 4);
});

test("input that finds the channel full is counted once it has gone, not before", () => {
  const { run, state, sent } = runningCrowded();
  state.full = true;
  run.write(new Uint8Array(SESSION_WINDOW));
  state.full = false;
  run.retry();
  assert.equal(sent.length, Math.ceil(SESSION_WINDOW / INPUT_CHUNK));
  run.write(new Uint8Array([1]));
  assert.equal(sent.length, Math.ceil(SESSION_WINDOW / INPUT_CHUNK), "the window is full: the byte waits");
});

test("an error that is not a full channel still ends the run", () => {
  const { link, sent } = fake();
  const failing: AgentLink = { ...link, input: () => { throw new Error("broken"); } };
  const h = hooks();
  const run = new ContainerRun(failing, {}, h.hooks);
  run.begin(24, 80);
  run.handle({ kind: "exited", id: sent[0]?.[1] as number, status: 0, stdout: none, stderr: none });
  run.handle({ kind: "started", id: sent[1]?.[1] as number, session: 7 });
  assert.throws(() => run.write(new Uint8Array([1])), /broken/);
});
