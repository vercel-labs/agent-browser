"use client";

import { atom } from "jotai";
import { useCallback, useEffect, useRef, useState } from "react";
import { useAtomCallback } from "jotai/utils";
import type { SessionInfo } from "@/types";
import { type ExecResult, execCommand, killSession, sessionArgs } from "@/lib/exec";
import { getDashboardApiPath, getSessionTabsPath } from "@/lib/dashboard-routes";
import { createSessionPollTracker, selectActivePort } from "@/lib/session-select";
import { tabCacheAtom, engineCacheAtom } from "@/store/tabs";
import { disposeChat } from "@/store/chat";
import { streamTabsAtom, streamEngineAtom } from "@/store/stream";

function getPort(): number {
  if (typeof window === "undefined") return 0;
  const params = new URLSearchParams(window.location.search);
  const portParam = params.get("port");
  const port = portParam ? Number.parseInt(portParam, 10) : 0;
  return Number.isInteger(port) && port > 0 ? port : 0;
}

export const newSessionDialogAtom = atom(false);

function getSessionsUrl(): string {
  return getDashboardApiPath("/api/sessions");
}

// ---------------------------------------------------------------------------
// Primitive atoms
// ---------------------------------------------------------------------------

export const activePortAtom = atom(getPort());

export const polledSessionsAtom = atom<SessionInfo[]>([]);

export const pendingSessionsAtom = atom<{ session: string; engine: string; provider?: string }[]>(
  [],
);

export const closingSessionsAtom = atom<Set<string>>(new Set<string>());

// ---------------------------------------------------------------------------
// Derived atoms
// ---------------------------------------------------------------------------

export const sessionsAtom = atom((get) => {
  const polled = get(polledSessionsAtom);
  const pending = get(pendingSessionsAtom);
  const closing = get(closingSessionsAtom);

  const polledNames = new Set(polled.map((s) => s.session));
  const pendingEntries = pending
    .filter((p) => !polledNames.has(p.session))
    .map((p) => ({
      session: p.session,
      port: 0,
      engine: p.engine,
      provider: p.provider,
      pending: true as const,
    }));
  const merged = polled.map((s) =>
    closing.has(s.session) ? { ...s, closing: true as const } : s,
  );
  return [...merged, ...pendingEntries];
});

export const activeSessionInfoAtom = atom((get) => {
  const sessions = get(sessionsAtom);
  const port = get(activePortAtom);
  return sessions.find((s) => s.port === port);
});

export const activeSessionNameAtom = atom(
  (get) => get(activeSessionInfoAtom)?.session ?? "",
);

export const activeExtensionsAtom = atom((get) => {
  const info = get(activeSessionInfoAtom);
  return (
    (info && "extensions" in info ? info.extensions : undefined) ?? []
  );
});

// ---------------------------------------------------------------------------
// Action atoms
// ---------------------------------------------------------------------------

export const createSessionAtom = atom(
  null,
  async (
    _get,
    set,
    { name, engine, provider }: { name: string; engine: string; provider?: string },
  ): Promise<string | null> => {
    set(pendingSessionsAtom, (prev) => [...prev, { session: name, engine, provider }]);
    const args = ["--session", name];
    if (provider) {
      args.push("--provider", provider);
    } else {
      args.push("--engine", engine);
    }
    args.push("open", "https://agent-browser.dev");
    const result = await execCommand(args);
    if (!result.success) {
      set(pendingSessionsAtom, (prev) => prev.filter((p) => p.session !== name));
      killSession(name);
      return parseExecError(result) || "Failed to create session";
    }
    return null;
  },
);

function parseExecError(result: ExecResult): string {
  if (result.stderr) return result.stderr;
  if (result.stdout) {
    try {
      const json = JSON.parse(result.stdout);
      if (json.error) return json.error;
    } catch {
      // stdout wasn't JSON
    }
  }
  return "";
}

export const closeSessionAtom = atom(null, (get, set, port: number) => {
  const sessions = get(sessionsAtom);
  const s = sessions.find((x) => x.port === port)?.session;
  if (s) {
    set(closingSessionsAtom, (prev) => new Set(prev).add(s));
    disposeChat(s);
    execCommand(sessionArgs(s, "close"));
  }
});

export const killSessionAtom = atom(null, (get, set, port: number) => {
  const sessions = get(sessionsAtom);
  const s = sessions.find((x) => x.port === port)?.session;
  if (s) {
    set(closingSessionsAtom, (prev) => new Set(prev).add(s));
    disposeChat(s);
    killSession(s);
  }
});

export const closeAllSessionsAtom = atom(null, (get, set) => {
  const sessions = get(sessionsAtom);
  for (const s of sessions) {
    if (!s.pending && !s.closing) {
      set(closingSessionsAtom, (prev) => new Set(prev).add(s.session));
      disposeChat(s.session);
      execCommand(sessionArgs(s.session, "close"));
    }
  }
});

export const closeTabAtom = atom(
  null,
  (get, _set, { port, tabRef }: { port: number; tabRef: string }) => {
    const sessions = get(sessionsAtom);
    const s = sessions.find((x) => x.port === port)?.session;
    if (s) execCommand(sessionArgs(s, "tab", "close", tabRef));
  },
);

export const addTabAtom = atom(null, (get, _set, port: number) => {
  const sessions = get(sessionsAtom);
  const s = sessions.find((x) => x.port === port)?.session;
  if (s) execCommand(sessionArgs(s, "tab", "new"));
});

export const switchTabAtom = atom(
  null,
  (get, _set, { port, tabRef }: { port: number; tabRef: string }) => {
    const sessions = get(sessionsAtom);
    const s = sessions.find((x) => x.port === port)?.session;
    if (s) execCommand(sessionArgs(s, "tab", tabRef));
  },
);

/** Prune pending/closing once the polled list confirms them */
const reconcileSessionsAtom = atom(
  null,
  (get, set) => {
    const polled = get(polledSessionsAtom);
    const polledNames = new Set(polled.map((s) => s.session));

    set(pendingSessionsAtom, (prev) => {
      const next = prev.filter((p) => !polledNames.has(p.session));
      return next.length === prev.length ? prev : next;
    });

    set(closingSessionsAtom, (prev) => {
      const next = new Set(prev);
      for (const name of prev) {
        if (!polledNames.has(name)) next.delete(name);
      }
      return next.size === prev.size ? prev : next;
    });
  },
);

// ---------------------------------------------------------------------------
// Sync hook
// ---------------------------------------------------------------------------

/**
 * Polls the session list. With `requestedSession` the active port only ever
 * points at that session; otherwise the first session is selected by default.
 */
export function useSessionsSync(pollInterval = 5000, requestedSession: string | null = null) {
  const failCountRef = useRef(0);
  const timerRef = useRef<ReturnType<typeof setInterval> | null>(null);
  const [polls] = useState(createSessionPollTracker);

  const invalidate = useAtomCallback(
    useCallback((_get, set) => {
      polls.invalidate();
      set(activePortAtom, 0);
    }, [polls]),
  );

  const reconcile = useAtomCallback(
    useCallback((_get, set) => {
      set(reconcileSessionsAtom);
    }, []),
  );

  const fetchSessions = useAtomCallback(
    useCallback(
      async (get, set) => {
        const id = polls.start();
        try {
          const resp = await fetch(getSessionsUrl());
          if (resp.ok) {
            const data: SessionInfo[] = await resp.json();
            data.sort((a, b) => a.session.localeCompare(b.session));
            if (!polls.accept(id)) return;
            failCountRef.current = 0;
            const names = new Set(data.map((x) => x.session));
            for (const prev of get(polledSessionsAtom)) {
              if (!names.has(prev.session)) disposeChat(prev.session);
            }
            set(polledSessionsAtom, data);

            // Reconcile pending/closing
            reconcile();

            // Seed engine cache from session list
            const engineCache = get(engineCacheAtom);
            const nextEngine = { ...engineCache };
            let engineChanged = false;
            for (const s of data) {
              if (s.engine && !nextEngine[s.port]) {
                nextEngine[s.port] = s.engine;
                engineChanged = true;
              }
            }
            if (engineChanged) set(engineCacheAtom, nextEngine);

            set(
              activePortAtom,
              selectActivePort(get(sessionsAtom), get(activePortAtom), requestedSession),
            );

            // Poll tabs for all sessions
            for (const s of data) {
              try {
                const tabsResp = await fetch(getSessionTabsPath(s.port)).catch(
                  () => null,
                );
                if (tabsResp?.ok) {
                  const tabs = await tabsResp.json();
                  set(tabCacheAtom, (prev) => ({ ...prev, [s.port]: tabs }));
                }
              } catch {
                // Session unreachable
              }
            }

            return;
          }
        } catch {
          // Server unreachable
        }
        if (!polls.accept(id)) return;
        failCountRef.current++;
        if (failCountRef.current >= 2) set(polledSessionsAtom, []);
      },
      [polls, reconcile, requestedSession],
    ),
  );

  useEffect(() => {
    fetchSessions();
    timerRef.current = setInterval(fetchSessions, pollInterval);
    return () => {
      if (timerRef.current) clearInterval(timerRef.current);
      polls.invalidate();
    };
  }, [fetchSessions, pollInterval, polls]);

  return invalidate;
}
