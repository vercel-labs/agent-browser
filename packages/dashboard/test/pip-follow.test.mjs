import test from "node:test";
import assert from "node:assert/strict";
import { decideFollow } from "../src/lib/pip-follow.ts";

test("a takeover pins the followed session so input cannot reach another browser", () => {
  const decision = decideFollow({
    ports: [1000, 1001],
    lastCommandAt: new Map([
      [1000, 1_000],
      [1001, 9_000],
    ]),
    activePort: 1000,
    ahead: { port: 1001, since: 1 },
    now: 60_000,
    pinned: true,
    hysteresisMs: 3_000,
  });
  assert.equal(decision.switchTo, null);
  assert.equal(decision.ahead, null);
});

test("following switches only after the leader stays ahead for the hysteresis window", () => {
  const input = {
    ports: [1000, 1001],
    lastCommandAt: new Map([
      [1000, 1_000],
      [1001, 2_000],
    ]),
    activePort: 1000,
    ahead: null,
    now: 10_000,
    pinned: false,
    hysteresisMs: 3_000,
  };
  const first = decideFollow(input);
  assert.deepEqual(first.ahead, { port: 1001, since: 10_000 });
  assert.equal(first.switchTo, null);

  const waiting = decideFollow({ ...input, ahead: first.ahead, now: 12_999 });
  assert.deepEqual(waiting.ahead, { port: 1001, since: 10_000 });
  assert.equal(waiting.switchTo, null);

  const switched = decideFollow({ ...input, ahead: first.ahead, now: 13_000 });
  assert.equal(switched.switchTo, 1001);
  assert.equal(switched.ahead, null);
});

test("a different leader restarts the hysteresis window", () => {
  const decision = decideFollow({
    ports: [1000, 1001, 1002],
    lastCommandAt: new Map([
      [1000, 1_000],
      [1001, 2_000],
      [1002, 5_000],
    ]),
    activePort: 1000,
    ahead: { port: 1001, since: 1_000 },
    now: 9_000,
    pinned: false,
    hysteresisMs: 3_000,
  });
  assert.deepEqual(decision.ahead, { port: 1002, since: 9_000 });
  assert.equal(decision.switchTo, null);
});

test("the followed session keeps focus while no other session acted", () => {
  const decision = decideFollow({
    ports: [1000, 1001],
    lastCommandAt: new Map([[1000, 5_000]]),
    activePort: 1000,
    ahead: { port: 1001, since: 1 },
    now: 9_000,
    pinned: false,
    hysteresisMs: 3_000,
  });
  assert.equal(decision.switchTo, null);
  assert.equal(decision.ahead, null);
});

test("a takeover that just ended needs a fresh hysteresis window before switching", () => {
  // The pinned tick clears the candidate, so a burst from another session that
  // started before the takeover cannot move the window the moment it ends.
  const pinned = decideFollow({
    ports: [1000, 1001],
    lastCommandAt: new Map([
      [1000, 1_000],
      [1001, 9_000],
    ]),
    activePort: 1000,
    ahead: { port: 1001, since: 1_000 },
    now: 20_000,
    pinned: true,
    hysteresisMs: 3_000,
  });
  const released = decideFollow({
    ports: [1000, 1001],
    lastCommandAt: new Map([
      [1000, 1_000],
      [1001, 9_000],
    ]),
    activePort: 1000,
    ahead: pinned.ahead,
    now: 20_500,
    pinned: false,
    hysteresisMs: 3_000,
  });
  assert.equal(released.switchTo, null);
  assert.deepEqual(released.ahead, { port: 1001, since: 20_500 });
});
