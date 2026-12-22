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
            new UnconfirmedInstallError(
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
 * not reach the sandbox, did not finish, or its result cannot prove which CLI
 * ran. The caller drops the cached check for the session so the next call
 * probes again and can reinstall. A failed call is never replayed, because the
 * tool may already have run.
 */
class UnconfirmedInstallError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "UnconfirmedInstallError";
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
  // Set once this call's own result proves which CLI ran. Until then the call
  // has not confirmed the install, whatever the failure looks like.
  let installConfirmed = false;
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
      throw new UnconfirmedInstallError(
        `agent-browser in the sandbox does not support \`mcp call\`. Install agent-browser@${AGENT_BROWSER_SANDBOX_VERSION} or set installSpec to it.\n${
          (raw.stderr ?? "").trim() || (raw.stdout ?? "").trim()
        }`,
      );
    }
    assertResultVersion(result._meta?.agentBrowserVersion, install.requireResultVersion);
    // The result proved which CLI ran, so the session's check holds from here on.
    installConfirmed = true;
    if (result.error !== undefined) {
      throw new Error(`agent-browser ${tool} failed: ${result.error.message}`);
    }
    if (result.isError === true) {
      const text = result.content?.find((part) => part.type === "text")?.text ?? "unknown error";
      throw new Error(`agent-browser ${tool} failed: ${text}`);
    }
    return (result.structuredContent?.response?.data ?? null) as TData;
  } catch (error) {
    // The sandbox can be rebuilt beneath a live session, so any call that did
    // not confirm the install stops counting: the next call probes and can
    // reinstall. This call already reached the sandbox, so it is never retried
    // here; the tool may have run.
    if (!installConfirmed) {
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
    throw new UnconfirmedInstallError(
      `agent-browser in the sandbox returned a result without a usable version, so the install check could not be confirmed. This call already ran, so it is not repeated here: the next call probes the sandbox install again and can reinstall.`,
    );
  }
  if (!matchesPackageMinor(version)) {
    throw versionMismatchError(version);
  }
}

/** The catalog this package ships describes one agent-browser minor; another minor may take different arguments. */
function versionMismatchError(installed: string): UnconfirmedInstallError {
  return new UnconfirmedInstallError(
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
    throw new UnconfirmedInstallError(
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
const verifiedInstalls = new Set<string>();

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

function rememberVerifiedInstall(key: string | undefined): void {
  if (key === undefined) {
    return;
  }
  // Reinsert so the oldest entry stays the least recently verified one.
  verifiedInstalls.delete(key);
  verifiedInstalls.add(key);
  if (verifiedInstalls.size > MAX_VERIFIED_INSTALLS) {
    const oldest = verifiedInstalls.values().next().value;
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
  const probe = await probeVersion(sandbox, ctx.abortSignal);
  if (probe.kind === "version" && matchesPackageMinor(probe.version)) {
    rememberVerifiedInstall(key);
    return;
  }
  // A custom spec or binary is the app's own install, so reinstalling it would
  // repeat on every call and cannot fix what the probe found. Report it instead.
  const userOwned = config.installSpec !== undefined || config.binary !== "agent-browser";
  if (probe.kind !== "missing" && userOwned) {
    throw probeError(probe);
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
  if (reinstalled.kind !== "version" || !matchesPackageMinor(reinstalled.version)) {
    throw probeError(reinstalled);
  }
  rememberVerifiedInstall(key);
}

/** What a version probe found: nothing runnable, output this package cannot read, or a version. */
type ProbeResult =
  | { readonly kind: "missing" }
  | { readonly kind: "unreadable"; readonly output: string }
  | { readonly kind: "version"; readonly version: string };

/** The error for a probe that did not confirm a matching install. */
function probeError(probe: ProbeResult): Error {
  if (probe.kind === "version") {
    return versionMismatchError(probe.version);
  }
  if (probe.kind === "missing") {
    return versionMismatchError("missing");
  }
  return unreadableVersionError(probe.output);
}

/**
 * The binary ran but printed something that is not a plain version, so the
 * package cannot tell which build it is and a reinstall is not the answer.
 */
function unreadableVersionError(output: string): UnconfirmedInstallError {
  const printed = output.split("\n")[0]?.trim() ?? "";
  return new UnconfirmedInstallError(
    `${extension.config.binary} --version in the sandbox printed ${
      printed === "" ? "nothing" : `"${printed}"`
    }, which is not a version this package can read, so the sandbox install check could not be confirmed. Check the configured binary and installSpec: @agent-browser/eve ${AGENT_BROWSER_SANDBOX_VERSION} expects that command to print an agent-browser version like ${AGENT_BROWSER_SANDBOX_VERSION}.`,
  );
}

/**
 * The probe result for the sandbox: a plain version, a binary that is not
 * there, or output this package cannot read. The last two are kept apart so a
 * custom binary printing `agent-browser v0.45.1` is reported rather than
 * mistaken for a missing install and reinstalled on every call.
 */
async function probeVersion(
  sandbox: EveSandboxSession,
  abortSignal?: AbortSignal,
): Promise<ProbeResult> {
  const probe = await withDeadline(
    sandbox.run({
      abortSignal,
      command: `${quoteShellArg(extension.config.binary)} --version 2>/dev/null`,
    }),
    "The browser install probe",
  );
  if ((probe.exitCode ?? 0) !== 0) {
    return { kind: "missing" };
  }
  const output = (probe.stdout ?? "").trim();
  const version = readVersion(output.split(/\s+/).at(-1) ?? "");
  if (version === undefined) {
    return { kind: "unreadable", output };
  }
  return { kind: "version", version };
}
