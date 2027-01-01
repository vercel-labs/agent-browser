import test from "node:test";
import assert from "node:assert/strict";
import { chatErrorText } from "../src/lib/chat-error.ts";

test("shows the message of an AI Gateway error", () => {
  const body = JSON.stringify({
    error: { message: "Authentication failed.", type: "authentication_error" },
  });
  assert.equal(chatErrorText(body), "Authentication failed.");
});

test("shows the other errors a chat request can end with", () => {
  assert.equal(chatErrorText('{"error":"AI_GATEWAY_API_KEY not set."}'), "AI_GATEWAY_API_KEY not set.");
  assert.equal(chatErrorText('{"message":"Model not found."}'), "Model not found.");
  assert.equal(chatErrorText("Gateway request failed: timed out"), "Gateway request failed: timed out");
  assert.equal(chatErrorText('{"error":{"code":500}}'), '{"error":{"code":500}}');
  assert.equal(chatErrorText(""), "Something went wrong.");
});
