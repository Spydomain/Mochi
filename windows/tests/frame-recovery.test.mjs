import { afterEach, beforeEach, mock, test } from "node:test";
import assert from "node:assert/strict";
import { installFakeDom } from "./fakedom.mjs";

installFakeDom();
const { Island } = await import("../src/island/island.ts");
const { State } = await import("../src/core/state.ts");
const { Bridge } = await import("../src/core/bridge.ts");
let oldMode;

beforeEach(() => {
  mock.timers.enable({ apis: ["setTimeout"] });
  oldMode = State.mode;
  mock.method(Bridge, "log", async () => null);
});
afterEach(() => {
  State.mode = oldMode;
  mock.timers.reset();
  mock.restoreAll();
});

function island() {
  return Object.assign(Object.create(Island.prototype), {
    running: true, lastFrame: 0, frameFailed: false, frameRetryTimer: null,
    lastFrameErrorAt: -Infinity, collapsed: false, dirty: false,
  });
}

test("a drawing exception releases the running latch and retries once after backoff", () => {
  const host = island();
  State.mode = "expanded";
  host.drawFrame = () => { throw new Error("canvas allocation failed"); };
  let retries = 0;
  host.ensureRunning = () => retries++;
  host.runFrame(100);
  host.runFrame(200);
  assert.equal(host.running, false);
  assert.equal(host.frameFailed, true);
  assert.equal(host.dirty, true);
  assert.equal(Bridge.log.mock.callCount(), 1, "repeated errors do not flood the log");
  mock.timers.tick(999);
  assert.equal(retries, 0);
  mock.timers.tick(1);
  assert.equal(retries, 1);
  host.drawFrame = () => {};
  host.runFrame(300);
  assert.equal(host.frameFailed, false);
});

test("recovery does not start hidden animation loops", () => {
  const host = island();
  State.mode = "hidden";
  host.collapsed = true;
  host.drawFrame = () => { throw new Error("draw failed"); };
  let retries = 0;
  host.ensureRunning = () => retries++;
  host.runFrame(100);
  mock.timers.tick(1_000);
  assert.equal(retries, 0);
});

test("health distinguishes a lost animation callback from a deliberately idle island", () => {
  const host = island();
  State.mode = "expanded";
  assert.equal(host.renderHealthy(1_000), true);
  assert.equal(host.renderHealthy(6_000), false);
  host.running = false;
  assert.equal(host.renderHealthy(60_000), true);
  host.frameFailed = true;
  assert.equal(host.renderHealthy(60_000), false);
  host.frameFailed = false;
  host.running = true;
  State.mode = "hidden";
  assert.equal(host.renderHealthy(60_000), true, "a deliberately retracted island needs no frames");
  State.mode = "expanded";
  assert.equal(host.renderHealthy(60_000), false, "opening it must detect the stranded frame loop");
});
