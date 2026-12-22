import assert from "node:assert/strict";
import { readdirSync } from "node:fs";
import test from "node:test";

// Since eve 0.25, extension config is bound in a scope-keyed registry instead of
// on the handle itself. The eve runtime sets this ambient scope global while it
// loads an extension's modules so `defineExtension` can capture it; emulate that
// here before importing the built dist so the mount factory calls below
// (`extension({ ... })`) bind config that the tools then read.
globalThis[Symbol.for("eve.ext-config-scope")] = "@agent-browser/eve.test";

const { default: extension } = await import("../dist/index.mjs");
const tools = await import("../dist/tools/index.mjs");
const { AGENT_BROWSER_SANDBOX_VERSION } = await import("@agent-browser/sandbox");
const { default: catalog } = await import("@agent-browser/sandbox/mcp-tools.json", {
  with: { type: "json" },
});

/** A `mcp call` result line carrying a CLI response whose `data` is `data`. */
const OK = (data, version = AGENT_BROWSER_SANDBOX_VERSION) =>
  JSON.stringify({
    _meta: { agentBrowserVersion: version },
    content: [{ type: "text", text: "ok" }],
    isError: false,
    structuredContent: { exitCode: 0, response: { success: true, data, error: null } },
  });

const FAILED = (text) =>
  JSON.stringify({
    _meta: { agentBrowserVersion: AGENT_BROWSER_SANDBOX_VERSION },
    content: [{ type: "text", text }],
    isError: true,
    structuredContent: { exitCode: 1, response: null },
  });

function fakeSandbox({ respond } = {}) {
  const commands = [];
  return {
    commands,
    async run({ command }) {
      commands.push(command);
      if (command.endsWith(" --version 2>/dev/null")) {
        return {
        exitCode: 0,
        stdout: `agent-browser ${AGENT_BROWSER_SANDBOX_VERSION}\n`,
        stderr: "",
      };
      }
      const result = respond?.(command);
      return { exitCode: 0, stdout: OK({}), stderr: "", ...result };
    },
  };
}

function fakeCtx(sandbox) {
  return { getSandbox: async () => sandbox };
}

function resetConfig(overrides = {}) {
  extension(overrides);
}

/** Splits `[ENV=...] agent-browser mcp call <tool> '<json>'` into its tool and arguments. */
function parseCall(command) {
  const match = /mcp call (\S+) '(.*)'$/.exec(command);
  assert.ok(match, command);
  return { tool: match[1], args: JSON.parse(match[2].replaceAll("'\\''", "'")) };
}

test("ships one tool file per catalog tool it exposes", () => {
  const files = readdirSync(new URL("../extension/tools", import.meta.url)).map((file) =>
    file.replace(/\.ts$/, ""),
  );
  const names = new Set(catalog.tools.map((tool) => tool.name.replace(/^agent_browser_/, "")));
  assert.deepEqual(Object.keys(tools).sort(), files.sort());
  for (const name of files) assert.ok(names.has(name), `${name} is not in the MCP catalog`);
  for (const name of ["open", "snapshot", "click", "fill", "screenshot", "drag", "upload", "find"]) {
    assert.ok(name in tools, `missing tool: ${name}`);
  }
});

test("close cannot reach other sessions", async () => {
  assert.ok(!("all" in tools.close.inputSchema.properties));
  resetConfig();
  const sandbox = fakeSandbox();
  await tools.close.execute({ all: true }, fakeCtx(sandbox));
  assert.equal(parseCall(sandbox.commands.at(-1)).args.all, undefined);
});

test("instructions name only tools the extension ships", async () => {
  const { readFileSync } = await import("node:fs");
  const text = readFileSync(new URL("../extension/instructions.md", import.meta.url), "utf8");
  for (const [, name] of text.matchAll(/`([a-z_]+)`/g)) {
    if (name === "networkidle" || name === "eve__search" || name.endsWith("_")) continue;
    assert.ok(name in tools, `instructions mention missing tool ${name}`);
  }
});

test("lists core-profile tools and defers the rest", () => {
  for (const tool of catalog.tools) {
    const name = tool.name.replace(/^agent_browser_/, "");
    if (!(name in tools)) continue;
    assert.equal(tools[name].deferred === true, !tool.profiles.includes("core"), name);
  }
});

test("takes descriptions and schemas from the catalog, minus app-owned arguments", () => {
  const source = catalog.tools.find((tool) => tool.name === "agent_browser_click");
  assert.equal(tools.click.description, source.description);
  const properties = Object.keys(tools.click.inputSchema.properties);
  assert.ok(properties.includes("selector"));
  for (const hidden of ["session", "allowedDomains", "caCert", "namespace", "restore", "extraArgs"]) {
    assert.ok(!properties.includes(hidden), `${hidden} reached the model`);
  }
});

test("runs one mcp call per tool call with the default session", async () => {
  resetConfig();
  const sandbox = fakeSandbox({
    respond: () => ({ stdout: OK({ title: "Example", url: "https://example.com/" }) }),
  });
  const result = await tools.open.execute({ url: "https://example.com" }, fakeCtx(sandbox));
  assert.deepEqual(result, { title: "Example", url: "https://example.com/" });
  const command = sandbox.commands.at(-1);
  assert.ok(command.startsWith("agent-browser mcp call agent_browser_open "), command);
  assert.deepEqual(parseCall(command).args, { url: "https://example.com", session: "eve-default" });
});

test("auto-installs when the binary is missing", async () => {
  resetConfig({ installSystemDependencies: false });
  const sandbox = versionSandbox([undefined, AGENT_BROWSER_SANDBOX_VERSION]);
  await tools.close.execute({}, fakeCtx(sandbox));
  assert.ok(sandbox.commands.some((command) => command.includes("npm install -g agent-browser@")));
  resetConfig();
});

test("reinstalls when the sandbox has another agent-browser minor", async () => {
  resetConfig({ installSystemDependencies: false });
  const sandbox = versionSandbox(["0.1.0", AGENT_BROWSER_SANDBOX_VERSION]);
  await tools.close.execute({}, fakeCtx(sandbox));
  assert.ok(sandbox.commands.some((command) => command.includes("npm install -g agent-browser@")));
  resetConfig();
});

function versionSandbox(versions) {
  const commands = [];
  return {
    commands,
    async run({ command }) {
      commands.push(command);
      if (command.endsWith(" --version 2>/dev/null")) {
        const version = versions.shift();
        return version === undefined
          ? { exitCode: 127, stdout: "", stderr: "" }
          : { exitCode: 0, stdout: `agent-browser ${version}\n`, stderr: "" };
      }
      return { exitCode: 0, stdout: OK({}), stderr: "" };
    },
  };
}

test("fails with a config error when the install still has another minor", async () => {
  resetConfig({ installSystemDependencies: false });
  const sandbox = versionSandbox(["0.1.0", "0.1.0"]);
  await assert.rejects(
    () => tools.close.execute({}, fakeCtx(sandbox)),
    /agent-browser 0\.1\.0 in the sandbox does not match/,
  );
  assert.ok(!sandbox.commands.some((command) => command.includes(" mcp call ")));
  resetConfig();
});

test("does not reinstall a custom installSpec on a version mismatch", async () => {
  resetConfig({ installSpec: "agent-browser@0.1.0", installSystemDependencies: false });
  const sandbox = versionSandbox(["0.1.0"]);
  await assert.rejects(
    () => tools.close.execute({}, fakeCtx(sandbox)),
    /agent-browser 0\.1\.0 in the sandbox does not match/,
  );
  assert.ok(!sandbox.commands.some((command) => command.includes("npm install -g")));
  resetConfig();
});

test("skips the install probe when autoInstall is false", async () => {
  resetConfig({ autoInstall: false });
  const sandbox = fakeSandbox();
  await tools.close.execute({}, fakeCtx(sandbox));
  assert.ok(!sandbox.commands.some((command) => command.endsWith(" --version 2>/dev/null")));
  resetConfig();
});

/** A context for one eve session. eve builds a fresh sandbox proxy per `getSandbox()` call. */
function sessionCtx(sandbox, id) {
  return { getSandbox: async () => ({ run: sandbox.run }), session: { id } };
}

const probes = (sandbox) =>
  sandbox.commands.filter((command) => command.endsWith(" --version 2>/dev/null"));
const calls = (sandbox) => sandbox.commands.filter((command) => command.includes(" mcp call "));

test("probes the install once per eve session", async () => {
  resetConfig();
  const sandbox = fakeSandbox();
  const ctx = sessionCtx(sandbox, "cache-probe-once");
  await tools.close.execute({}, ctx);
  await tools.open.execute({ url: "https://example.com" }, ctx);
  assert.equal(probes(sandbox).length, 1);
  assert.equal(calls(sandbox).length, 2);
});

test("probes the install again in another eve session", async () => {
  resetConfig();
  const sandbox = fakeSandbox();
  await tools.close.execute({}, sessionCtx(sandbox, "cache-session-a"));
  await tools.close.execute({}, sessionCtx(sandbox, "cache-session-b"));
  assert.equal(probes(sandbox).length, 2);
});

test("probes the install on every call when the context has no session", async () => {
  resetConfig();
  const sandbox = fakeSandbox();
  await tools.close.execute({}, fakeCtx(sandbox));
  await tools.close.execute({}, fakeCtx(sandbox));
  assert.equal(probes(sandbox).length, 2);
});

test("still checks the version of every result after a cached probe", async () => {
  resetConfig();
  let results = 0;
  const sandbox = fakeSandbox({
    respond: () => {
      results += 1;
      return { stdout: results === 2 ? OK({}, "9.9.0") : OK({}) };
    },
  });
  const ctx = sessionCtx(sandbox, "cache-version-check");
  await tools.close.execute({}, ctx);
  await assert.rejects(
    () => tools.close.execute({}, ctx),
    /agent-browser 9\.9\.0 in the sandbox does not match @agent-browser\/eve/,
  );
  await tools.close.execute({}, ctx);
  // The mismatch dropped the cached check, so the third call probed again.
  assert.equal(probes(sandbox).length, 2);
  // The failed call was not replayed.
  assert.equal(calls(sandbox).length, 3);
});

test("re-probes when a cached call reports no version", async () => {
  resetConfig();
  let results = 0;
  const sandbox = fakeSandbox({
    respond: () => {
      results += 1;
      if (results !== 2) return { stdout: OK({}) };
      const { _meta: _unused, ...withoutVersion } = JSON.parse(OK({}));
      return { stdout: JSON.stringify(withoutVersion) };
    },
  });
  const ctx = sessionCtx(sandbox, "cache-missing-version");
  await tools.close.execute({}, ctx);
  await assert.rejects(() => tools.close.execute({}, ctx), /without a usable version/);
  await tools.close.execute({}, ctx);
  assert.equal(probes(sandbox).length, 2);
});

test("re-probes when a cached call reports a malformed version", async () => {
  resetConfig();
  let results = 0;
  const sandbox = fakeSandbox({
    respond: () => {
      results += 1;
      if (results !== 2) return { stdout: OK({}) };
      const malformed = JSON.parse(OK({}));
      malformed._meta.agentBrowserVersion = 45;
      return { stdout: JSON.stringify(malformed) };
    },
  });
  const ctx = sessionCtx(sandbox, "cache-malformed-version");
  await tools.close.execute({}, ctx);
  await assert.rejects(() => tools.close.execute({}, ctx), /without a usable version/);
  await tools.close.execute({}, ctx);
  assert.equal(probes(sandbox).length, 2);
});

test("re-probes after the sandbox is lost", async () => {
  resetConfig();
  const sandbox = fakeSandbox();
  let lost = false;
  const ctx = {
    getSandbox: async () => (lost ? null : { run: sandbox.run }),
    session: { id: "cache-sandbox-lost" },
  };
  await tools.close.execute({}, ctx);
  lost = true;
  await assert.rejects(() => tools.close.execute({}, ctx), /require an eve sandbox/);
  lost = false;
  await tools.close.execute({}, ctx);
  assert.equal(probes(sandbox).length, 2);
});

test("accepts a result without a version when this call probed the install", async () => {
  resetConfig();
  const sandbox = fakeSandbox({
    respond: () => ({
      stdout: JSON.stringify({ content: [{ type: "text", text: "ok" }], structuredContent: { response: { data: {} } } }),
    }),
  });
  const result = await tools.close.execute({}, sessionCtx(sandbox, "cache-probed-no-version"));
  assert.deepEqual(result, {});
  assert.equal(probes(sandbox).length, 1);
});

test("coalesces concurrent cold probes in one session", async () => {
  resetConfig();
  const sandbox = fakeSandbox();
  const ctx = sessionCtx(sandbox, "cache-concurrent");
  await Promise.all([
    tools.close.execute({}, ctx),
    tools.open.execute({ url: "https://example.com" }, ctx),
  ]);
  assert.equal(probes(sandbox).length, 1);
  assert.equal(calls(sandbox).length, 2);
});

test("re-probes and reinstalls after the sandbox drops the CLI", async () => {
  resetConfig({ installSystemDependencies: false });
  const commands = [];
  let version = AGENT_BROWSER_SANDBOX_VERSION;
  const run = async ({ command }) => {
    commands.push(command);
    if (command.endsWith(" --version 2>/dev/null")) {
      return version === undefined
        ? { exitCode: 127, stdout: "", stderr: "" }
        : { exitCode: 0, stdout: `agent-browser ${version}\n`, stderr: "" };
    }
    if (command.includes("npm install -g ")) {
      version = AGENT_BROWSER_SANDBOX_VERSION;
      return { exitCode: 0, stdout: "", stderr: "" };
    }
    if (command.includes(" mcp call ")) {
      return version === undefined
        ? { exitCode: 127, stdout: "", stderr: "agent-browser: command not found" }
        : { exitCode: 0, stdout: OK({}), stderr: "" };
    }
    return { exitCode: 0, stdout: "", stderr: "" };
  };
  const ctx = { getSandbox: async () => ({ run }), session: { id: "cache-rebuilt-sandbox" } };
  await tools.close.execute({}, ctx);
  version = undefined;
  await assert.rejects(() => tools.close.execute({}, ctx), /does not support `mcp call`/);
  await tools.close.execute({}, ctx);
  assert.ok(commands.some((command) => command.includes("npm install -g agent-browser@")));
  resetConfig();
});

/** A sandbox whose `run` can be told to reject with an error that is not a version mismatch. */
function failingSandbox() {
  const commands = [];
  let failure;
  const run = async ({ command }) => {
    commands.push(command);
    if (command.endsWith(" --version 2>/dev/null")) {
      return {
        exitCode: 0,
        stdout: `agent-browser ${AGENT_BROWSER_SANDBOX_VERSION}\n`,
        stderr: "",
      };
    }
    if (failure !== undefined) throw failure;
    return { exitCode: 0, stdout: OK({}), stderr: "" };
  };
  return {
    commands,
    sandbox: { run },
    failWith(error) {
      failure = error;
    },
  };
}

test("re-probes after a cached call rejects with an unrelated error", async () => {
  resetConfig();
  const sandbox = failingSandbox();
  const ctx = { getSandbox: async () => sandbox.sandbox, session: { id: "cache-unrelated-error" } };
  await tools.close.execute({}, ctx);
  sandbox.failWith(new Error("sandbox transport closed"));
  await assert.rejects(() => tools.close.execute({}, ctx), /sandbox transport closed/);
  sandbox.failWith(undefined);
  await tools.close.execute({}, ctx);
  // A rejection that was not a version mismatch still left the install unconfirmed.
  assert.equal(probes(sandbox).length, 2);
});

test("re-probes after the sandbox session cannot be opened", async () => {
  resetConfig();
  const sandbox = failingSandbox();
  let failure;
  const ctx = {
    getSandbox: async () => {
      if (failure !== undefined) throw failure;
      return sandbox.sandbox;
    },
    session: { id: "cache-session-open-fails" },
  };
  await tools.close.execute({}, ctx);
  failure = new Error("eve session expired");
  await assert.rejects(() => tools.close.execute({}, ctx), /eve session expired/);
  failure = undefined;
  await tools.close.execute({}, ctx);
  assert.equal(probes(sandbox).length, 2);
});

test("keeps the cached check when the tool itself reports an error", async () => {
  resetConfig();
  let results = 0;
  const sandbox = fakeSandbox({
    respond: () => {
      results += 1;
      return results === 2
        ? { exitCode: 1, stdout: FAILED("Element not found") }
        : { stdout: OK({}) };
    },
  });
  const ctx = sessionCtx(sandbox, "cache-tool-error");
  await tools.close.execute({}, ctx);
  await assert.rejects(() => tools.close.execute({}, ctx), /Element not found/);
  await tools.close.execute({}, ctx);
  // The failed tool still proved which CLI ran, so the check still holds.
  assert.equal(probes(sandbox).length, 1);
});

test("tells the caller the next call probes instead of asking for a replay", async () => {
  resetConfig();
  let results = 0;
  const sandbox = fakeSandbox({
    respond: () => {
      results += 1;
      if (results !== 2) return { stdout: OK({}) };
      const { _meta: _unused, ...withoutVersion } = JSON.parse(OK({}));
      return { stdout: JSON.stringify(withoutVersion) };
    },
  });
  const ctx = sessionCtx(sandbox, "cache-no-replay-hint");
  await tools.close.execute({}, ctx);
  await assert.rejects(
    () => tools.close.execute({}, ctx),
    (error) => {
      assert.match(error.message, /the next call probes the sandbox install again/);
      assert.doesNotMatch(error.message, /retry/i);
      return true;
    },
  );
  // The call that already ran is never repeated.
  assert.equal(calls(sandbox).length, 2);
});

/** A sandbox whose `--version` prints `stdout` and whose installs succeed. */
function printingSandbox(stdout) {
  const commands = [];
  const run = async ({ command }) => {
    commands.push(command);
    if (command.endsWith(" --version 2>/dev/null")) {
      return { exitCode: 0, stdout, stderr: "" };
    }
    if (command.includes("npm install -g ")) {
      return { exitCode: 0, stdout: "", stderr: "" };
    }
    return { exitCode: 0, stdout: OK({}), stderr: "" };
  };
  return { commands, sandbox: { run } };
}

const unreadableVersion = (error) => {
  assert.match(error.message, /not a version this package can read/);
  assert.ok(!error.message.includes("missing"), error.message);
  return true;
};

test("reports a custom install it cannot read instead of reinstalling on every call", async () => {
  resetConfig({ installSpec: "agent-browser@0.45.1", installSystemDependencies: false });
  const { commands, sandbox } = printingSandbox(
    `agent-browser v${AGENT_BROWSER_SANDBOX_VERSION}\n`,
  );
  const ctx = { getSandbox: async () => sandbox, session: { id: "cache-unreadable-install-spec" } };
  for (let attempt = 0; attempt < 2; attempt += 1) {
    await assert.rejects(
      () => tools.close.execute({}, ctx),
      (error) => {
        unreadableVersion(error);
        assert.ok(
          error.message.includes(`printed "agent-browser v${AGENT_BROWSER_SANDBOX_VERSION}"`),
          error.message,
        );
        return true;
      },
    );
  }
  // One probe per call, no install and no tool call.
  assert.equal(probes({ commands }).length, 2);
  assert.ok(!commands.some((command) => command.includes("npm install -g")));
  assert.equal(calls({ commands }).length, 0);
  resetConfig();
});

test("reports a custom binary it cannot read", async () => {
  resetConfig({ binary: "/opt/agent-browser", installSystemDependencies: false });
  const { commands, sandbox } = printingSandbox(
    `agent-browser v${AGENT_BROWSER_SANDBOX_VERSION}\n`,
  );
  const ctx = { getSandbox: async () => sandbox, session: { id: "cache-unreadable-binary" } };
  await assert.rejects(
    () => tools.close.execute({}, ctx),
    (error) => {
      unreadableVersion(error);
      assert.match(error.message, /\/opt\/agent-browser --version in the sandbox printed/);
      return true;
    },
  );
  assert.ok(!commands.some((command) => command.includes("npm install -g")));
  resetConfig();
});

test("does not call an unreadable version missing after a reinstall", async () => {
  resetConfig({ installSystemDependencies: false });
  const { commands, sandbox } = printingSandbox(
    `agent-browser v${AGENT_BROWSER_SANDBOX_VERSION}\n`,
  );
  const ctx = { getSandbox: async () => sandbox, session: { id: "cache-unreadable-reinstalled" } };
  await assert.rejects(() => tools.close.execute({}, ctx), unreadableVersion);
  // The default install is repaired once, then probed again: still unreadable.
  assert.equal(probes({ commands }).length, 2);
  assert.ok(commands.some((command) => command.includes("npm install -g agent-browser@")));
  resetConfig();
});

test("evicts the least recently verified session", async () => {
  resetConfig();
  const sandbox = fakeSandbox();
  const run = (id) => tools.close.execute({}, sessionCtx(sandbox, id));
  for (let index = 0; index < 256; index += 1) await run(`cache-evict-${index}`);
  assert.equal(probes(sandbox).length, 256);
  // A 257th session evicts the least recently verified one, session 0.
  await run("cache-evict-extra");
  assert.equal(probes(sandbox).length, 257);
  // The most recently verified session is still cached.
  await run("cache-evict-255");
  assert.equal(probes(sandbox).length, 257);
  // The evicted session probes again, and that re-insert makes it the newest.
  await run("cache-evict-0");
  assert.equal(probes(sandbox).length, 258);
  await run("cache-evict-0");
  assert.equal(probes(sandbox).length, 258);
  // So the next eviction takes session 1, not the session just revisited.
  await run("cache-evict-1");
  assert.equal(probes(sandbox).length, 259);
  await run("cache-evict-0");
  assert.equal(probes(sandbox).length, 259);
});

test("passes access config as arguments and server settings as environment", async () => {
  resetConfig({
    allowedDomains: ["example.com", "*.example.com"],
    caCert: "/etc/ssl/certs/proxy-ca.pem",
    contentBoundaries: true,
    maxOutputChars: 5000,
    proxy: "http://proxy.example.com:8080",
    useSystemCa: true,
  });
  const sandbox = fakeSandbox();
  await tools.close.execute({}, fakeCtx(sandbox));
  const command = sandbox.commands.at(-1);
  assert.ok(command.startsWith("AGENT_BROWSER_PROXY=http://proxy.example.com:8080 "), command);
  assert.ok(command.includes("AGENT_BROWSER_CONTENT_BOUNDARIES=1 "), command);
  assert.ok(command.includes("AGENT_BROWSER_MAX_OUTPUT=5000 "), command);
  assert.deepEqual(parseCall(command).args, {
    session: "eve-default",
    allowedDomains: ["example.com", "*.example.com"],
    caCert: "/etc/ssl/certs/proxy-ca.pem",
    useSystemCa: true,
  });
  resetConfig();
});

test("model input cannot override app-owned arguments", async () => {
  resetConfig({ session: "shared" });
  const sandbox = fakeSandbox();
  await tools.close.execute({ session: "other", allowedDomains: [] }, fakeCtx(sandbox));
  const { args } = parseCall(sandbox.commands.at(-1));
  assert.equal(args.session, "shared");
  assert.equal(args.allowedDomains, undefined);
  resetConfig();
});

test("can explicitly clear retained CA trust", async () => {
  resetConfig({ clearCaCert: true });
  const sandbox = fakeSandbox();
  await tools.close.execute({}, fakeCtx(sandbox));
  assert.equal(parseCall(sandbox.commands.at(-1)).args.clearCaCert, true);
  resetConfig();
});

test("rejects config CA selection with a simultaneous clear", async () => {
  resetConfig({ caCert: "/etc/ssl/certs/proxy-ca.pem", clearCaCert: true });
  await assert.rejects(
    tools.close.execute({}, fakeCtx(fakeSandbox())),
    /Cannot use caCert with clearCaCert/,
  );
  resetConfig();
});

test("quotes arguments for the shell", async () => {
  resetConfig();
  const sandbox = fakeSandbox();
  await tools.fill.execute({ selector: "#q", text: "it's $HOME" }, fakeCtx(sandbox));
  assert.equal(parseCall(sandbox.commands.at(-1)).args.text, "it's $HOME");
});

test("surfaces tool errors from the CLI", async () => {
  resetConfig();
  const sandbox = fakeSandbox({ respond: () => ({ exitCode: 1, stdout: FAILED("Element not found") }) });
  await assert.rejects(
    () => tools.click.execute({ selector: "#nope" }, fakeCtx(sandbox)),
    /agent_browser_click failed: Element not found/,
  );
});

test("surfaces invalid calls from the CLI", async () => {
  resetConfig();
  const sandbox = fakeSandbox({
    respond: () => ({ exitCode: 2, stdout: JSON.stringify({ error: { code: -32602, message: "bad" } }) }),
  });
  await assert.rejects(() => tools.close.execute({}, fakeCtx(sandbox)), /failed: bad/);
});

test("fails loudly when the sandbox runs another agent-browser minor", async () => {
  resetConfig();
  const sandbox = fakeSandbox({ respond: () => ({ stdout: OK({}, "9.9.0") }) });
  await assert.rejects(
    () => tools.close.execute({}, fakeCtx(sandbox)),
    /agent-browser 9\.9\.0 in the sandbox does not match @agent-browser\/eve/,
  );
});

test("shows the install hint when another minor rejects the call", async () => {
  resetConfig();
  const sandbox = fakeSandbox({
    respond: () => ({
      exitCode: 2,
      stdout: JSON.stringify({
        _meta: { agentBrowserVersion: "9.9.0" },
        error: { code: -32602, message: "Unknown tool: agent_browser_close" },
      }),
    }),
  });
  await assert.rejects(
    () => tools.close.execute({}, fakeCtx(sandbox)),
    /agent-browser 9\.9\.0 in the sandbox does not match[\s\S]*Install agent-browser@/,
  );
});

test("explains when the sandbox CLI predates mcp call", async () => {
  resetConfig();
  const sandbox = fakeSandbox({
    respond: () => ({ exitCode: 1, stdout: "", stderr: "Unknown mcp option: call" }),
  });
  await assert.rejects(
    () => tools.close.execute({}, fakeCtx(sandbox)),
    /does not support `mcp call`[\s\S]*Unknown mcp option: call/,
  );
});

test("throws a helpful error when no sandbox is available", async () => {
  resetConfig();
  await assert.rejects(
    () => tools.close.execute({}, { getSandbox: async () => null }),
    /require an eve sandbox/,
  );
});

test("snapshot retries once on a transient CDP error", async () => {
  resetConfig();
  let calls = 0;
  const sandbox = fakeSandbox({
    respond: () => {
      calls += 1;
      return calls === 1
        ? { exitCode: 1, stdout: FAILED("CDP error: No node with given id found") }
        : { stdout: OK({ snapshot: "- button [ref=e1]" }) };
    },
  });
  const output = await tools.snapshot.execute({}, fakeCtx(sandbox));
  assert.equal(output.snapshot, "- button [ref=e1]");
  assert.equal(calls, 2);
});

test("snapshot does not retry non-CDP errors", async () => {
  resetConfig();
  let calls = 0;
  const sandbox = fakeSandbox({
    respond: () => {
      calls += 1;
      return { exitCode: 1, stdout: FAILED("Browser not launched") };
    },
  });
  await assert.rejects(() => tools.snapshot.execute({}, fakeCtx(sandbox)), /Browser not launched/);
  assert.equal(calls, 1);
});

test("screenshot inlines the image and hides it from the model", async () => {
  resetConfig();
  const sandbox = fakeSandbox({ respond: () => ({ stdout: OK({ path: "/workspace/shot.png" }) }) });
  sandbox.readBinaryFile = async ({ path }) => {
    assert.equal(path, "/workspace/shot.png");
    return new Uint8Array([137, 80, 78, 71]);
  };
  const output = await tools.screenshot.execute({}, fakeCtx(sandbox));
  assert.equal(output.path, "/workspace/shot.png");
  assert.ok(output.imageDataUrl.startsWith("data:image/png;base64,"), output.imageDataUrl);
  const modelOutput = await tools.screenshot.toModelOutput(output);
  assert.equal(modelOutput.type, "json");
  assert.equal(modelOutput.value.imageDataUrl, undefined);
  // The image is already shown to the user, so the model gets neither the
  // base64 nor the sandbox path it might otherwise echo into its reply.
  assert.equal(modelOutput.value.path, undefined);
  assert.match(modelOutput.value.screenshot, /displayed to the user/);
});

test("screenshot still works when the sandbox cannot read files back", async () => {
  resetConfig();
  const sandbox = fakeSandbox({ respond: () => ({ stdout: OK({ path: "/workspace/shot.png" }) }) });
  const output = await tools.screenshot.execute({}, fakeCtx(sandbox));
  assert.equal(output.path, "/workspace/shot.png");
  assert.equal(output.imageDataUrl, undefined);
  // Without an inline image the user has no other way to locate the file,
  // so the model keeps the path.
  const modelOutput = await tools.screenshot.toModelOutput(output);
  assert.equal(modelOutput.value.path, "/workspace/shot.png");
});

test("screenshot skips inlining when disabled in config", async () => {
  resetConfig({ inlineScreenshots: false });
  const sandbox = fakeSandbox({ respond: () => ({ stdout: OK({ path: "/workspace/shot.png" }) }) });
  sandbox.readBinaryFile = async () => new Uint8Array([1]);
  const output = await tools.screenshot.execute({}, fakeCtx(sandbox));
  assert.equal(output.imageDataUrl, undefined);
  resetConfig();
});

test("errors instead of hanging when the sandbox stops responding", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  resetConfig({ autoInstall: false });
  const sandbox = { run: () => new Promise(() => {}) };
  const rejection = assert.rejects(
    () => tools.close.execute({}, fakeCtx(sandbox)),
    /did not respond within 180s/,
  );
  // Let the async chain reach sandbox.run and arm the deadline timer.
  await new Promise((resolve) => setImmediate(resolve));
  t.mock.timers.tick(180_001);
  await rejection;
});

test("errors instead of hanging when the install probe stops responding", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  resetConfig();
  const sandbox = { run: () => new Promise(() => {}) };
  const rejection = assert.rejects(
    () => tools.close.execute({}, fakeCtx(sandbox)),
    /The browser install probe did not respond within 180s/,
  );
  // Let the async chain reach the probe's sandbox.run and arm the deadline timer.
  await new Promise((resolve) => setImmediate(resolve));
  t.mock.timers.tick(180_001);
  await rejection;
});

test("mount factory validates config", () => {
  assert.throws(() => extension({ maxOutputChars: -1 }));
  resetConfig();
});
