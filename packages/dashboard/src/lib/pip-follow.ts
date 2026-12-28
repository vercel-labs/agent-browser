/** Follow decision for the PiP view: which session it streams next. */

export interface FollowCandidate {
  port: number;
  since: number;
}

export interface FollowDecision {
  /** The session that must stay ahead before the view switches to it. */
  ahead: FollowCandidate | null;
  /** The session to follow now, or `null` to stay where it is. */
  switchTo: number | null;
}

export interface FollowInput {
  ports: number[];
  lastCommandAt: Map<number, number>;
  activePort: number;
  ahead: FollowCandidate | null;
  now: number;
  /** A takeover holds the followed session so human input cannot land elsewhere. */
  pinned: boolean;
  hysteresisMs: number;
}

/**
 * Which session the view follows on one tick. A session that acted more
 * recently than the followed one only becomes the leader after it has stayed
 * ahead for `hysteresisMs`.
 *
 * While a takeover is pinned nothing switches: the human is typing and clicking
 * into the followed browser, so moving the window would send the rest of their
 * input to a different session. Following resumes once the takeover ends, and
 * its hysteresis starts again from there.
 */
export function decideFollow(input: FollowInput): FollowDecision {
  const { ports, lastCommandAt, activePort, ahead, now, pinned, hysteresisMs } = input;
  if (pinned) return { ahead: null, switchTo: null };
  const activeAt = lastCommandAt.get(activePort) ?? 0;
  let leader: number | null = null;
  for (const port of ports) {
    const at = lastCommandAt.get(port) ?? 0;
    if (port !== activePort && at > activeAt && (leader === null || at > (lastCommandAt.get(leader) ?? 0))) {
      leader = port;
    }
  }
  if (leader === null) return { ahead: null, switchTo: null };
  if (ahead?.port !== leader) return { ahead: { port: leader, since: now }, switchTo: null };
  if (now - ahead.since >= hysteresisMs) return { ahead: null, switchTo: leader };
  return { ahead, switchTo: null };
}
