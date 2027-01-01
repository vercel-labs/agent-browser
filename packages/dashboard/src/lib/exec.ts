export interface ExecResult {
  success: boolean;
  exit_code: number | null;
  stdout: string;
  stderr: string;
}

export async function execCommand(args: string[]): Promise<ExecResult> {
  try {
    const resp = await fetch("/api/exec", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ args }),
    });
    return resp.json();
  } catch {
    return {
      success: false,
      exit_code: null,
      stdout: "",
      stderr: "Network error: dashboard server unreachable",
    };
  }
}

export function sessionArgs(session: string, ...args: string[]): string[] {
  return ["--session", session, ...args];
}

export function evalOutput(res: ExecResult, session: string): { result?: string; error?: string } {
  const reply = res.stdout ? JSON.parse(res.stdout) : {};
  const error = [reply.error, reply.warning, res.stderr.trim()].filter(Boolean).join("\n");
  if (!res.success) return { error: error || "command failed" };
  const { result, unserializable, confirmation_id: id, action } = reply.data;
  if (id) {
    const cli = `agent-browser --session ${session}`;
    const steps = `Confirmation required:\n  ${action}\n  Run: ${cli} confirm ${id}\n  Or:  ${cli} deny ${id}`;
    return { error: [steps, error].filter(Boolean).join("\n") };
  }
  return { result: unserializable ?? JSON.stringify(result, null, 2), error };
}

export async function killSession(session: string): Promise<{ success: boolean; killed_pid?: number }> {
  try {
    const resp = await fetch("/api/kill", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ session }),
    });
    return resp.json();
  } catch {
    return { success: false };
  }
}
