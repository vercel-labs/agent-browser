# Custom cursor overlay

A large, visible mouse cursor with a click ripple, drawn into any page the agent drives, via an init script. The built-in `--cursor` flag renders a small, fixed pointer only while recording. This overlay is bigger, colorable, and works during live streaming too, which helps for demos and screen-recorded walkthroughs where the viewer should clearly see where the agent is clicking.

The cursor follows the real pointer, so it moves smoothly when you drive the page with human-like motion (`--human`).

## Preview

Set the color with `window.__AB_CURSOR_COLOR`. The built-in presets:

![Cursor color presets](screenshots/cursor-colors.svg)

## Files

- `cursor-presets.js`: the one file you edit. It holds the on/off toggle, the chosen color, and the color palette.
- `clicky-cursor.js`: the overlay itself. It reads the values from `cursor-presets.js`. If that file is not loaded, it falls back to a built-in blue.

## Usage

Load the presets file before the overlay, then move and click as usual:

```bash
agent-browser \
  --init-script ./examples/custom-cursor/cursor-presets.js \
  --init-script ./examples/custom-cursor/clicky-cursor.js \
  open https://example.com
agent-browser mouse move 400 300 --human
agent-browser click @e3 --human
```

A ripple fires on each click. Pair it with recording to capture a walkthrough:

```bash
agent-browser record start ./demo.webm --fps 20
agent-browser click @e3 --human
agent-browser record stop
```

## Choosing a color or turning it off

Edit `cursor-presets.js`:

- Color: set `window.__AB_CURSOR_COLOR` to a preset name (`blue`, `red`, `green`, `purple`, `orange`, `black`, `white`) or any `#rrggbb` hex value.
- Add presets: add entries to `window.__AB_CURSOR_PRESETS`.
- Turn it off: set `window.__AB_CURSOR_ENABLED` to `false`. The overlay does nothing, so agent-browser's built-in `--cursor` pointer is used instead.

You can skip the presets file and set these globals another way, such as a different init script, as long as they are set before `clicky-cursor.js` runs.

## Notes

- Trusted Types and CSP: the cursor is built with a CSS `background-image` (an SVG data URI) instead of `innerHTML`, so it works on sites that enforce a Trusted Types policy, such as YouTube, where `innerHTML` is blocked.
- It re-injects itself on navigation and recreates the element if the page removes it, so it survives single-page-app route changes.
- The overlay is visual only and uses `pointer-events: none`, so it never intercepts clicks.
