import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { access } from "node:fs/promises";
import { StringDecoder } from "node:string_decoder";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { stripVTControlCharacters } from "node:util";

const cwd = fileURLToPath(new URL("../", import.meta.url));
const preview = process.argv.includes("--preview");
assert.ok(
  process.argv.slice(2).every((arg) => arg === "--preview"),
  "Usage: node scripts/test-routes.mjs [--preview]",
);
await access(new URL("../.next/BUILD_ID", import.meta.url)).catch(() => {
  throw new Error(
    "Missing production docs build. Run pnpm run build in docs first; this runner never starts next dev.",
  );
});
const env = {
  ...process.env,
  NODE_ENV: "production",
  VERCEL_ENV: preview ? "preview" : "production",
  DOCS_EXPECT_NOINDEX: preview ? "1" : "0",
};
function launch(args, stdio = "inherit") {
  const child = spawn(process.execPath, args, { cwd, stdio, env });
  const owned = { child, done: false, exited: undefined };
  owned.exited = new Promise((resolve) => {
    child.once("error", (error) => {
      console.error(error.message);
      owned.done = true;
      resolve(1);
    });
    child.once("exit", (code) => {
      owned.done = true;
      resolve(code ?? 1);
    });
  });
  return owned;
}
const server = launch(
  [
    fileURLToPath(import.meta.resolve("next/dist/bin/next")),
    "start",
    "--hostname",
    "127.0.0.1",
    "--port",
    "0",
  ],
  ["ignore", "pipe", "inherit"],
);
/** Scans server stdout for the bound loopback URL without taking ownership of stream flow control. */
function observeServerUrl(stdout) {
  const decoder = new StringDecoder("utf8");
  let pending = "";
  let settle;
  const promise = new Promise((resolve) => {
    settle = resolve;
  });
  function matchLine(line) {
    return stripVTControlCharacters(line).match(
      /\bLocal:\s+(http:\/\/127\.0\.0\.1:[1-9]\d*)\s*$/,
    )?.[1];
  }
  function finish(url) {
    stdout.off("data", onData);
    stdout.off("end", onEnd);
    stdout.off("close", onClose);
    pending = "";
    settle(url);
  }
  function onData(chunk) {
    pending += decoder.write(chunk);
    const lines = pending.split(/\r?\n/);
    pending = lines.pop() ?? "";
    for (const line of lines) {
      const url = matchLine(line);
      if (url) {
        finish(url);
        return;
      }
    }
  }
  function onEnd() {
    finish(matchLine(pending + decoder.end()));
  }
  function onClose() {
    finish(undefined);
  }
  stdout.on("data", onData);
  stdout.once("end", onEnd);
  stdout.once("close", onClose);
  return { promise, cancel: () => finish(undefined) };
}
server.child.stdout.pipe(process.stdout, { end: false });
const serverUrl = observeServerUrl(server.child.stdout);
let tests;
let shutdown;
let stopping = false;
function stop() {
  stopping = true;
  shutdown ??= Promise.all(
    [tests, server].map(async (owned) => {
      if (!owned || owned.done) return;
      owned.child.kill("SIGTERM");
      const deadline = setTimeout(() => owned.child.kill("SIGKILL"), 5000);
      try {
        await owned.exited;
      } finally {
        clearTimeout(deadline);
      }
    }),
  );
  return shutdown;
}
for (const [signal, code] of [
  ["SIGINT", 130],
  ["SIGTERM", 143],
]) {
  process.once(signal, () => {
    void stop().finally(() => process.exit(code));
  });
}
try {
  const deadline = Date.now() + 60000;
  const startup = setTimeout(serverUrl.cancel, deadline - Date.now());
  try {
    const url = await Promise.race([
      serverUrl.promise,
      server.exited.then((code) => {
        throw new Error(`Production docs server exited with ${code}`);
      }),
    ]);
    if (url === undefined)
      throw new Error("Production docs server did not report a loopback URL");
    env.DOCS_TEST_URL = url;
  } finally {
    clearTimeout(startup);
    serverUrl.cancel();
  }
  let ready = false;
  while (Date.now() < deadline && !stopping) {
    if (server.done)
      throw new Error(
        `Production docs server exited with ${await server.exited}`,
      );
    try {
      const response = await fetch(`${env.DOCS_TEST_URL}/robots.txt`, {
        signal: AbortSignal.timeout(1000),
        redirect: "manual",
      });
      await response.body?.cancel();
      if (response.ok) {
        ready = true;
        break;
      }
    } catch {}
    await sleep(100);
  }
  if (!ready && !stopping)
    throw new Error(
      "Production docs server did not become ready within 60 seconds",
    );
  if (!stopping) {
    console.log(
      `Testing owned production server ${env.DOCS_TEST_URL}; VERCEL_ENV=${env.VERCEL_ENV}`,
    );
    const asset = await fetch(`${env.DOCS_TEST_URL}/api/mcp?webmcp-script`);
    assert.equal(asset.status, 200);
    assert.match(asset.headers.get("content-type"), /javascript/);
    assert.match(await asset.text(), /search_docs/);
    async function mcp(method, params = {}) {
      const response = await fetch(`${env.DOCS_TEST_URL}/api/mcp`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Accept: "application/json, text/event-stream",
        },
        body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
        signal: AbortSignal.timeout(15000),
      });
      assert.equal(response.status, 200, method);
      const body = await response.text();
      const message = JSON.parse(
        response.headers.get("content-type")?.includes("text/event-stream")
          ? body
              .split("\n")
              .find((line) => line.startsWith("data: "))
              ?.slice(6)
          : body,
      );
      assert.equal(message.error, undefined, method);
      assert.equal(message.id, 1);
      return message.result;
    }
    const { tools } = await mcp("tools/list");
    assert.deepEqual(
      tools.map((tool) => tool.name),
      ["search_docs"],
    );
    const result = await mcp("tools/call", {
      name: "search_docs",
      arguments: { query: "webmcp", locale: "en" },
    });
    assert.notEqual(result.isError, true);
    const matches = JSON.parse(
      result.content.find((item) => item.type === "text").text,
    );
    assert.ok(matches.some((match) => match.url === "/webmcp"));
    console.log(
      "MCP checks passed: JavaScript asset, tools/list, tools/call with real search results",
    );
    tests = launch([
      "--test",
      "--test-concurrency=1",
      "tests/baseline-oracle.test.mjs",
      "tests/docs-baseline.test.mjs",
      "tests/docs-routes.test.mjs",
    ]);
    const outcome = await Promise.race([
      tests.exited.then((code) => ({ source: "tests", code })),
      server.exited.then((code) => ({ source: "server", code })),
    ]);
    if (outcome.source === "server")
      throw new Error(
        `Production server exited during tests with ${outcome.code}`,
      );
    process.exitCode = outcome.code;
  }
} finally {
  await stop();
}
