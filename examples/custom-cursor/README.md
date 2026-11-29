# Custom cursor overlay

`clicky-cursor.js` is an **init script** that draws a large, visible mouse cursor
(with a click ripple) into any page the agent drives. The built-in `--cursor`
flag renders a small, fixed pointer only while recording; this overlay is bigger,
customizable, and works during live streaming too — useful for demos and
screen-recorded walkthroughs where the viewer should clearly see where the agent
is clicking.

The cursor follows the real pointer, so it moves smoothly when you drive the page
with human-like motion (`--human`).

## Usage

Register it as an init script when you open a session, then move/click as usual:

```bash
agent-browser --init-script ./examples/custom-cursor/clicky-cursor.js open https://example.com
agent-browser mouse move 400 300 --human
agent-browser click @e3 --human        # a ripple fires on each click
```

Pair it with recording to capture a polished walkthrough:

```bash
agent-browser record start ./demo.webm --fps 20
# ... drive the page with --human clicks ...
agent-browser record stop
```

## Notes

- **Trusted Types / CSP:** the cursor is built with a CSS `background-image`
  (SVG data URI) rather than `innerHTML`, so it works on sites that enforce a
  Trusted Types policy (e.g. YouTube), where `innerHTML` assignment is blocked.
- It re-injects itself on navigation and recreates the element if the page
  removes it, so it survives SPA route changes.
- The overlay is purely visual and `pointer-events: none`, so it never
  intercepts clicks.

## Customizing

Edit the top of `clicky-cursor.js`:

- **Color** — change `fill='%232b7fff'` (URL-encoded `#2b7fff`) in the `SVG`
  string, and the ripple's `rgba(43,127,255,...)` border/background colors.
- **Size** — change the `width`/`height` (`38px`) on `#__ab_cursor` and the SVG.
- **Ripple size/speed** — tweak the `@keyframes __abrip` end size and the
  `.6s` animation duration.
