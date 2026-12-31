# Command Reference

Complete reference for all agent-browser commands. For quick start and common patterns, see SKILL.md. Unknown commands exit with status 1, including when you request command help.

These commands reject unknown flags and use the same `--` boundary. Navigation: `open`, `goto`, `navigate`, `back`, `forward`, `reload`, `pushstate`. Interaction: `click`, `dblclick`, `hover`, `focus`, `check`, `uncheck`, `drag`, `scroll`, `scrollintoview`, `tap`. Capture and files: `screenshot`, `pdf`, `download`, `record start|restart`. Inspection and state: `snapshot`, `frame`, `highlight`, `console`, `errors`, `trace start|stop`, `profiler start|stop`, `state save|load|list|clear|show|clean`, `network`, `flow steps|list`, `react`, `vitals`, `close`, `inspect`. Operands of `select`, `upload`, `press`, `keydown`, `keyup`, `keyboard`, `set`, `clipboard`, `auth`, `webmcp`, `dialog`, `tab`, `skills` and `plugin` also follow a leading `--`; a lone `--` stays an operand. Put flags before `--`; values after `--` are positional. Commands that accept negative numbers take them directly. Other commands may validate options differently.

## Linux dependencies

On Linux, `agent-browser install --with-deps` installs system dependencies with the detected package manager. It runs that package manager directly as root and uses `sudo` for non-root users. If you are not root and `sudo` is unavailable, it reports that root privileges or `sudo` are required.

## Navigation

```bash
agent-browser open            # Launch browser (no navigation); stays on about:blank.
                              # Pair with `network route` or `cookies set --curl` to
                              # stage state before the first navigation.
agent-browser open <url>      # Launch + navigate (aliases: goto, navigate)
                              # Supports: https://, http://, file://, about:, data://
                              # Auto-prepends https:// if no protocol given
agent-browser read [url]      # Fetch agent-readable text, or read rendered active-tab DOM
                              # Explicit URLs send Accept: text/markdown, then try .md if needed
                              # Walks ancestor paths for llms.txt before HTML fallback
                              # --llms and --require-md without URL use the active tab URL
                              # --filter narrows page content to matching heading sections
                              # Honors --allowed-domains, --content-boundaries, and --max-output
                              # Invalid --max-output values warn and keep the previous limit
                              # Options: --raw, --require-md, --outline, --llms <index|full>, --filter, --timeout <ms>
agent-browser back            # Go back. Refs from a document Chrome restores from its
                              # back/forward cache stay valid on CDP only; BiDi and
                              # Classic report refsValid: false
agent-browser forward         # Go forward (same ref rules as back)
agent-browser reload          # Reload page
agent-browser pushstate <url> # SPA client-side navigation. Auto-detects
                              # window.next.router.push (triggers RSC fetch on Next.js);
                              # falls back to history.pushState + popstate/navigate events.
agent-browser close           # Close browser (aliases: quit, exit)
agent-browser connect 9222    # Connect to browser via CDP port
```

After `connect`, the session stays attached until `agent-browser close`. Later commands without a connection flag run against the same browser, as if you passed `--cdp` again. If that browser goes away, commands fail instead of launching a local one.

If the debugging port is not open yet, `connect` and `--cdp` wait up to 2 seconds for it before failing.

### Pre-navigation setup (one-turn batch)

```bash
agent-browser batch \
  "open" \
  "network route * --abort --resource-type script" \
  "cookies set --curl cookies.curl --domain localhost" \
  "navigate http://localhost:3000/target"
```

Put global flags such as `--init-script` and `--enable` only on the outer batch invocation, never inside an item. Inside an item, `--` separates command flags from literal values only for commands that support `--` as an end-of-options marker. For those commands, put command flags before `--`; a path or selector after `--` is literal. Other commands may treat `--` as data. For example, the item `screenshot body -- --draft.png` passes `--draft.png` as the path.

Batch items cannot run `close --all`, `quit --all`, or `exit --all`; run the command outside the batch instead.

```bash
agent-browser --enable react-devtools batch "open" "navigate data:text/html,<h1>hi</h1>"
agent-browser batch "open https://example.com" "screenshot body -- --draft.png"
```

`open` with no URL gives you a clean launch so interception rules and cookies can take effect on the *first* real navigation. Pass `--init-script <path>` at launch to install a script before navigation. Use this flow for SSR-only debug (`--resource-type script`), protected-origin auth, or capturing fresh `react suspense`/`vitals` state without noise from a prior page.

With `--json`, `--omit-command` replaces each `command` array with a stable zero-based `index` field on success, failure, or `--bail`; default output is unchanged. This only removes command arrays and does not make output safe for secrets. Errors and response data are unchanged: `type` echoes typed text, and `get value`/`eval` may return input values. The MCP `agent_browser_batch` tool accepts `omitCommand: true`.

## Snapshot (page analysis)

```bash
agent-browser snapshot            # Full accessibility tree
agent-browser snapshot -i         # Interactive elements only (recommended)
agent-browser snapshot -c         # Compact output
agent-browser snapshot -d 3       # Limit depth to 3
agent-browser snapshot -s "#main" # Scope to every match of a CSS selector
agent-browser snapshot -s @e4     # Scope to the subtree of a ref from an earlier snapshot
agent-browser snapshot --delta     # Full state once, then bounded structural deltas
agent-browser snapshot --delta --full # Force full state and refresh baseline
```

Delta history is per tab and option set. Responses are `full`, `unchanged`, or `delta`; URL changes or large deltas return full state. For a delta, apply `changes` (`add`, `remove`, `replace`) to ref metadata. Split the previous tree on newlines, splice `treeChange.lines` at zero-based `startLine`, replacing `deleteCount` lines, then join with newlines. Apply both parts to `baseRevision` before advancing to `revision`; use `--full` if the baseline is unavailable.

Add `--observe` (or `AGENT_BROWSER_OBSERVE=1`) to a command that changes the page and the reply carries that same `full`, `unchanged`, or `delta` body as `data.observation`, so one call both acts and reports the change. In `batch`, each row keeps it under `result.observation`. The observation is skipped with a `skipped` reason (`dialog`, `policy`, `confirmation_required`, `unsupported_engine`), and a failed capture sets `error`; neither changes the command's own `success`, `warning`, or `code`, and the capture is bounded by a timeout. After `frame <ref>`, the observation is one plain full snapshot of that frame and leaves the revision series unchanged. In `batch`, only the last item that changes the page is observed, and an explicit `snapshot` after it suppresses the observation. Enable it once with `"observe": true` in `~/.agent-browser/config.json`; `--observe=false` turns it off for one invocation, and the auto-discovered project config cannot enable it.

On Chrome/CDP the observation first settles the requests the command itself started: XHR, fetch, script, and document requests are tracked for up to 1.5 s, with a short quiet window after the last one, so a fetch that renders after a click belongs to the same delta. That wait is best effort; it ignores deferred timers and does not guarantee the DOM has rendered. When the policy allows `network`, `data.observation.network` reports `waitedMs`, `settled`, `requests`, `pending` (the first five still open, with `pendingMore` counting the rest), `failed` (the first five 4xx/5xx or transport failures, with `failedMore`), and `pageErrors` (up to three one-line uncaught exceptions). Request URLs keep their path and lose the query, fragment, credentials, and matrix parameters. Text output adds one line per signal: `network: waited ...`, `network: still loading ...`, `network: failed ...`, `network: settle incomplete` when `settled` is false with nothing pending (dropped events, a closed stream, or a request cap), and `page error: ...`. A policy that denies `network` omits the object, or keeps only `pageErrors` when `errors` is still allowed.

A ref is tied to the document it was issued in. After a page load or an iframe navigation or removal (a click, script or redirect), using that ref fails with `Ref @eN is from a document that is no longer loaded`; snapshot again. A snapshot taken while the document is being replaced fails with `The document changed while the snapshot was being captured`; run it again. Refs survive same-document changes such as `pushState` and DOM updates.

`back` and `forward` keep the refs of a document Chrome restores from its back/forward cache, or of a document the step stays in, including refs inside same-origin iframes and cross-origin OOPIFs. Chrome caches up to 6 documents per tab. A restored ref is checked when an action uses it, so a node the page removed or replaced after the restore fails as stale instead of matching by role and name. Any other navigation, including a page sent with `Cache-Control: no-store`, fails with `Ref @eN is from a document that is no longer loaded`.

## Interactions (use @refs from snapshot)

```bash
agent-browser click @e1           # Click
agent-browser click @e1 --new-tab # Click and open in new tab
agent-browser click @e1 --button right  # Right-click (fires contextmenu)
agent-browser click @e1 --button middle  # Middle-click (fires auxclick)
agent-browser click @e1 --modifiers control,shift  # Hold keys during the click
agent-browser dblclick @e1        # Double-click
agent-browser dblclick @e1 --modifiers shift  # Double-click with Shift held
agent-browser focus @e1           # Focus element
agent-browser fill @e2 "text"     # Clear and fill (date/time/color/range set directly, color takes any CSS color; errors if readonly, disabled or not text)
agent-browser type @e2 "text"     # Type without clearing (--clear on a readonly field is an error)
agent-browser press Enter         # Press key (alias: key)
agent-browser press Control+a     # Key combination; dialogOpened: true if a dialog interrupts it
agent-browser keydown Shift       # Hold key down
agent-browser keyup Shift         # Release key
agent-browser hover @e1           # Hover
agent-browser check @e1           # Check checkbox
agent-browser uncheck @e1         # Uncheck checkbox
agent-browser select @e1 "value"  # Select by visible label or value; an ambiguous string is an error, use --by value|label
agent-browser select @e1 "a" "b"  # Select multiple options
# On a custom ARIA combobox/listbox (Radix, Headless UI), select opens it and clicks the
# role=option whose name or value matches; no match errors, with the options in data.options (page content),
# and a matched aria-disabled option errors instead of being clicked.
agent-browser scroll down 500     # Scroll page (default: down 300px); reports the deltas that moved
agent-browser scrollintoview @e1  # Scroll element into view (alias: scrollinto)
agent-browser drag @e1 @e2        # Drag and drop
agent-browser upload @e1 file.pdf # Upload files (relative to cwd; errors: file_not_found, not_file_input)
```

On Firefox, HTML5 drag-and-drop uses synthetic DOM events, so handlers that require trusted drag events are unsupported; other pointer dragging uses native pointer input.

`scroll` and `scrollintoview` pass `behavior: 'instant'`, so they land on the target before the next read even when the page sets CSS `scroll-behavior: smooth`, or when the session is attached to a browser that keeps its own smooth scrolling. Without `--selector`, `scroll` moves the frame selected by `frame`, and `scrollintoview` resolves its selector there. `--smooth-scrolling` omits `behavior: 'instant'` and keeps the animation, and an attached browser takes it in place without reconnecting. On WebDriver Classic, `scroll` reports the active frame position, and `--smooth-scrolling` applies to `scrollintoview`.

In Chrome and Firefox, input commands that can start a scroll of their own, such as `click`, `scroll`, `press`, and `mouse wheel`, return after that scrolling settles, capped at 3 seconds. If the page is still scrolling at the cap, the response carries a `warning` that begins `The page was still scrolling 3s after this command`. Run `snapshot` again before acting on refs or positions from that response.

Firefox cancels an HTTP auth challenge that the session has no credentials for, so the page loads the server's 401 response instead of waiting on a browser prompt. Run `set credentials` before you open the page.

Pointer commands inside an iframe that has a CSS transform can miss their target.

`type` focuses the element without clearing its current value. Printable characters are inserted as text, or sent as key events when the focus does not take inserted text (a canvas app, or the page body); Enter, Tab, and line breaks use key events. Use `fill` to replace the current value.

On Firefox, `fill`, `type`, `check`, `uncheck`, and `select` run the same prechecks, refusal codes, and warnings as Chrome, and `select --by value|label` restricts matching. `check` and `uncheck` target the checkbox control itself rather than its label or wrapper, refuse covered checkboxes, and use a DOM click for hidden native checkboxes. `fill` and `type` return `dialogOpened: true` when interrupted by a page dialog. `press`, `clipboard copy`, and `clipboard paste` do the same, and release the keys they still owe once the dialog closes. `keydown`, `keyup`, `keyboard type`, and `keyboard inserttext` do not wait for a dialog.

`upload` fails with `file_not_found` when a path does not exist and with `not_file_input` when the target is not a file input; relative paths resolve against the current directory. `diff snapshot` compares against the last snapshot taken on the tab with that snapshot's options, failing with `no_baseline` when there is none and `baseline_mismatch` when a named option differs. `diff screenshot --full` and `diff url --full` are not supported over WebDriver Classic, and `diff url --selector` scopes snapshots only.

For `fill` and `type`, put options before the optional `--` marker. Text after the marker is literal, including values that look like flags. For example, `agent-browser fill @e2 -- --json` fills with `--json`, and `agent-browser type @e2 --clear --delay 10 -- --clear` clears the field, then types `--clear`. MCP `agent_browser_fill` and `agent_browser_type` pass typed `text` values literally, so they do not need the marker.

MCP tools pass typed values literally where they are emitted as positionals (`fill` and `type` text, `select` values, `press` and `keyboard` text, `auth save` and `auth login` names and credential values, `webmcp invoke` tool names, `webmcp result` invocation ids, `plugin run` names and request types, and the other covered commands; `frameId` for `webmcp invoke` is still refused when it starts with `-`). In every other free-form field (for example storage, cookie, credential and wait values, and option values), MCP refuses a value that equals a global CLI token or has the form `--<global>=...`, such as `-v`, `-q`, `-p`, `--help`, `--session` or `--json=1`, because the CLI could read it as a global flag. Examples: `wait_for_text "--help"`, `storage_set` with value `-v`, `cookies_set` with value `-q`, `set_credentials` with password `-p`, `find` with `action: "fill"` and text `--json`, and `chat "--help"`. There is no workaround for those fields yet; use `agent_browser_fill` for flag-shaped text input. Carrying such values as data in every field is a planned follow-up.

Visible-label matching treats non-breaking and ordinary spaces equivalently.

Clicks fail before dispatch when another element covers the target's click point. The error names the covering element, for example `covered by <div#consent-banner>`. Dismiss or interact with that element, run a fresh snapshot, then retry the original action. Click and dblclick fail, instead of reporting success, when the element is hidden, disabled, or outside the viewport. `click --new-tab` opens the link's URL directly, so these checks do not apply to it.

A click or dblclick result includes `dialogOpened: true` when a page dialog interrupts the action. On Firefox, this also applies to `tap` and `drag`; an interrupted drag returns `dragged: false`, and with `--no-auto-dialog` a `dblclick` whose first click opens a dialog delivers the second click after the dialog closes. `press`, `clipboard copy`, and `clipboard paste` report `dialogOpened: true` the same way, and release the keys they still owe once the dialog closes. Other keyboard commands do not wait for a dialog. Resolve the dialog before sending the next page action.

`scroll` reports the movement it measured, for example `{"scrolled": true, "x": 0, "y": 120}`, from the element or page that actually moved; the target is tried first, even when it hides its overflow, and an ancestor that hides its overflow is skipped.

`--button` presses `left` (default), `right`, `middle`, `back`, or `forward`; a right click fires the page's `contextmenu` event and a middle click fires `auxclick`. `--modifiers` holds `alt`, `control` (alias `ctrl`), `meta` (aliases `cmd`, `command`), and `shift` during the click, joined by a comma or a plus, such as `control,shift`. Flags go before or after the selector, unknown flags are rejected, and `--new-tab` cannot be combined with `--button` or `--modifiers`. `dblclick` takes `--button`, `--modifiers`, and `--human`, follows the session input mode, and sends two full clicks, so the page receives `click`, `click`, `dblclick`. On macOS, `control` click opens the context menu, so use `meta` for a click that opens a link in a new tab; on Windows and Linux that key is `control`.

## Get Information

```bash
agent-browser get text @e1        # Get element text
agent-browser get html @e1        # Get innerHTML
agent-browser get value @e1       # Get input value
agent-browser get attr @e1 href   # Get attribute
agent-browser get title           # Get page title
agent-browser get url             # Get current URL
agent-browser get cdp-url         # CDP WebSocket URL of a running browser (never launches)
agent-browser get count ".item"   # Count matching elements
agent-browser get box @e1         # Get bounding box
agent-browser get styles @e1      # Get computed styles (font, color, bg, etc.)
```

`get attr` prints the attribute value, and an empty line when the attribute is missing, the way `get value` prints an empty line for an empty field. With `--json`, a missing attribute is `null`, so a script can tell it apart from an attribute that holds the text `null`.

A batch containing only `get cdp-url` commands also skips browser launch. A mixed batch can launch a browser for its other commands.

## Check State

```bash
agent-browser is visible @e1      # Check if visible
agent-browser is enabled @e1      # Check if enabled
agent-browser is checked @e1      # Check if checked
```

## Screenshots and PDF

```bash
agent-browser screenshot          # Save to temporary directory
agent-browser screenshot path.png # Save to specific path
agent-browser screenshot --full   # Full page
agent-browser screenshot --if-changed # Recommended: skip unchanged images to save tokens
agent-browser screenshot --threshold 0.01 # Ignore changes affecting at most 1% of pixels
agent-browser screenshot body -- --draft.png # Literal path starting with -
agent-browser pdf output.pdf      # Save as PDF
```

`--threshold <0-1>` implies `--if-changed`. Conditional history is isolated by tab and capture scope. JSON responses include `changed`, `revision`, `pixelChangeRatio`, and `threshold`; `path` is present only when the change exceeds the threshold. The first capture for a scope is always changed.

Headless Chromium screenshots hide native scrollbars for consistent image output. Pass `--hide-scrollbars false` when launching to keep native scrollbars visible.

## Video Recording

```bash
agent-browser open https://example.com     # Launch a browser session first
agent-browser record start ./demo.webm    # Start recording the current page at 30 fps
agent-browser click @e1                   # Perform actions
agent-browser record stop                 # Stop and save video
agent-browser record restart ./take2.webm # Stop current + start new

agent-browser record start ./scroll.webm --fps 60  # 60 fps for motion-heavy takes
agent-browser record start ./soak.webm --fps 10    # Lower rate for long sessions
agent-browser tab new https://example.com          # Open a separate tab first if you want the recording there
agent-browser record start ./demo.webm --cursor    # Add an animated mouse pointer
agent-browser record start ./demo.webm --contact-sheet # Save a timestamped PNG summary
```

Needs `ffmpeg` on PATH; use a path with an extension. `--fps` accepts 1 to 60 and defaults to 30. `--contact-sheet-threshold <0-1>` adjusts keyframe sensitivity and implies `--contact-sheet`.

## Wait

```bash
agent-browser wait @e1                     # Wait for element
agent-browser wait 2000                    # Wait milliseconds
agent-browser wait --text "Success"        # Wait for text (or -t)
agent-browser wait --url "**/dashboard"    # Wait for URL pattern (or -u)
agent-browser wait --load domcontentloaded # Wait for DOMContentLoaded (or -l)
agent-browser wait --load load             # Wait for the load event
agent-browser wait --load networkidle      # Wait for network idle on known-quiet pages
agent-browser wait --fn "window.ready"     # Wait for JS condition (or -f)
```

For selector waits, `--state` accepts `visible`, `hidden`, `attached`, or `detached` and cannot be combined with URL, load, function, text, download, or millisecond wait modes. The global auth-state `--state <path>` remains available before `wait`, as it does before other commands.

After a page-changing action, prefer the selector, text, URL, or JavaScript condition that represents the result you need. Use a lifecycle wait when the lifecycle event is the milestone. `networkidle` is also supported, but use it only for pages known to become quiet because SSE, WebSockets, polling, and long-polling can keep it from resolving. `networkidle` is not supported on WebDriver Classic.

A load-state wait runs for its whole timeout budget, taken from `--timeout` or `AGENT_BROWSER_DEFAULT_TIMEOUT`, and returns an error when it expires.

## Mouse Control

```bash
agent-browser mouse move 100 200      # Move mouse instantly
agent-browser mouse move 600 400 --duration 250 --steps 24
agent-browser mouse move 600 400 --human --seed 42
agent-browser mouse down left         # Press button
agent-browser mouse up left           # Release button
agent-browser mouse move 100 200      # Move over the target
agent-browser mouse wheel 100         # Scroll at the current tracked pointer
```

Use `--human` with `click` or `drag` when pointer-path events matter. Movement starts at the current cursor position and ends at the target; `mouse move --seed` makes the path reproducible. `--duration` is the target total duration, including browser response time; a slow browser can still extend it.

The wheel starts at `0,0`; move the pointer first to scroll elsewhere. Failed wheel dispatches leave the tracked pointer unchanged.

Mouse coordinates and wheel deltas accept finite decimal values; invalid supplied values are rejected. For `mouse wheel`, omitted `dy` and `dx` default to `100` and `0`, respectively, and explicit `0` values are preserved.

## Semantic Locators (alternative to refs)

```bash
agent-browser find role button click --name "Submit"
agent-browser find role heading text --name "Skills"     # implicit roles work: <h2>=heading, <ul>=list, top-level <header>=banner
agent-browser find text "Sign In" click
agent-browser find text "Sign In" click --exact      # Exact match only
agent-browser find label "Email" fill "user@test.com"
agent-browser find placeholder "Search" fill "query"
agent-browser find alt "Logo" click
agent-browser find title "Close" click
agent-browser find testid "submit-btn" click
agent-browser find first ".item" click
agent-browser find last ".item" click
agent-browser find nth 2 "a" hover
```

An action policy or `--confirm-actions` rule for `click`, `fill`, `check`, `hover`, or `gettext` also applies to the `find` action that runs it (`text` counts as `gettext`).

## Browser Settings

```bash
agent-browser set viewport 1920 1080          # Set viewport size (kept across relaunches and new tabs)
agent-browser set viewport 1920 1080 2        # 2x retina (same CSS size, higher res screenshots)
agent-browser set device "iPhone 14"          # Emulate a device: viewport, user agent and touch input (touch events exist after the next navigation)
agent-browser set geo 37.7749 -122.4194       # Set geolocation (alias: geolocation)
agent-browser set offline on                  # Toggle offline mode; also blocks browser-initiated downloads on every tab, popup and iframe
agent-browser set headers '{"X-Key":"v"}'     # Extra HTTP headers
agent-browser set credentials user pass       # HTTP basic auth for current and future tabs (alias: auth)
agent-browser set media dark                  # Emulate color scheme
agent-browser set media light reduced-motion  # Light mode + reduced motion
```

Firefox does not support mobile viewport mode or `set device`. Use `set viewport` plus the `--user-agent` launch flag (or `AGENT_BROWSER_USER_AGENT`) instead of `set device`. Over BiDi, `set media` supports color scheme and reduced motion, but not print media; Firefox supports color scheme and rejects `reduced-motion`.

Viewport scales and geolocation coordinates must be finite numbers.

## Cookies and Storage

```bash
agent-browser cookies                     # Get cookies (Firefox defaults to active page and frames)
agent-browser cookies set name value      # Set cookie
agent-browser cookies clear               # Clear cookies
agent-browser storage local               # Get all localStorage
agent-browser storage local key           # Get specific key
agent-browser storage local set k v       # Set value
agent-browser storage local clear         # Clear all
```

Reads accept at most one key, sets require one key and one value, and clears take no operands. A bare key is shorthand for a one-key read.

Cookie operations are `get` (the default), `set`, and `clear`; unknown operations return an error. Cookie attributes use kebab-case flags such as `--http-only` and `--same-site`. The legacy `--httpOnly` and `--sameSite` spellings remain accepted. When setting one cookie, unknown flags and extra arguments return an error.

```bash
agent-browser cookies set session_id abc123 --http-only --same-site Strict
```

## Network

```bash
agent-browser network route <url>              # Intercept requests
agent-browser network route <url> --abort      # Block requests
agent-browser network route <url> --body '{}'  # Mock response
agent-browser network route <url> --body '{}' --allow-origin https://www.example.com  # Mock a cross-origin API for that page
agent-browser network unroute [url]            # Remove routes
agent-browser network requests                 # View tracked requests
agent-browser network requests --filter api    # Filter requests
agent-browser network request <requestId>      # Full request/response detail incl. body
agent-browser network har start                # Record traffic (embeds text response bodies)
agent-browser network har start --content all  # Embed all bodies (binary as base64)
agent-browser network har start --content none # Sizes and headers only
agent-browser network har stop [output.har]    # Stop and save HAR
```

If HAR export fails, recording and captured requests remain available. Fix the destination and retry `network har stop`.

`har stop` fails with `no_har_recording` when no recording is active, for example after a daemon restart (`close` or idle shutdown).

## Saved flows

Experimental. A run can fail on a page that changed or answers differently each time; when it does, the flow is marked unverified and you continue with the UI.

```bash
agent-browser --capture flow open <url>               # Open a session that records its commands and requests
agent-browser flow steps [--json]                     # Recorded steps: seq, command, URL, request count, ok or failed
agent-browser flow save <name> [--param k=v]... [--output <id>] [--description <text>] [--timeout <ms>]  # Keep first-party JSON requests, turn values into params; --output takes a saved id (s1r1, numbered within the range) or a capture id s<step>r<n>; an id that means two requests is refused
agent-browser flow save <name> --from <seq> --to <seq>  # Save a range of steps
agent-browser flow run <name> [--param k=v]... [--timeout <ms>]  # Send over HTTP, falling back to the page and then a replay (in-page, replay, and session cookies need a CDP session); --timeout bounds the whole run
agent-browser flow run <name> --where field=value --fields a,b.c --limit 5  # Return only matching items and fields
agent-browser flow list [--origin <host>]             # Saved flows, with params and verified state
```

A local Chrome session also records passively, without `--capture flow`, and saves the flow it describes on `close` (`autoSavedFlow` in the close response, `provenance: "auto"`). It keeps only first-party JSON requests the page makes after you act on it, at most 200 entries and 4 MB of bodies, and nothing from `open` or `snapshot` alone. Auto flows are named after the page and the request they answer (`table-rows`), at most 20 per origin, and a flow you saved by hand is never overwritten (the automatic save moves to `<name>-auto`). Nothing is saved from a session that typed a secret, met a password field, ran a login, cookie, storage, credential, header, or `state load` command, saved a flow by hand, or outgrew the budget, and a flow with no params or whose typed value reached no saved request is skipped.

`AGENT_BROWSER_FLOW_AUTO` controls it: unset records a local anonymous session, `1`/`true`/`on`/`yes` also records a session with a profile, state, restore key, or credentials, `read` saves no flow that writes, and `0`/`false`/`off`/`no` or any other value turns it off. A recording also ends at the first cookie the browser sets or sends, or a credential header a request carries, so a site that sets an anonymous session cookie on its first page saves nothing. The value is read on every command, so a running session can be turned off without closing it.

`flow save` waits for first-party requests the range's last step started that have no response yet, up to the command timeout (`--timeout` to wait less); a response whose body gets no bytes for 500 ms after its headers (a long poll) is not waited on. Requests left out are reported as `still loading at save`, also in the error when nothing else was recorded.

`--capture flow` starts recording in the browser the session already drives, in place and without relaunching it; a session with no browser yet starts capturing when its next command launches one, and later commands that repeat or omit it change nothing. The command that enables capture is recorded as its first step, so secrets typed in it are scrubbed, while values entered before capture started are outside the recorder's knowledge. It needs a Chrome DevTools Protocol session; Firefox, Safari, Ladybird, iOS, and WebDriver sessions are not supported. A `network har start` recording that is still open blocks it with a `har_in_use` error; stop it with `network har stop` first. Every recorded command returns `recorded: {seq}` in JSON. Failed commands stay in the recording with `ok: false`. Saving does not stop the capture, so one session can save several flows; by default `flow save` starts at the last navigation after the previous save. `close` reports `unsaved: {steps: N}` when steps after the last save exist. `har stop` is unavailable while capture is on; use `flow save`.

`flow save` keeps first-party JSON responses and, for pages rendered on the server, JSON the HTML embeds (`__NEXT_DATA__`, JSON-LD, `window.x = {...}` state); a run fetches the page and reads the same block back. `flow save` also finds params on its own: a value the task sent that came from an item of an earlier response (an id picked from a list) becomes a param, and a value copied from a single field (a session key) is filled from that response on every run. The save report lists them, plus the steps it could not turn into requests and why, such as a login the recording stopped at.

Flows live in `~/.agent-browser/flows/<origin>/<name>.json` (override with `AGENT_BROWSER_FLOWS_DIR`) and are `version: 1`, or `version: 2` when `flow save` captures a top-level `ok: true` or `success: true` from a saved response; it writes `version: 1` otherwise, and both versions load. A `version: 1` file that lists `okFlags` is rejected, and so is a file with an unknown field or any other version. A replay sends only the interaction fields of each recorded command and runs under the current session's settings, plugins and action policy, whatever the flow file carries. Cookies, `authorization` and token or CSRF headers are never saved. The value of a credential parameter (`token`, `csrf`, `auth`, `apikey`, `signature`, `password`; not pagination cursors like `pageToken`) in a navigation URL, the start URL or a write is saved as `<redacted>`, and that step is not replayed; a saved request's own URL is sent as recorded. A value typed with `fill`, `type`, `keyboard type` or `inserttext` is saved as a param (`{{name}}` in the step, no copy of the value, so a run needs `--param name=value`) or, when the field is a password, `one-time-code`, `cc-*` or otherwise secret, as `<redacted>`. A run tries direct HTTP, then the request from the page, then a replay of the recorded commands, and starts the next run at the tier that worked; a transport error or a skipped tier does not move it. Every tier checks the response shape against the recording; a mismatch on every tier fails the run with `drifted`, naming the missing key, and marks the flow unverified (use the page, then save again). A run that a later tier answered after a mismatch returns the data with `verified: false` and `drift`, and the flow is unverified too. A read also goes on to the next tier after a network error, and after a 5xx once an earlier tier saw the site change; any other non-drift failure of a read, such as a 4xx rejecting the params, ends the request. A 401 or 403 stops the run with `auth_expired` when a session the user opened or configured answered it, and with `session_required` when none was there to: no browser session open, a Firefox or WebDriver session whose cookies the run cannot read, or a browser the run launched with no profile, state, restore or connection configured; with nothing open the run stops before a browser starts. Open the site in a signed-in session (`agent-browser open <url>`, or `--profile`/`--state`), then rerun. When the recording sent a credential header the file does not keep, or the request carries a recorded signature or timestamp header with a per-request value (`X-Sig`, `X-Ts`, nonce, hmac), the HTTP and in-page tiers may only lack what the page adds, so the run goes on to the replay, where the page's own scripts send fresh values; a 401 or 403 from the replay is `auth_expired` in a session the user opened or configured, and `session_required` in a browser the run launched with no session configured. If the replay cannot get an answer, the run reports `credential_not_sendable` (use the page UI, signing in again does not help) or `request_signed` (the signature expires, use the page). A 429 stops the run with `rate_limited` (and `retryAfter` when the site sent one) and a bot challenge with `blocked`, and a host that resolves to an address a run does not send to with `address_refused` (nothing is sent); no other tier is tried. A run that stops after a tier saw the shape change also marks the flow unverified. A write with no answer, answered with a 5xx or 408, answered with a redirect, or answered with a 2xx that is not JSON (a login page or a bot challenge, say) returns `outcome_unknown` and is never sent again: check the site before rerunning; a write answered with a 2xx JSON body of a different shape was applied, returns `write_applied`, marks the flow unverified and must not be repeated; a write rejected with another 4xx was not applied. Requests, redirects and navigations outside the base domain of the flow's start URL are rejected, regardless of `--allowed-domains`. A direct request goes only to public addresses, checked when each host resolves and on every redirect: a host that resolves to a loopback, private or link-local address fails with `resolved to a non-public address` and nothing is sent (a flow recorded against `localhost` runs only against loopback, one against a local IP or a name the browser reached directly only at local addresses, saved as `"reach": "loopback"` or `"reach": "local"`, only against local addresses and never link-local or cloud metadata; a recording through a proxy or from cache is not marked local and the save report says why in `reachNote`). A proxy from `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` is used at any address and checks the requests that go through it, not agent-browser; a target excluded by `NO_PROXY` is checked like any other. A proxy name that is an `https://` hostname is trusted by the resolver, so a direct target with that same name skips the filter. The replay tier runs only plain interactions and stops when the tab leaves the site. The in-page tier is skipped unless the active tab is on the flow's site. `flow save` lists the flow's writes with ids: explicit ones (non-GET, GraphQL mutations) and suspected ones (a GET whose path has a whole `logout`, `signout`, `unsubscribe`, `delete` or `remove` segment). `flow run <name> --allow-write <all|id,...>` sends the writes it covers; any other write asks for confirmation as policy action `flow_write:<id>`, which `--action-policy` and `--confirm-actions` also see.

## Tabs and Windows

```bash
agent-browser tab                              # List tabs with tabId and label
agent-browser tab new [url]                    # New tab
agent-browser tab new --label docs [url]       # New tab with a memorable label
agent-browser tab t2                           # Switch to tab by id
agent-browser tab docs                         # Switch to tab by label
agent-browser tab close                        # Close current tab
agent-browser tab close t2                     # Close tab by id
agent-browser tab close docs                   # Close tab by label
agent-browser tab keep live [t<N>|label]       # Keep a tab at full speed in the background
agent-browser tab keep throttled [t<N>|label]  # Return a tab to the default throttling
agent-browser tab keep frozen <t<N>|label>     # Pause a background tab until you switch to it
agent-browser window new                       # New window
```

Tab ids are stable strings of the form `t1`, `t2`, `t3`. They're never reused within a session, so the same id keeps referring to the same tab across commands. Positional integers are **not** accepted — `tab 2` errors with a teaching message; use `t2`. On WebDriver Classic, tabs use `t<N>` ids mapped to driver window handles, and labels are ignored.

User-assigned labels (`docs`, `app`, `admin`) are interchangeable with ids everywhere a tab ref is accepted. Labels are the agent-friendly way to write multi-tab workflows:

```bash
agent-browser tab new --label docs https://docs.example.com
agent-browser tab new --label app  https://app.example.com
agent-browser tab docs                   # switch to docs
agent-browser snapshot                   # populate refs for docs
agent-browser click @e1                  # ref click on docs
agent-browser tab app                    # switch to app
agent-browser tab close docs             # close by label
```

Labels are never auto-generated, never rewritten on navigation, and must be unique within a session. A label starts with a letter and contains only letters, digits, `-`, or `_`, and cannot use the reserved `t<N>` or `T<N>` tab-id form. Rejected labels preserve the current tab's refs and selected frame. To interact with another tab, switch to it first: the daemon maintains a single active tab, so refs (`@eN`) belong to the tab that was active when the snapshot ran.

A new tab is followed (becomes the active tab) only when the active tab opens it while an activating command runs: `click`, `dblclick`, `tap`, `press`, `keydown`, `keyup`, mouse press or release, `dispatch`, `eval`, or `find` with `click`. That includes a popup the page opens by itself while one of those commands runs, such as during a slow `eval`, because the browser reports the same opener for both. A tab that appears at any other time, such as a timer popup, ad, or chat widget between commands or during `type`, `fill`, `hover`, `scroll`, or `wait`, or a tab a click opens only after the command has returned, is registered in the background, the session keeps its tab and refs, and the response warns ``New tab t2 opened in the background. Switch to it with `tab t2`.`` Every active tab change, including `tab t2`, clears the previous snapshot's refs, so run `snapshot` again. A change that no tab command asked for, such as following a tab a click opened or returning after the active tab was closed, is named in the warning ``Active tab is now t2. Refs from the previous tab were cleared; run `snapshot`.`` Sessions with `--pin-tab` never follow a discovered tab.

Tabs opened through `tab new` or `click --new-tab` inherit the session's setup before their first document loads: user agent, `set headers`, `set credentials`, origin-scoped `--headers`, init scripts, `route` rules, and emulation overrides (color scheme, timezone, locale, geolocation, offline). Turning offline mode off or setting headers to `{}` restores the default setup for future tabs.

`tab list --json` also reports each tab's CDP `targetId`, accepted anywhere a tab ref is accepted (`tab <targetId>`, `tab close <targetId>`). Target ids stay stable across daemon restarts, unlike `t<N>` ids, which are per-daemon counters. With `--pin-tab` the session is pinned to its bound tab: if that tab is closed, commands fail with a `tab_gone` error instead of falling back to another tab, and `tab new` or `tab list` recover. JSON errors include `code: "tab_gone"` and a recovery object with `data.targetId` plus optional sanitized `data.lastUrl`; batch uses `result` for the same object.

Switching to a tab that the browser discarded to save memory reactivates it, since a discarded tab has no renderer to drive. Reactivation reloads the page and resets its unsaved state, and the switch result adds `"revived": true` so the reload is not silent. A tab whose page is paused by a JavaScript dialog is alive rather than discarded: the switch leaves it untouched and adds `"dialogBlocked": true`. Resolve the dialog with `dialog accept`/`dialog dismiss` and its state is preserved. Closing the active tab onto a discarded successor revives it the same way and reports `"activeTabRevived": true`.

Chrome slows every tab that is not in front: timers fire about once per second and animation frames stop, so a page you leave in the background falls behind and you read stale state when you switch back. `tab keep live` keeps one tab running at full speed in the background, and `tab keep throttled` returns it to the default. Without a tab ref both apply to the active tab. The daemon holds focus emulation on a live tab, so the page reports `document.visibilityState === "visible"` and `document.hasFocus() === true` while another tab is in front, and the setting survives reloads and navigation. A live tab uses as much CPU as a front tab (five busy background tabs: 0.05 CPU cores throttled, 0.73 live), so set it only on tabs that have to keep running. `tab keep frozen <tab>` pauses a background tab completely until you switch back to it, which returns it to `throttled`. The active tab can't be frozen, and neither can a tab that is still visible: switch to another tab first, then freeze it by ref. Closing the session unfreezes the tabs it froze. A tab pinned by another session with `--pin-tab` is refused with `tab_locked`. `tab list` shows `(live)` or `(frozen)` in text and `"keep"` in JSON. Chrome only. In a browser attached with `--cdp` or `--auto-connect`, a live tab's timers reach the full rate only if that browser was started with `--disable-renderer-backgrounding`; without it a 100 ms timer fired 6 to 8 times per second instead of 10.

## Frames

```bash
agent-browser frame "#iframe"     # Switch to iframe by CSS selector
agent-browser frame @e3           # Switch to iframe by element ref
agent-browser frame main          # Back to main frame
```

### Iframe support

Iframes are detected automatically during snapshots. When the snapshot runs, `Iframe` nodes are resolved and their content is inlined beneath the iframe element in the output (nested iframes are expanded up to 4 levels deep).

```bash
agent-browser snapshot -i
# @e3 [Iframe] "payment-frame"
#   @e4 [input] "Card number"
#   @e5 [button] "Pay"

# Interact directly — refs inside iframes already work
agent-browser fill @e4 "4111111111111111"
agent-browser click @e5

# Or switch frame context for scoped snapshots and eval
agent-browser frame @e3               # Switch using element ref
agent-browser snapshot -i             # Snapshot scoped to that iframe
agent-browser eval "document.title"   # Runs inside that iframe
agent-browser frame main              # Return to main frame
```

The `frame` command accepts:
- **Element refs** — `frame @e3` resolves the ref to an iframe element
- **CSS selectors** — `frame "#payment-iframe"` finds the iframe by selector
- **Frame name/URL** — matches against the browser's frame tree

While a frame is selected, `eval` runs in that frame's context and reports the frame's own URL as `origin`. `console` and `errors` include messages and uncaught exceptions from cross-origin iframes on the active tab.

## Dialogs

By default, `alert` and `beforeunload` dialogs are automatically accepted so they never block the agent. `confirm` and `prompt` dialogs still require explicit handling. Use `--no-auto-dialog` to disable this behavior.

```bash
agent-browser dialog accept [text]  # Accept dialog
agent-browser dialog dismiss        # Dismiss dialog
agent-browser dialog status         # Check if a dialog is currently open
```

## JavaScript

```bash
agent-browser eval "document.title"          # Simple expressions only
agent-browser eval -b "<base64>"             # Any JavaScript (base64 encoded)
agent-browser eval --stdin                   # Read script from stdin
```

When the top-level Chrome/CDP `eval` result is a value JSON cannot represent, plain output prints its exact JavaScript token, including `NaN`, `Infinity`, `-Infinity`, `-0`, BigInt literals, and `undefined`. With `--json`, `data.result` stays `null` and sibling `data.unserializable` contains the token. MCP text prints the token, and structured responses expose it at `structuredContent.response.data.unserializable`.

Use `-b`/`--base64` or `--stdin` for reliable execution. Shell escaping with nested quotes and special characters is error-prone.

```bash
# Base64 encode your script, then:
agent-browser eval -b "ZG9jdW1lbnQucXVlcnlTZWxlY3RvcignW3NyYyo9Il9uZXh0Il0nKQ=="

# Or use stdin with heredoc for multiline scripts:
cat <<'EOF' | agent-browser eval --stdin
const links = document.querySelectorAll('a');
Array.from(links).map(a => a.href);
EOF
```

## Authentication and Plugins

```bash
agent-browser auth save <name> --url <url> --username <user> --password-stdin
agent-browser auth login <name>          # Login using saved credentials
agent-browser auth login <name> --no-navigate
                                          # Reuse the active page after the same origin check
agent-browser auth login <name> --credential-provider <plugin> [--item <ref>] [--url <url>]
agent-browser auth login <name> --username-selector <s> --password-selector <s> [--submit-selector <s>]
agent-browser auth list                  # List saved auth profiles
agent-browser auth show <name>           # Show profile metadata, no passwords
agent-browser auth delete <name>         # Delete a saved profile
agent-browser plugin add <ref>           # Add a plugin from npm or GitHub (writes ~/.agent-browser/config.json; --project writes ./agent-browser.json for use with --config)
agent-browser plugin list                # List configured plugins
agent-browser plugin show <name>         # Show one configured plugin
agent-browser plugin run <name> <type> --payload <json>
                                          # Run an arbitrary plugin request
```

`auth login` filters matching controls by their layout size, computed visibility and opacity, and disabled/readonly state, including custom CSS selectors. If a selected credential field is replaced or redirects focus before entry, the command fails without submitting.

`auth login` normally navigates to the effective credential URL and checks that the loaded page origin matches it by scheme, host, and effective port before either credential is filled. `--no-navigate` requires an existing active top-level HTTP(S) page, applies the same origin check to it, then uses the normal selector waits, fills, and submit click without replacing the document. Both modes recheck the origin before each credential-bearing fill. Paths, queries, and fragments may differ, and submit-triggered navigation remains enabled. Command-level `--url` takes precedence over stored or provider metadata and becomes the expected-origin constraint.

Credential provider plugins run out-of-process over the `agent-browser.plugin.v1` stdio JSON protocol and must declare `credential.read`. Use `--confirm-actions plugin:<name>:credential.read` to require explicit approval before a plugin resolves secrets.

Other capabilities use the same protocol:
- `browser.provider`: `agent-browser --provider <name> open <url>`
- `launch.mutate`: append local launch args, extensions, or init scripts
- `command.run`: `agent-browser plugin run <name> <type> --payload <json>`

A `browser.provider` plugin that returns `directPage: true` connects to a page socket, so console messages, network requests, HAR recording, tracing, and profiling apply to that page.

Engine and driver failures report a JSON `code`: `engine_not_installed`, `engine_unsupported_version`, `driver_not_installed`, `driver_failed_to_start`, `remote_automation_disabled`, `unknown_engine`, `unknown_provider`, or `action_unsupported`.

`plugin run` is for `command.run` and custom capabilities. Core capabilities and protocol request types use their dedicated command paths.

## State Management

```bash
agent-browser state save auth.json    # Save cookies, storage, auth state
agent-browser state load auth.json    # Restore saved state
```

## Live Streaming

```bash
agent-browser stream status --json    # Enabled state, port, client count
agent-browser stream enable           # Start the WebSocket stream server
agent-browser stream enable --port 9223
agent-browser stream disable          # Stop it
```

Clients connect to `ws://127.0.0.1:<port>` and receive `frame`, `status`, `tabs`, `url`, and `console` messages. They send `input_mouse`, `input_keyboard`, and `input_touch` to drive the page, `{"type":"config","maxFps":N}` (1 to 120, `0` = uncapped) to cap their own frame rate, and `{"type":"config","pacing":"ack"}` to receive one frame at a time, acknowledged with `{"type":"ack","seq":N}`. Both settings can be declared on the URL instead (`ws://127.0.0.1:<port>/?pacing=ack&maxFps=10`). See [streaming.md](streaming.md).

## WebMCP page tools

Experimental. Browser responses announce a tool list (origins, names, frame IDs, and descriptions) on first discovery and when the catalog changes. The announcement names the top-level page's origin, starts each tool with `[origin <origin>]` when it shares that origin or `[cross-origin <origin>]` when it comes from an embedded frame on another origin, and shows direct `webmcp invoke` examples only for tools from the page's own origin. Before invoking a cross-origin tool, confirm that its origin matches the user's task; its inputs go to that origin. Catalogs of up to four tools show full descriptions; larger ones show up to 16 tools with descriptions shortened to 160 bytes, and the announcement says how many are listed. Choose a relevant tool, fetch its schema when the description does not show the arguments, then invoke it within the user's task. Schemas and annotations are never included proactively. Omission means no update; an empty or unavailable update invalidates earlier tools. Support is enabled by default in managed Chrome; `--no-webmcp` or `AGENT_BROWSER_NO_WEBMCP` opts out. See [trust-boundaries.md](trust-boundaries.md#webmcp-tools-are-page-content) for how to treat tool metadata and results.

```bash
agent-browser webmcp list <tool> --frame <frame-id> --json   # One tool's schema
agent-browser webmcp list --json                             # Full catalog, or recover context after compaction
agent-browser webmcp invoke <tool> --frame <frame-id> '{"key":"value"}'
agent-browser webmcp invoke <tool> --params '{"key":"value"}'      # Same as the line above
agent-browser webmcp invoke <tool> --params @input.json --detach
agent-browser webmcp result <invocation-id>
agent-browser webmcp cancel <invocation-id>
```

## Personal Agent Protocol join

Experimental. `poppy join <url> --authorizer <command>` joins the session's browser to the site's Personal Agent Protocol Session. The authorizer reads `{"code","authorize_url","origin","poppy_version"}` as one JSON line on stdin and prints `{"signed_in": true|false}`, or `{"error": "<code>"}` with a nonzero exit. Load `agent-browser skills get poppy` for the full contract and error codes. Join admission requires verified launch-time WebRTC UDP confinement. Domain-restricted sessions enforce it automatically; otherwise, launch a dedicated session with `--args '--webrtc-ip-handling-policy=disable_non_proxied_udp'`. An unconfined browser is refused before discovery and remains unchanged. Ordinary sessions retain their WebRTC policy choice.

```bash
agent-browser --args '--webrtc-ip-handling-policy=disable_non_proxied_udp' poppy join https://example.com --authorizer "node authorize.mjs" --json
# {"success":true,"data":{"experimental":true,"joined":true,"signed_in":true,"url":"https://example.com/"}}
```

## Observability Dashboard

```bash
agent-browser dashboard start
agent-browser dashboard start --port 8080
agent-browser dashboard start --allowed-origins https://dashboard.example.com
agent-browser dashboard stop
```

The dashboard runs on port 4848 by default, independent of browser sessions. It can also be opened through a proxied or forwarded URL such as `https://dashboard.agent-browser.localhost`; stay on the dashboard origin, because session tabs, status, and stream traffic are proxied internally and session ports do not need to be exposed. Loopback origins are allowed by default over IPv4 and IPv6 without an access token. Set `--allowed-origins` or `AGENT_BROWSER_DASHBOARD_ALLOWED_ORIGINS` to a comma-separated list of exact HTTPS reverse-proxied origins. Every origin must be valid, and custom ports must be integers from 1 to 65535. Unknown options, missing values, invalid ports, and malformed origins fail without starting the server. The command prints private tokenized access URLs only for external origins; open the matching URL once to establish the browser session and do not share it. The URL's token is carried in the initial fragment, then stored in a Secure, host-bound, same-site cookie for dashboard API and stream requests. Configure the reverse proxy to redact cookies from logs. The dashboard rejects requests with missing or cross-origin browser provenance. Open `http://localhost:<port>` directly for local access. Repeated starts reuse the running dashboard only when the port and allowed origins match; stop it before changing either setting.

## PiP window

```bash
agent-browser pip                 # open the floating window (starts the dashboard if needed)
agent-browser pip --port 8080     # dashboard port to start when none is running
agent-browser pip stop            # close the window; the dashboard keeps running
```

Opens a small always-on-top window on the user's screen that streams the session whose agent acted most recently, with the last action, its target, and a marker where it clicked; command arguments such as typed text are not shown. The user can click the frame to take over mouse and keyboard and press Esc to hand control back. Running `pip` again while the window is open reports it as already open. The window only opens for a dashboard the CLI started and verified at `127.0.0.1`; if another process already holds the port, `pip` fails instead of displaying the page. The window is a macOS helper that ships next to the CLI binary; on other platforms the command fails with the dashboard URL to open in a browser (`http://127.0.0.1:<port>/pip`). From a source checkout, build the helper with `pnpm build:pip`.

## Browser installation

`agent-browser install` downloads Chrome for Testing. On macOS versions below 13, the command stops before the download and prints instructions to update macOS or install Chrome manually. If `sw_vers -productVersion` is unavailable, exits with an error, returns no version, or returns a malformed version, the command reports a detection error and stops before making a network request. On Linux, `--with-deps` also installs system dependencies and exits nonzero if the package manager cannot install every required browser library.

At launch, agent-browser uses the browser from `agent-browser install` first. When that is missing, it falls back to a system Chrome (on macOS, Chrome, Chrome Canary, Chromium, and Brave in `/Applications`, then in `~/Applications`), then to the Puppeteer and Playwright caches.

## Diagnostics

Run `doctor` first when a command fails unexpectedly (`Unknown command`, `Failed to connect`, stale daemons, version mismatches after `upgrade`, missing Chrome).

```bash
agent-browser doctor                     # Full diagnosis: env, Chrome, daemons, config, providers, network, launch test
agent-browser doctor --offline --quick   # Fast, local-only
agent-browser doctor --fix               # Also run destructive repairs (reinstall Chrome, purge old state)
agent-browser doctor --json              # Structured output
agent-browser doctor --webgpu            # Check the WebGPU pipeline
```

`doctor` cleans stale socket, pid, and version sidecar files on every run. Destructive actions require `--fix`. The exit code is `0` when all checks pass (warnings allowed) and `1` when any fail.

## MCP Server

```bash
agent-browser mcp
agent-browser mcp --tools all
agent-browser mcp --tools core,network,react
agent-browser mcp call agent_browser_open '{"url":"https://example.com"}'
echo '{"selector":"@e2"}' | agent-browser mcp call agent_browser_click -
```

Starts a stdio Model Context Protocol server. MCP clients should configure the server command as `agent-browser` with args `["mcp"]`. The server defaults to MCP protocol 2025-11-25 and accepts older supported client protocol versions during initialization.

`mcp call` runs one MCP tool without a stdio session and prints its `tools/call` result as JSON, with the agent-browser version in `_meta.agentBrowserVersion`. Pass the tool arguments as a JSON object, or `-` to read them from stdin. Every tool is available unless `--tools` limits the call to profiles. The exit code is 0 on success, 1 when the tool reports an error, and 2 for an unknown tool or invalid arguments. Use it from runtimes that cannot keep a stdio session open between tool calls, such as serverless agents. Access settings such as `AGENT_BROWSER_ALLOWED_DOMAINS` come from the environment, as with the server. In a Vercel Sandbox, `startAgentBrowserMcp` from `@agent-browser/sandbox/vercel` runs the server over the sandbox command's stdin.

For tool calls that run the CLI, `structuredContent.response` contains parsed CLI JSON. `stdout` is included only when the output cannot be parsed as JSON; `exitCode` and `stderr` are always included. With `AGENT_BROWSER_CONTENT_BOUNDARIES` or `AGENT_BROWSER_MAX_OUTPUT` set for the server, `snapshot`, `get text`, `get html`, `eval`, and `console` text is wrapped in boundary markers and truncated inside `content`, using the nonce and origin that `structuredContent.response._boundary` reports. The same safeguards cover each `batch` item result, the page-authored `message` and `defaultPrompt` of `dialog status`, and error or warning text that can quote the page.

The default tools profile is `core`, which keeps MCP context small for everyday browser automation. Use `--tools all` for the full typed CLI parity surface, or combine profiles with commas, such as `--tools core,network,react`.

Profiles:

- `core` - Default. Navigation, snapshots, interaction, waits, reads, screenshots, JavaScript eval, JavaScript dialog recovery, close, tab basics, and profile discovery
- `network` - Network routes, request inspection, HAR, headers, credentials, offline
- `state` - Cookies, storage, auth, saved state, sessions, profiles, skills
- `debug` - Console/errors, tracing, profiling, recording, a11y audit, clipboard, plugins, doctor, dashboard, pip, install, upgrade, chat, diff, batch, confirm/deny
- `tabs` - Back/forward/reload, tabs, windows, frames, dialogs
- `react` - React tree/inspect/renders/suspense, vitals, pushstate
- `mobile` - Viewport/device/geolocation/media, touch, swipe, mouse, keyboard
- `all` - Every MCP tool, including the full typed CLI parity surface

Common tools include:

- `agent_browser_tools_profiles`
- `agent_browser_open`
- `agent_browser_snapshot`
- `agent_browser_click`
- `agent_browser_fill`
- `agent_browser_type`
- `agent_browser_press`
- `agent_browser_wait_for_selector`
- `agent_browser_screenshot`
- `agent_browser_get_url`
- `agent_browser_eval`
- `agent_browser_close`

Tool calls use the same config files and environment variables as the CLI by default. Each tool accepts typed arguments plus `extraArgs` for per-command options and display or emulation flags such as `--engine`; `extraArgs` cannot set `--config` or global flags that change network, file, policy, or host access. Set host-wide options in the MCP server's environment or selected config. `extraArgs` cannot set `--max-sessions` either: the server's environment or config sets the cap for every tool call. The typed `allowedDomains` argument is rejected when the server's environment or selected config already sets allowed domains. The common `allowedDomains` array maps to `--allowed-domains`, including Firefox blocking non-HTTP document navigations, and activates the same WebRTC containment and launch-mode restrictions. Tool discovery is paginated and includes read-only/open-world annotations so modern MCP clients can load the large typed surface incrementally. Use the `session` tool argument or `AGENT_BROWSER_SESSION` to isolate browser state. A server started with its own session (`--session`, `AGENT_BROWSER_SESSION`, or a config `session`) keeps it: every tool call names that session on the child process, a tool's `session` argument is scoped inside it with a length-prefixed name (`s<server length>_<server>_<name>`) so a scoped name cannot collide with another tool session's name or be mistaken for the server's own name, and `extraArgs` may not set `--session`. Undeclared argument keys are rejected with an invalid-params error that names them. The typed `idleTimeout` argument maps to `--idle-timeout`. The typed `relaunch` argument maps to `--relaunch`; `open` and `tab_new` list it in their schema. The typed `button` and `modifiers` arguments on `agent_browser_click` and `agent_browser_dblclick` map to `--button` and `--modifiers`; `agent_browser_dblclick` also accepts `human`. The typed `observe` argument maps to `--observe` on navigation, input, find, scroll, mouse wheel, upload, and wait tools and on `agent_browser_batch`, which observes its last page-changing item, so the reply carries the delta snapshot instead of a separate `agent_browser_snapshot` call; for multi-step sequences pass it on `agent_browser_batch` or on an explicitly sequenced final action, and set `observe: false` to suppress observation when the server's environment sets `AGENT_BROWSER_OBSERVE=1`.

For eve agents, mount the `@agent-browser/eve` extension instead of hand-writing browser tools. It adds namespaced tools such as `browser__open`, `browser__snapshot`, `browser__click`, `browser__fill`, `browser__find`, and `browser__screenshot`, backed by agent-browser inside the eve sandbox. The sandbox bootstrap helpers (`installAgentBrowser`, `agentBrowserRevalidationKey`) ship in `@agent-browser/eve/sandbox`.

Pass `--config <trusted-path>` to `agent-browser mcp` or `agent-browser mcp call` to select one trusted config file. MCP tool child processes load only that file, replacing default user/project discovery. Put any required safety policy in it. Environment variables and accepted per-tool CLI arguments keep their normal precedence.

## Configuration files

The auto-discovered `./agent-browser.json` accepts only `headed`, `json`, `debug`, `userAgent`, `hideScrollbars`, `annotate`, `colorScheme`, `maxOutput`, `screenshotQuality`, `screenshotFormat`, and `idleTimeout`. Other runtime keys, including `extensions`, `initScripts`, state, trust, policy, session, connection, and path settings, are ignored with a warning. The `$schema` key is ignored silently. Put advanced settings in `~/.agent-browser/config.json` or load a trusted file with `--config` or `AGENT_BROWSER_CONFIG`. An explicit config replaces default discovery and loads only that file.

## Global Options

```bash
agent-browser --session <name> ...    # Isolated browser session
agent-browser --json ...              # JSON output for parsing
agent-browser --observe ...           # Attach a delta snapshot after a bounded best-effort wait for the action's requests, plus network: and page error: lines (or AGENT_BROWSER_OBSERVE)
agent-browser --headed ...            # Show browser window (not headless; on displayless Linux an Xvfb display starts automatically)
agent-browser --webgpu ...            # Enable WebGPU (SwiftShader software Vulkan on Linux, no GPU needed)
agent-browser --no-webmcp ...         # Disable default experimental WebMCP Chrome features (or AGENT_BROWSER_NO_WEBMCP env)
agent-browser --cdp <port|url> ...    # CDP, WebDriver BiDi, or WebDriver Classic
agent-browser --cdp <url> --cdp-headers '{"Authorization":"Bearer <token>"}' ...  # Auth headers for CDP discovery, BiDi handshake, and WebDriver requests
agent-browser --cdp <url> --capabilities '{"browserName":"firefox"}' ...  # W3C capabilities for a WebDriver server
agent-browser --pin-tab ...           # Pin the bound tab (CDP, owned Firefox BiDi, owned local Safari/Ladybird/iOS; attached BiDi/WebDriver reject it)
agent-browser --no-pin-tab ...        # Disable a sticky pin previously enabled with --pin-tab
agent-browser -p <provider> ...       # Browser provider or configured provider plugin
agent-browser --proxy <url> ...       # Use proxy server
agent-browser --proxy-bypass <hosts>  # Hosts to bypass proxy
agent-browser --headers <json> ...    # HTTP headers scoped to URL's origin
agent-browser --executable-path <p>   # Custom browser executable
agent-browser --args "--a,--b=x,y"    # Launch args; commas inside a value are kept
agent-browser --extension <path> ...  # Load browser extension (repeatable)
agent-browser --ignore-https-errors   # Ignore SSL certificate errors
agent-browser --ca-cert <path>        # Trust a CA for CLI requests, and in local Chromium on Linux (install --with-deps provides certutil)
agent-browser --no-ca-cert            # Clear CA trust retained by the running session
agent-browser --use-system-ca         # OS trust store for CLI requests (read, install, upgrade, doctor)
agent-browser --hide-scrollbars false # Keep native scrollbars visible in headless Chromium screenshots
agent-browser --smooth-scrolling true # Keep smooth scrolling so scroll and scrollintoview animate (default: false; applies in place on an attached browser)
agent-browser --engine <name> ...     # chrome (default), lightpanda, obscura, firefox
agent-browser --auto-connect ...      # Connect to an already-running Chrome
agent-browser --no-auto-connect ...   # Return an --auto-connect session to a local launch
agent-browser --profile <name|path>   # Use a Chrome profile (login state survives)
agent-browser --state <path> ...      # Load saved auth state from JSON
agent-browser --restore [name] ...    # Auto-save and restore session state; defaults to --session
agent-browser --restore-save <policy> # auto (default), always, or never
agent-browser --namespace <name> ...  # Isolate daemon sockets and restore-state directories
agent-browser --idle-timeout <time>   # Daemon idle shutdown (default 1h; 0 disables)
agent-browser --max-sessions <n> ...  # Refuse a new session daemon when n are running (0 = unlimited; or AGENT_BROWSER_MAX_SESSIONS)
agent-browser --relaunch ...          # Relaunch the browser even when no setting changed; once per batch
agent-browser --help                  # Show help (-h)
agent-browser --version               # Show version (-V)
agent-browser <command> --help        # Show detailed help for a command
```

Owned Firefox launches work on macOS, Linux, and Windows. Attaching to an externally managed Firefox needs no companion DevTools port or `?devtools=` parameter, but you must secure its debugging endpoint.

A Firefox agent-browser launches rejects `--auto-connect`, `--provider`, profiles, extensions, `--args`, `--allow-file-access`, `--webgpu`, `--ca-cert`, `--enable`, `--init-script`, and `--capture flow`. An attached Firefox ignores the options that describe a browser agent-browser launches, including extensions and `--webgpu`, and rejects `--pin-tab`, `--allowed-domains`, `--ca-cert`, `--enable`, `--init-script`, and `--capture flow`. Authenticated proxies work through `--proxy` with credentials. Firefox takes `http://`, `socks4://`, and `socks5://` proxies and rejects `https://` proxies instead of connecting to them without TLS. Zen Browser, a Gecko fork, is a fallback for `--engine firefox`: agent-browser finds it on `PATH` and in its standard install locations, and an installed Firefox always wins.

## Debugging

On Windows, owned headless Chrome runs on a private desktop so hidden windows cannot draw stray rectangles over the user's desktop. This applies to custom Chrome executables and windows created later through CDP. Headed and extension sessions use the interactive desktop. Owned Chrome trees are terminated when their daemon exits, including forced termination; attaching to an external browser does not take ownership of it.

```bash
agent-browser --headed open example.com   # Show browser window
agent-browser --cdp 9222 snapshot         # Connect via CDP port
agent-browser connect 9222                # Alternative: connect command
agent-browser console                     # View console messages
agent-browser console --clear             # Clear console
agent-browser errors                      # View page errors
agent-browser errors --clear              # Clear errors
agent-browser highlight @e1               # Highlight element
agent-browser inspect                     # Open Chrome DevTools for this session
agent-browser trace start                 # Start recording trace
agent-browser trace stop trace.json       # Stop and save trace
agent-browser profiler start              # Start Chrome DevTools profiling
agent-browser profiler stop trace.json    # Stop and save profile
```

`console` and `errors` keep the latest 1,000 entries each, and drop the oldest sooner once either holds about 8 MiB. Text over 64 KiB ends with `...[truncated N bytes]`, and console arguments over 64 KiB are replaced by a note, so a page that logs without pause shows only its latest output.

## React / Web Vitals

Requires `--enable react-devtools` at launch for the `react ...` commands. `vitals` and `pushstate` are framework-agnostic.

```bash
agent-browser open --enable react-devtools <url>    # Launch with React hook installed
agent-browser react tree                            # Print the component tree
agent-browser react inspect <fiberId>               # Props, hooks, state, source
agent-browser react renders start                   # Begin re-render recording
agent-browser react renders stop [--json]           # Stop and print render profile
agent-browser react suspense [--only-dynamic] [--json]  # Suspense boundaries + classifier
                                                         # --only-dynamic hides the "static" list
agent-browser vitals [url] [--json]                 # LCP/CLS/TTFB/FCP/INP + hydration
agent-browser pushstate <url>                       # SPA client-side nav (auto-detects Next router)
```

`react suspense` prints a summary, then a `Boundaries` section with one entry per boundary in tree order (root shell included; only dynamic holes with `--only-dynamic`): parent, state, environments, key, fallback, rects, creation stack, and owners. Each entry lists suspenders not shared with an ancestor in order of completion, with status, start and end time in ms, size, awaited value, the stacks where the I/O was started and awaited, and the owning components. Frames show source file positions (`app/page.tsx:42:13`) when the script has a source map; the map is loaded through the browser, and a map outside `--allowed-domains` is not requested. Frames from the map's ignore list (framework and library code) are labeled `(ignore-listed)`. An unmapped frame keeps its position in the script that ran, which for Server Components is the server bundle. In JSON, a mapped frame keeps `file`/`line`/`column` as React reports them and adds `source: {file, line, column}` and `ignored: true` where it applies.

**DevTools timeline step** (`loadOrder` in structured output) starts at `0` for initial paint. Other boundaries get a step only if they have a nonzero rectangle and a suspender they don't share with an ancestor. Otherwise, `loadOrder` is `null`. `--only-dynamic` keeps the original step numbers. Use each suspender's `start` and `end` for timing. DevTools treats thenables without a fulfillment or rejection marker as `pending`.

`react tree` prints the component tree when one is available. If the response contains only a header, no tree was collected. Confirm the page uses React and that a React root has mounted.

`vitals` prints a summary by default and uses the same fields as the structured `--json` response.

## Accessibility audit

Runs an embedded axe-core audit with no CDN fetch. The vendored engine runs private partial audits through CDP across the page's frame tree and merges serialized results without page messaging, so page CSP does not block it, page-provided `window.axe` values remain intact, and iframe violations retain their frame selector paths. Accessibility audits require a CDP browser. Reports WCAG violations with impact, rule id, fix guidance URL, and failing-node selectors.

```bash
agent-browser a11y                                  # Audit the current page
agent-browser a11y <url>                            # Navigate, then audit
agent-browser a11y --tags wcag2a,wcag2aa            # Only rules with these axe tags
agent-browser a11y --selector "#main"               # Scope audit to a subtree
agent-browser a11y <url> --json                     # Structured results for automation
```

`--json` returns `counts` plus `violations`/`incomplete` arrays; each entry has `id`, `impact`, `help`, `helpUrl`, `tags`, `nodeCount`, and up to 10 `nodes` (`target` selector path arrays, `html` snippet, `failureSummary`). Nested `target` arrays preserve shadow DOM boundaries. `incomplete` lists rules axe could not evaluate automatically — review those manually.

## Init scripts

```bash
agent-browser --init-script <path> open <url>  # Register before first navigation (repeatable)
agent-browser removeinitscript <identifier>
```

Init-script identifiers are session-wide. `removeinitscript` removes a script from every open tab where it was registered and prevents it from being replayed into future tabs.

## cURL cookie import

```bash
agent-browser cookies set --curl <file>                             # Auto-detects JSON/cURL/Cookie-header
agent-browser cookies set --curl <file> --domain example.com        # Scope to a domain
```

Supported formats: JSON array of `{name, value}`, a cURL dump from DevTools -> Network -> Copy as cURL, or a bare Cookie header. Errors never echo cookie values.

## Network route by resource type

```bash
agent-browser network route '*' --abort --resource-type script       # Block scripts only (SSR-lock pattern)
agent-browser network route '*' --resource-type image,font --body '' # Stub images and fonts
```

## Environment Variables

```bash
AGENT_BROWSER_SESSION="mysession"            # Default session name
AGENT_BROWSER_EXECUTABLE_PATH="/path/chrome" # Custom browser path
AGENT_BROWSER_EXTENSIONS="/ext1,/ext2"       # Comma-separated extension paths
AGENT_BROWSER_INIT_SCRIPTS="/a.js,/b.js"     # Comma-separated init script paths
AGENT_BROWSER_ENABLE="react-devtools"        # Comma-separated built-in init script features
AGENT_BROWSER_HIDE_SCROLLBARS="false"        # Keep native scrollbars visible in headless Chromium screenshots
AGENT_BROWSER_SMOOTH_SCROLLING="1"           # Keep smooth scrolling so scroll and scrollintoview animate (default: off; applies in place on an attached browser)
AGENT_BROWSER_OBSERVE="1"                    # Attach a delta snapshot to the reply of a command that changes the page
AGENT_BROWSER_WEBGPU="1"                     # Enable the WebGPU launch preset (see references/webgpu.md)
AGENT_BROWSER_NO_XVFB="1"                    # Disable automatic Xvfb for headed mode on displayless Linux
AGENT_BROWSER_NO_VERSION_CHECK="1"           # Skip the outdated-Chrome CVE check and its request to Google
AGENT_BROWSER_PROVIDER="browserbase"         # Browser provider or configured provider plugin
BROWSER_USE_API_KEY="your-api-key"           # Browser Use Cloud API key
BROWSER_USE_PROFILE_ID="profile-uuid"        # Optional Browser Use profile UUID
BROWSER_USE_PROXY_COUNTRY="de"               # Managed proxy country; none/direct disables proxy
BROWSER_USE_ENABLE_RECORDING="true"          # Record the Browser Use Cloud session
AGENT_BROWSER_STREAM_PORT="9223"             # Override WebSocket streaming port (default: OS-assigned)
AGENT_BROWSER_DASHBOARD_ALLOWED_ORIGINS="https://dashboard.example.com" # Trusted HTTPS reverse-proxied dashboard origins
AGENT_BROWSER_CONFIG="./agent-browser.json"  # Custom config file
AGENT_BROWSER_CDP="9222"                     # Connect daemon to CDP port or WebSocket URL
AGENT_BROWSER_CAPABILITIES='{"browserName":"firefox"}' # W3C WebDriver capabilities for the default --cdp or --provider endpoint; a connect <target> needs --capabilities
AGENT_BROWSER_ALLOWED_DOMAINS="example.com"  # Restrict network domains; requires a fresh controllable browser context without profile/session startup args, restore/state replay, or direct-page provider plugins
AGENT_BROWSER_PLUGINS='[{"name":"vault","command":"agent-browser-plugin-vault","capabilities":["credential.read"]},{"name":"stealth","command":"agent-browser-plugin-stealth","capabilities":["launch.mutate"]}]'
```

Browser Use Cloud lifecycle: setup is bounded to 18s plus up to 4s for timeout cleanup (10s create, 8s CDP attach, 4s stop). `close` succeeds only after the Cloud session acknowledges it stopped; a failed stop returns an error, keeps the session id for retrying `close`, and blocks a new launch until released. If create fails before an id arrives, the outcome is unknown; inspect the Browser Use Cloud dashboard before retrying. If the daemon exits before a successful stop, inspect and stop the browser in Cloud.

Flow capture needs a Chrome DevTools Protocol session. Firefox, Safari, Ladybird, iOS, and WebDriver sessions do not support it.
