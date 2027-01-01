import test from "node:test";
import assert from "node:assert/strict";
import { evalOutput } from "../src/lib/exec.ts";

function exec(reply, stderr = "") {
  return {
    success: reply.success,
    exit_code: reply.success ? 0 : 1,
    stdout: JSON.stringify(reply),
    stderr,
  };
}

function evaluated(data) {
  return exec({ success: true, data: { origin: "https://example.com/", ...data }, error: null });
}

test("the console shows the value of an expression as the eval command prints it", () => {
  for (const [data, result] of [
    [{ result: 2 }, "2"],
    [{ result: "Orders" }, '"Orders"'],
    [{ result: ["Save", "Cancel"] }, '[\n  "Save",\n  "Cancel"\n]'],
    [{ result: null }, "null"],
    [{ result: null, unserializable: "undefined" }, "undefined"],
  ]) {
    assert.deepEqual(evalOutput(evaluated(data)), { result, error: "" });
  }
});

test("the console shows a failed expression as an error", () => {
  const error = "Evaluation error: ReferenceError: missing is not defined";
  assert.deepEqual(evalOutput(exec({ success: false, data: null, error })), { error });

  const warning = "A JavaScript confirm dialog is blocking the page";
  assert.deepEqual(evalOutput(exec({ success: false, data: null, error, warning })), {
    error: `${error}\n${warning}`,
  });

  const offline = "Network error: dashboard server unreachable";
  assert.deepEqual(
    evalOutput({ success: false, exit_code: null, stdout: "", stderr: offline }),
    { error: offline },
  );
});

test("the console shows how to confirm an expression that needs approval", () => {
  const data = { confirmation_required: true, confirmation_id: "r177077", action: "evaluate" };
  assert.deepEqual(evalOutput(exec({ success: true, data, error: null }), "work"), {
    error: [
      "Confirmation required:",
      "  evaluate",
      "  Run: agent-browser --session work confirm r177077",
      "  Or:  agent-browser --session work deny r177077",
    ].join("\n"),
  });
});
