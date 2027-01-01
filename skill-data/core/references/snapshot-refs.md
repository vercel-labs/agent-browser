# Snapshot and Refs

Compact element references that reduce context usage dramatically for AI agents.

**Related**: [commands.md](commands.md) for full command reference, [SKILL.md](../SKILL.md) for quick start.

## Contents

- [How Refs Work](#how-refs-work)
- [Snapshot Command](#the-snapshot-command)
- [Using Refs](#using-refs)
- [Ref Lifecycle](#ref-lifecycle)
- [Best Practices](#best-practices)
- [Ref Notation Details](#ref-notation-details)
- [Troubleshooting](#troubleshooting)

## How Refs Work

Traditional approach:
```
Full DOM/HTML → AI parses → CSS selector → Action (~3000-5000 tokens)
```

agent-browser approach:
```
Compact snapshot → @refs assigned → Direct interaction (~200-400 tokens)
```

## The Snapshot Command

```bash
# Basic snapshot (shows page structure)
agent-browser snapshot

# Interactive snapshot (-i flag) - RECOMMENDED
agent-browser snapshot -i
```

`-s` scopes a snapshot to every match of a CSS selector, or to the subtree of a ref from an earlier snapshot: `snapshot -s @e4 -i` prints a card's heading, links, and buttons without the rest of the page. A ref scope reaches into iframes and closed shadow roots, keeps the refs you already hold, and leaves refs outside it valid. A ref whose element is gone or hidden fails with `stale_ref`; take a new snapshot.

Compact snapshots (`-c`) keep visible text, status text, and their direct ancestors. Empty sibling branches are removed. Interactive snapshots (`-i`) filter out noninteractive content. MCP snapshots default to interactive; set `interactive: false` to retain visible text and status text.

While a visible modal dialog (`aria-modal="true"` on a `dialog` or `alertdialog`) is open, a snapshot without a selector shows only the content inside the topmost one, the way a screen reader ignores the page behind it. The topmost dialog is the one the browser paints last, so nesting depth, DOM order, and `z-index` do not decide it on their own. A dialog that is closed, hidden, transparent, off-canvas, clipped, or has no size does not hide the page, and `-s "<selector>"` keeps an explicit scope.

Add `--observe` to a command that changes the page to get the change report without a second call: the reply carries `data.observation` (`result.observation` in a `batch` row), which is the same full, unchanged, or delta snapshot `snapshot --delta` returns. A later explicit `snapshot` in a `batch` suppresses it. On Chrome/CDP the observation first waits a short, bounded time for the XHR, fetch, script, and document requests the command started, then adds `data.observation.network` with `waitedMs`, `settled`, `requests`, `pending` (first five open requests, `pendingMore` for the rest), `failed` (first five 4xx/5xx or transport failures, `failedMore` for the rest), and `pageErrors` (up to three one-line uncaught exceptions). Text output renders one line per signal inside the content boundary: `network: waited ...`, `network: still loading ...`, `network: failed ...`, `network: settle incomplete` when `settled` is false with nothing pending (dropped events, a closed stream, or a request cap), and `page error: ...`. A policy that denies `network` drops the object or keeps only `pageErrors`.

To read the position or an attribute of many refs, use `snapshot --boxes --attr data-testid --json` instead of one `get box` or `get attr` per ref. Each entry in `refs` then has `box` (the same numbers as `get box`) and `attrs`. Repeat `--attr` for more attributes. Both need Chrome and JSON output, and cannot be combined with `--delta`. An action policy for `get` applies to them too.

### Snapshot Output Format

```
Page: Example Site - Home
URL: https://example.com

@e1 [header]
  @e2 [nav]
    @e3 [a] "Home"
    @e4 [a] "Products"
    @e5 [a] "About"
  @e6 [button] "Sign In"

@e7 [main]
  @e8 [h1] "Welcome"
  @e9 [form]
    @e10 [input type="email"] placeholder="Email"
    @e11 [input type="password"] placeholder="Password"
    @e12 [button type="submit"] "Log In"

@e13 [footer]
  @e14 [a] "Privacy Policy"
```

### Hints for ambiguous controls

A control with an empty accessible name, or a name shared with another ref in the same snapshot, gets a hint read from the DOM after its ref:

```
- link [ref=e1] hint="img:cart"
- button [ref=e2] hint="icon:icon-trash; in:Blue mug"
- button [ref=e3] hint="icon:fa-heart; in:Blue mug"
- button [ref=e4] hint="img:pencil; id:edit-btn; in:Blue mug"
- textbox "Email" [ref=e5] hint="name:login-email"
- textbox "Email" [ref=e6] hint="name:newsletter-email"
```

Hints are on by default in every snapshot mode and also appear in the `snapshot` text of `--json` output. A hint is not the accessible name, so `find role <role> --name` and stale-ref recovery ignore it: act on these elements by ref. Iframe refs never get a hint, and a control with nothing to read prints no hint.

## Using Refs

Once you have refs, interact directly:

```bash
# Click the "Sign In" button
agent-browser click @e6

# Fill email input
agent-browser fill @e10 "user@example.com"

# Fill password
agent-browser fill @e11 "password123"

# Submit the form
agent-browser click @e12
```

## Ref Lifecycle

Same-document updates preserve refs for surviving DOM elements. Replaced elements and page or iframe document replacements invalidate the corresponding refs. Invalidated IDs are never recycled within the browser session. JSON snapshot responses list refs that disappeared in `removedRefs`. Virtual accessibility nodes have snapshot-local refs.

`back` and `forward` are the exception to document replacement. When Chrome restores a document you snapshotted earlier from its back/forward cache, or a step stays in the same document, the refs issued for that document stay valid, including refs inside same-origin iframes and cross-origin OOPIFs. Chrome caches up to 6 documents per tab. A restored ref is checked when an action uses it, so a node the page removed or replaced after the restore fails as stale instead of matching by role and name. Any other navigation replaces the refs and fails with `Ref @eN is from a document that is no longer loaded`.

Refs belong to the tab they were snapshotted on. When the active tab changes, by `tab t2` or by following a tab a click opened, the previous tab's refs stop working and the next action fails with `Unknown ref: e2` until you run `snapshot` on the new active tab.

A ref keeps pointing at its DOM node while that node exists. If the node was replaced, agent-browser falls back to the one element with the same role and name, but only when the ref was unique in its snapshot. When duplicates make the match ambiguous, the action fails without acting. Run `snapshot` again and use a fresh ref.

A ref whose element is gone and cannot be recovered reports the JSON `code` `stale_ref` on Chrome, Firefox, and WebDriver Classic. `Unknown ref: eN` has no code: the ref was never issued on this tab, or a navigation or a newer snapshot discarded it. Take a new snapshot in both cases.

If a snapshot fails because its scope matches nothing, you can still use refs from the last successful snapshot as long as the document has not changed.

```bash
# Get initial snapshot
agent-browser snapshot -i
# @e1 [button] "Next"

# Click triggers page change
agent-browser click @e1

# Re-snapshot after navigation to get new refs. A ref from the previous
# page fails with "Ref @e1 is from a document that is no longer loaded" instead of acting.
# After back or forward, a document Chrome restored from its back/forward cache
# keeps its refs, so the old ref still works.
agent-browser snapshot -i
# @e2 [heading] "Page 2"  ← New element, new ref
```

## Best Practices

### 1. Always Snapshot Before Interacting

```bash
# CORRECT
agent-browser open https://example.com
agent-browser snapshot -i          # Get refs first
agent-browser click @e1            # Use ref

# WRONG
agent-browser open https://example.com
agent-browser click @e1            # Ref doesn't exist yet!
```

### 2. Re-Snapshot After Navigation

```bash
agent-browser click @e5            # Navigates to new page
agent-browser snapshot -i          # Get new refs
agent-browser click @e1            # Use new refs
```

After `back` or `forward`, the refs from a document Chrome restores from its back/forward cache still work, so a new snapshot is optional there.

### 3. Re-Snapshot After Dynamic Changes

```bash
agent-browser click @e1            # Opens dropdown
agent-browser snapshot -i          # See dropdown items
agent-browser click @e7            # Select item
```

### 4. Snapshot Specific Regions

For complex pages, snapshot specific areas:

```bash
# Snapshot just the form
agent-browser snapshot -s @e9
```

## Ref Notation Details

```
@e1 [tag type="value"] "text content" placeholder="hint"
│    │   │             │               │
│    │   │             │               └─ Additional attributes
│    │   │             └─ Visible text
│    │   └─ Key attributes shown
│    └─ HTML tag name
└─ Unique ref ID
```

### Common Patterns

```
@e1 [button] "Submit"                    # Button with text
@e2 [input type="email"]                 # Email input
@e3 [input type="password"]              # Password input
@e4 [a href="/page"] "Link Text"         # Anchor link
@e5 [select]                             # Dropdown
@e6 [textarea] placeholder="Message"     # Text area
@e7 [div class="modal"]                  # Container (when relevant)
@e8 [img alt="Logo"]                     # Image
@e9 [checkbox] checked                   # Checked checkbox
@e10 [radio] selected                    # Selected radio
```

## Iframes

Presentational iframes use the same `Iframe` role for snapshots and stale-ref recovery.

Snapshots automatically detect and inline iframe content. When the main-frame snapshot runs, each `Iframe` node is resolved and its child accessibility tree is included directly beneath it in the output. Refs assigned to elements inside iframes carry frame context, so interactions like `click`, `fill`, and `type` work without manually switching frames.

```bash
agent-browser snapshot -i
# @e1 [heading] "Checkout"
# @e2 [Iframe] "payment-frame"
#   @e3 [input] "Card number"
#   @e4 [input] "Expiry"
#   @e5 [button] "Pay"
# @e6 [button] "Cancel"

# Interact with iframe elements directly using their refs
agent-browser fill @e3 "4111111111111111"
agent-browser fill @e4 "12/28"
agent-browser click @e5
```

**Key details:**
- Nested iframes are expanded up to 4 levels deep
- Cross-origin iframes that block accessibility tree access are silently skipped
- Empty iframes or iframes with no interactive content are omitted from the output
- A cross-origin frame can share the page's renderer process, for example two ports on the same host. That frame has no CDP session of its own, so agent-browser takes the ref's press point from the browser's own box geometry, which stays correct across origin boundaries, frame nesting, and transformed frames. The browser then names the element and frame that would receive that exact point, and the click is refused unless the receiver is the ref itself, an element inside it, a label for it, or the frame the ref embeds
- To scope a snapshot to a single iframe, use `frame @ref` then `snapshot -i`

## Troubleshooting

### "Ref not found" Error

```bash
# Ref may have changed - re-snapshot
agent-browser snapshot -i
```

### Element Not Visible in Snapshot

```bash
# Scroll down to reveal element
agent-browser scroll down 1000
agent-browser snapshot -i

# Or wait for dynamic content
agent-browser wait 1000
agent-browser snapshot -i
```

### "Still scrolling 3s" Warning

```bash
# The page was still moving when the command returned; re-snapshot before acting
agent-browser snapshot -i
```

In Chrome and Firefox, input commands such as `click`, `scroll`, `press`, and `mouse wheel` wait for the scrolling they start to settle before they return, capped at 3 seconds. When the cap expires while the page is still moving, the response carries a `warning` that begins `The page was still scrolling 3s after this command`. Refs, positions, and screenshots from that response can be stale, so run `snapshot` again before acting on them. Scrollers inside shadow roots are not tracked, because `scroll` events do not cross shadow boundaries.

### Too Many Elements

```bash
# Snapshot specific container
agent-browser snapshot -s @e5

# Or use get text for content-only extraction
agent-browser get text @e5
```
