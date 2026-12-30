/** Which session a dashboard view streams. */

/**
 * The session named in a `?session=<name>` query, or `null` when the view is
 * not tied to one.
 */
export function getRequestedSession(search: string): string | null {
  return new URLSearchParams(search).get("session")?.trim() || null;
}

/** A late poll cannot restore a port after disconnect or supersede a newer result. */
export function createSessionPollTracker() {
  let started = 0;
  let applied = 0;
  return {
    start: () => ++started,
    accept(id: number) {
      if (id <= applied) return false;
      applied = id;
      return true;
    },
    invalidate() {
      applied = started;
    },
  };
}

/**
 * The port to stream after a session poll. A view tied to a session only ever
 * gets that session's current port, and 0 while it is not running: falling back
 * to another session would send the viewer's clicks and keys to that browser.
 */
export function selectActivePort(
  sessions: { session: string; port: number }[],
  activePort: number,
  requestedSession: string | null,
): number {
  if (requestedSession !== null) {
    return sessions.find((s) => s.session === requestedSession)?.port ?? 0;
  }
  if (sessions.length > 0 && !sessions.some((s) => s.port === activePort)) {
    return sessions[0].port;
  }
  return activePort;
}

/**
 * The port a view may stream. A `?port=` in the URL is active before the first
 * session poll, so a view tied to a session waits until the session list
 * confirms that the active port belongs to it.
 */
export function getStreamPort(
  activePort: number,
  activeSession: string,
  requestedSession: string | null,
): number {
  return requestedSession === null || activeSession === requestedSession ? activePort : 0;
}
