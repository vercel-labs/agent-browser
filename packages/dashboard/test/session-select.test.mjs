import test from "node:test";
import assert from "node:assert/strict";
import { getSessionStreamUrl } from "../src/lib/dashboard-routes.ts";
import { createSessionPollTracker, getRequestedSession, getStreamPort, selectActivePort } from "../src/lib/session-select.ts";

const sessions = [
  { session: "alpha", port: 1000 },
  { session: "beta", port: 1001 },
];

test("only a named stream asks the proxy to verify the port owner", () => {
  assert.equal(getSessionStreamUrl(1001), "/api/session/1001/stream");
  assert.equal(getSessionStreamUrl(1001, "my app"), "/api/session/1001/stream?session=my%20app");
});

test("a delayed poll cannot restore a disconnected session's reused port", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const polls = createSessionPollTracker();
  let port = selectActivePort(sessions, 0, "beta");
  const delayed = polls.start();
  setTimeout(() => {
    if (polls.accept(delayed)) port = selectActivePort(sessions, port, "beta");
  }, 2000);

  polls.invalidate();
  port = 0;
  t.mock.timers.tick(2000);
  assert.equal(port, 0);
  const reused = polls.start();
  assert.ok(polls.accept(reused));
  assert.equal(selectActivePort([{ session: "alpha", port: 1001 }], port, "beta"), 0);
  const slow = polls.start();
  assert.ok(polls.accept(polls.start()));
  assert.equal(polls.accept(slow), false);
});

test("the session name is read from the query and decoded", () => {
  assert.equal(getRequestedSession("?session=beta"), "beta");
  assert.equal(getRequestedSession("?port=1000&session=my%20app"), "my app");
});

test("a missing or blank session name leaves the view untied", () => {
  assert.equal(getRequestedSession(""), null);
  assert.equal(getRequestedSession("?port=1000"), null);
  assert.equal(getRequestedSession("?session=%20"), null);
});

test("a requested session is selected even when another one is active", () => {
  assert.equal(selectActivePort(sessions, 1000, "beta"), 1001);
});

test("a requested session is followed to its new port after a restart", () => {
  const restarted = [sessions[0], { session: "beta", port: 2002 }];
  assert.equal(selectActivePort(restarted, 1001, "beta"), 2002);
});

test("a requested session that is not running never falls back to another browser", () => {
  assert.equal(selectActivePort([sessions[0]], 1001, "beta"), 0);
  assert.equal(selectActivePort([], 1001, "beta"), 0);
});

test("without a requested session the active one is kept, or the first one selected", () => {
  assert.equal(selectActivePort(sessions, 1001, null), 1001);
  assert.equal(selectActivePort(sessions, 0, null), 1000);
  assert.equal(selectActivePort([], 1001, null), 1001);
});

test("a port from the URL is not streamed until it is known to be the requested session", () => {
  assert.equal(getStreamPort(1000, "", "beta"), 0);
  assert.equal(getStreamPort(1000, "alpha", "beta"), 0);
  assert.equal(getStreamPort(1001, "beta", "beta"), 1001);
  assert.equal(getStreamPort(1000, "", null), 1000);
});
