/** CDP input helpers shared by the dashboard viewport and the PiP view. */

/** Anything that reports the four modifier keys, such as a mouse or key event. */
export interface ModifierState {
  altKey: boolean;
  ctrlKey: boolean;
  metaKey: boolean;
  shiftKey: boolean;
}

export interface MouseEventLike extends ModifierState {
  /** The button that changed, as `MouseEvent.button`. */
  button: number;
  /** Bitmask of the buttons still held, as `MouseEvent.buttons`. */
  buttons: number;
  detail: number;
}

export function cdpModifiers(e: ModifierState): number {
  let m = 0;
  if (e.altKey) m |= 1;
  if (e.ctrlKey) m |= 2;
  if (e.metaKey) m |= 4;
  if (e.shiftKey) m |= 8;
  return m;
}

export function cdpButton(btn: number): string {
  switch (btn) {
    case 0: return "left";
    case 1: return "middle";
    case 2: return "right";
    default: return "none";
  }
}

/**
 * CDP `button` for one mouse event. A move reports no button change, so the
 * held buttons decide which one it belongs to; a press or release uses the
 * button that changed.
 */
export function mouseButtonForEvent(e: MouseEventLike, eventType: string): string {
  if (eventType !== "mouseMoved") return cdpButton(e.button);
  if (e.buttons & 1) return "left";
  if (e.buttons & 2) return "right";
  if (e.buttons & 4) return "middle";
  return "none";
}

/**
 * `input_mouse` message for one mouse event. `buttons` is the held-button
 * bitmask, so a drag keeps sending `mouseMoved` with the button down and the
 * page selects text, moves sliders, and completes drag and drop.
 */
export function buildMouseInputMessage(
  e: MouseEventLike,
  eventType: string,
  x: number,
  y: number,
): Record<string, unknown> {
  return {
    type: "input_mouse",
    eventType,
    x,
    y,
    button: mouseButtonForEvent(e, eventType),
    buttons: e.buttons,
    clickCount: eventType === "mousePressed" ? e.detail || 1 : 0,
    modifiers: cdpModifiers(e),
  };
}
