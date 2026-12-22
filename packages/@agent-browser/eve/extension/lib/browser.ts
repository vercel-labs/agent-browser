import { AGENT_BROWSER_SANDBOX_VERSION, quoteShellArg } from "@agent-browser/sandbox";
import { installAgentBrowser, type EveSandboxSession } from "./sandbox";

import extension from "../extension";

/** Structural subset of eve's tool context — every eve `ctx` satisfies it. */
export interface BrowserToolContext {
  readonly abortSignal?: AbortSignal;
  /** The durable eve session; its id identifies the sandbox the tools share. */
  readonly session?: { readonly id?: string } | undefined;
  getSandbox(): PromiseLike<EveSandboxSession | null | undefined>;
}

export const SELECTOR_HINT =
  'Element selector: a ref from the snapshot tool like "@e12" (most reliable), a CSS selector like "#login .submit", "text=Sign in", or "xpath=//button[1]".';

/**
 * Upper bound on acquiring the sandbox session and on a single command run.
 * The sandbox layer can occasionally wedge while (re)opening a session; an
 * unbounded await leaves the whole turn stuck on a running tool forever.
 * Generous enough for a cold template-backed session create.
 */
const SANDBOX_DEADLINE_MS = 180_000;

async function withDeadline<T>(work: PromiseLike<T>, label: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      work,
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => {
          reject(
            new StaleInstallError(
              `${label} did not respond within ${SANDBOX_DEADLINE_MS / 1000}s. The browser sandbox may be starting up or unavailable — try again shortly.`,
            ),
          );
        }, SANDBOX_DEADLINE_MS);
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

interface McpCallResult {
  // Untrusted: parsed from sandbox output, so the version is validated by shape.
  readonly _meta?: { readonly agentBrowserVersion?: unknown };
  readonly content?: readonly { readonly text?: string; readonly type: string }[];
  readonly error?: { readonly message: string };
  readonly isError?: boolean;
  readonly structuredContent?: { readonly response?: { readonly data?: unknown } | null };
}

/**
 * A failure that leaves the sandbox install check unconfirmed: the call could
 * not run, or its result cannot prove which CLI ran. The caller drops the
 * cached check for the session so the next call probes again and can reinstall.
 * A failed call is never replayed, because the tool may already have run.
 */
class StaleInstallError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "StaleInstallError";
  }
}

/**
 * Run one agent-browser MCP tool in the eve sandbox with `agent-browser mcp
 * call` and return the `data` payload of its CLI response. Each call is its
 * own process, so nothing outlives the tool call; browser state lives in the
 * session daemon. Throws when the sandbox is unavailable, the installed CLI
 * does not match this package, or the tool reports an error.
 */
export async function runMcpTool<TData = unknown>(
  ctx: BrowserToolContext,
  tool: string,
  args: Record<string, unknown>,
): Promise<TData> {
  const key = installKey(ctx);
  try {
    const sandbox = await requireSandbox(ctx);
    const install = await ensureInstalled(ctx, sandbox);

    const config = extension.config;
    const command = [
      ...configEnv(),
      quoteShellArg(config.binary),
      "mcp",
      "call",
      quoteShellArg(tool),
      quoteShellArg(JSON.stringify(args)),
    ].join(" ");
    const raw = await withDeadline(
      sandbox.run({ abortSignal: ctx.abortSignal, command }),
      "The browser command",
    );

    let result: McpCallResult;
    try {
      result = JSON.parse((raw.stdout ?? "").trim().split("\n").at(-1) ?? "") as McpCallResult;
    } catch {
      throw new StaleInstallError(
        `agent-browser in the sandbox does not support \`mcp call\`. Install agent-browser@${AGENT_BROWSER_SANDBOX_VERSION} or set installSpec to it.\n${
          (raw.stderr ?? "").trim() || (raw.stdout ?? "").trim()
        }`,
      );
    }
    assertResultVersion(result._meta?.agentBrowserVersion, install.requireResultVersion);
    if (result.error !== undefined) {
      throw new Error(`agent-browser ${tool} failed: ${result.error.message}`);
    }
    if (result.isError === true) {
      const text = result.content?.find((part) => part.type === "text")?.text ?? "unknown error";
      throw new Error(`agent-browser ${tool} failed: ${text}`);
    }
    return (result.structuredContent?.response?.data ?? null) as TData;
  } catch (error) {
    // The sandbox can be rebuilt beneath a live session, so a check the sandbox
    // itself contradicts stops counting: the next call probes and reinstalls.
    if (error instanceof StaleInstallError) {
      forgetVerifiedInstall(key);
    }
    throw error;
  }
}

/**
 * Checks the CLI version a result reports. Every result that carries one is
 * checked; a result from a call that did not probe the sandbox itself (its
 * install was verified earlier in the session, or a concurrent call verified
 * it) has to carry a well formed, matching version, since nothing else proves
 * which CLI ran.
 */
function assertResultVersion(reported: unknown, requireVersion: boolean): void {
  const version = readVersion(reported);
  if (version === undefined) {
    if (!requireVersion) {
      return;
    }
    throw new StaleInstallError(
      `agent-browser in the sandbox returned a result without a usable version, so the install check could not be confirmed. Retry the call so the sandbox install is probed again.`,
    );
  }
  if (!matchesPackageMinor(version)) {
    throw versionMismatchError(version);
  }
}

/** The catalog this package ships describes one agent-browser minor; another minor may take different arguments. */
function versionMismatchError(installed: string): StaleInstallError {
  return new StaleInstallError(
    `agent-browser ${installed} in the sandbox does not match @agent-browser/eve ${AGENT_BROWSER_SANDBOX_VERSION}. Install agent-browser@${AGENT_BROWSER_SANDBOX_VERSION} or set installSpec to it.`,
  );
}

/** The form the CLI prints for `--version` and for `_meta.agentBrowserVersion`. */
const VERSION_PATTERN = /^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/;

/** The version as a plain string, or undefined when the value is not one. */
function readVersion(value: unknown): string | undefined {
  if (typeof value !== "string") {
    return undefined;
  }
  const version = value.trim();
  return VERSION_PATTERN.test(version) ? version : undefined;
}

function matchesPackageMinor(version: string): boolean {
  const minor = (v: string) => v.split(".").slice(0, 2).join(".");
  return minor(version) === minor(AGENT_BROWSER_SANDBOX_VERSION);
}

/** Server-level settings that MCP tool arguments cannot carry. */
function configEnv(): string[] {
  const config = extension.config;
  const env: string[] = [];
  if (config.proxy !== undefined) env.push(`AGENT_BROWSER_PROXY=${quoteShellArg(config.proxy)}`);
  if (config.contentBoundaries) env.push("AGENT_BROWSER_CONTENT_BOUNDARIES=1");
  if (config.maxOutputChars !== undefined) {
    env.push(`AGENT_BROWSER_MAX_OUTPUT=${config.maxOutputChars}`);
  }
  return env;
}

async function requireSandbox(ctx: BrowserToolContext): Promise<EveSandboxSession> {
  const sandbox = await withDeadline(ctx.getSandbox(), "The sandbox session");
  if (sandbox === null || sandbox === undefined) {
    throw new StaleInstallError(
      "The browser tools require an eve sandbox. Configure agent/sandbox.ts in the consuming agent.",
    );
  }
  return sandbox;
}

interface InstallCheck {
  /**
   * Whether this result must report a matching version itself, because no probe
   * ran during this call: the install was verified earlier in the session, or a
   * concurrent call in the same session verified it.
   */
  readonly requireResultVersion: boolean;
}

async function ensureInstalled(
  ctx: BrowserToolContext,
  sandbox: EveSandboxSession,
): Promise<InstallCheck> {
  if (!extension.config.autoInstall) {
    return { requireResultVersion: false };
  }
  return installIfMissingOrStale(ctx, sandbox);
}

/**
 * Sandbox installs already verified as matching, keyed by eve session. eve
 * builds a fresh sandbox proxy on every `getSandbox()` call, so the session id
 * is the only stable handle on one sandbox; probing once per session instead of
 * once per tool call saves one sandbox exec per call. Tool results still carry
 * the CLI version and are checked on every call, so a sandbox rebuilt beneath a
 * live session fails loudly rather than running another minor.
 */
const verifiedInstalls = new Map<string, string>();

/** A process serves many sessions, so keep the most recently verified ones only. */
const MAX_VERIFIED_INSTALLS = 256;

/**
 * The cache key for one sandbox, or undefined when the context carries no
 * session id and every call has to probe. App-owned config decides which binary
 * is probed and which spec a reinstall targets, so both are part of the key.
 */
function installKey(ctx: BrowserToolContext): string | undefined {
  const id = ctx.session?.id;
  if (id === undefined || id === "") {
    return undefined;
  }
  const config = extension.config;
  return [id, config.binary, config.installSpec ?? ""].join("\u0000");
}

function rememberVerifiedInstall(key: string | undefined, version: string): void {
  if (key === undefined) {
    return;
  }
  // Reinsert so the oldest entry stays the least recently verified one.
  verifiedInstalls.delete(key);
  verifiedInstalls.set(key, version);
  if (verifiedInstalls.size > MAX_VERIFIED_INSTALLS) {
    const oldest = verifiedInstalls.keys().next().value;
    if (oldest !== undefined) {
      verifiedInstalls.delete(oldest);
    }
  }
}

function forgetVerifiedInstall(key: string | undefined): void {
  if (key !== undefined) {
    verifiedInstalls.delete(key);
  }
}

/** Cold probes and installs in flight, so parallel tool calls in one session share them. */
const pendingInstalls = new Map<string, Promise<void>>();

async function installIfMissingOrStale(
  ctx: BrowserToolContext,
  sandbox: EveSandboxSession,
): Promise<InstallCheck> {
  const key = installKey(ctx);
  if (key === undefined) {
    await verifyAndInstall(ctx, sandbox);
    return { requireResultVersion: false };
  }
  if (verifiedInstalls.has(key)) {
    return { requireResultVersion: true };
  }
  const pending = pendingInstalls.get(key);
  if (pending !== undefined) {
    await pending;
    return { requireResultVersion: true };
  }
  const started = verifyAndInstall(ctx, sandbox).finally(() => {
    if (pendingInstalls.get(key) === started) {
      pendingInstalls.delete(key);
    }
  });
  pendingInstalls.set(key, started);
  await started;
  return { requireResultVersion: false };
}

/** Probes the sandbox install, reinstalling it when it is missing or another minor. */
async function verifyAndInstall(ctx: BrowserToolContext, sandbox: EveSandboxSession): Promise<void> {
  const config = extension.config;
  const key = installKey(ctx);
  const installed = await probeVersion(sandbox, ctx.abortSignal);
  if (installed !== undefined && matchesPackageMinor(installed)) {
    rememberVerifiedInstall(key, installed);
    return;
  }
  // Reinstalling a custom spec or binary would repeat on every call, so report the mismatch instead.
  const userOwned = config.installSpec !== undefined || config.binary !== "agent-browser";
  if (installed !== undefined && userOwned) {
    throw versionMismatchError(installed);
  }
  await withDeadline(
    installAgentBrowser(sandbox, {
      abortSignal: ctx.abortSignal,
      installBrowser: config.installBrowser,
      installSpec: config.installSpec,
      installSystemDependencies: config.installSystemDependencies,
    }),
    "Installing agent-browser",
  );
  const reinstalled = await probeVersion(sandbox, ctx.abortSignal);
  if (reinstalled === undefined || !matchesPackageMinor(reinstalled)) {
    throw versionMismatchError(reinstalled ?? "missing");
  }
  rememberVerifiedInstall(key, reinstalled);
}

/** The installed CLI version, or undefined when the binary is missing. */
async function probeVersion(
  sandbox: EveSandboxSession,
  abortSignal?: AbortSignal,
): Promise<string | undefined> {
  const probe = await withDeadline(
    sandbox.run({
      abortSignal,
      command: `${quoteShellArg(extension.config.binary)} --version 2>/dev/null`,
    }),
    "The browser install probe",
  );
  if ((probe.exitCode ?? 0) !== 0) {
    return undefined;
  }
  return readVersion((probe.stdout ?? "").trim().split(/\s+/).at(-1) ?? "");
}
