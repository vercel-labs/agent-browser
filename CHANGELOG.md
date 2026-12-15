# agent-browser

## 0.45.1

<!-- release:start -->

### New Features

- Added **post-action delta observations (`--observe`)**: opt in via `--observe`, `AGENT_BROWSER_OBSERVE`, `observe` in config, or the typed `observe` argument on 30 page-changing MCP tools and `batch` to return bounded multi-hunk snapshot deltas after actions and `wait` commands, settle triggered CDP requests while surfacing failed HTTP responses and uncaught page errors, and render compact `treeChange`-only deltas as readable diffs (#2881, #2886, #2927, #2928, #2929, #2934)
- Added **experimental `poppy join`**: connect a launched Chrome session to a site's Personal Agent Protocol Session via `/.well-known/poppy.json` inside an isolated browser context pinned to validated addresses through a local egress proxy with WebRTC transport confinement and fail-closed cleanup (#2650, #2855)
- Added **snapshot refs on WebDriver backends**: `snapshot`, `snapshot -i`, `click`, `hover`, and `fill` now support `@eN` refs across open shadow roots and iframes on Ladybird, Safari, and iOS, alongside broader WebDriver Classic parity for forms, input, tabs, owned pin-tab state, frame resync, and `state_load` (#2754, #2876)
- Added **BFCache snapshot ref preservation**: `back` and `forward` now use event-driven CDP history navigation and preserve cached snapshot refs across Back/Forward Cache restores, reporting `refsValid` in JSON and `(refs valid)` in CLI output (#2772)
- Added **protocol-agnostic provider plugins and `--capabilities`**: pass W3C or vendor capabilities with `--capabilities` or `AGENT_BROWSER_CAPABILITIES`, return `endpoint`, `headers`, and `capabilities` from `browser.provider` plugins (keeping `cdpUrl` aliases), pass `headers` and `capabilities` to MCP `agent_browser_connect`, and support wire-probing `connect` and automatic Classic-to-BiDi `WebDriverClient` upgrades (#2874, #2875, #2877)
- Added **concurrent session limits (`--max-sessions`)**: cap active concurrent sessions via `--max-sessions`, `AGENT_BROWSER_MAX_SESSIONS`, or `maxSessions` in config, with admission checks, restart reservation, close exemptions, and MCP propagation (#2898)
- Added **in-place `--capture flow` activation**: enable flow capture on running local Chrome and attached `--cdp` sessions without relaunching the browser, recording the enabling command as step 1 while preserving active user HAR recordings (#2945)
- Added **run-local cookie jar for `flow run`**: the HTTP tier now maintains an in-memory RFC 6265 cookie jar across bounded redirects, absorbs `Set-Cookie` per hop, and enforces domain, path, `Secure`, and `__Secure-`/`__Host-` scoping (#2940)
- Added **smooth scrolling controls and scroll settling**: disabled smooth scrolling by default on Chrome and Firefox launches with `--smooth-scrolling` (`AGENT_BROWSER_SMOOTH_SCROLLING`, `smoothScrolling`, and MCP `open`) to opt back in, made programmatic and internal scrolls instant and frame-aware, and waited for scrolling to settle after input commands on Chrome and Firefox (#2830, #2831, #2832, #2833)
- Added **concise MCP confirmations**: routine MCP action tools now return short one-line text confirmations in `content[0].text` while keeping `structuredContent.response` intact and falling back to full JSON when lifecycle diagnostics or extra fields are present (#2930)

### Security

- **Action policy enforcement**: mapped every dispatched protocol action to its documented policy category across `ActionPolicy`, the daemon, and `--confirm-actions`, gating `wait --fn`/`waitforfunction` as `evaluate`, `record`/`auth` URLs as `navigate`, splitting keyboard typing (`fill`) from raw key events (`interact`), and routing policy-gated state commands through the daemon (#2896)
- **Credential origin guard**: enforced the credential origin guard when `auth login` runs its default login navigation (#2835)
- **Firefox owned-launch lockdown**: re-enabled DevTools prompts and locked down remote debugging after owned Firefox launches verify their nonce, and rejected insecure owned Firefox launches on Windows (#2751, #2829)

### Bug Fixes

- Fixed **flow verification, templating, and replay safety**: included prerequisite writes recorded before the output step in `flow run` dependencies (#2939), replaced raw substring replacement with slot-aware bounded parameter templating so `--param` never rewrites hosts, path versions, or sibling keys (#2941), detected HTTP 200 soft errors during `flow run` verification (#2938), refused ambiguous targets (`@eN` refs, ordinal locators, positional CSS, XPath) before launching Chrome on write-flow replays (#2937), wrote flow files atomically with `0600` permissions while masking personal parameter examples in hints and errors (#2944), recorded element locators with duplicate ordinals, and gated flow capture and replay against the resolved protocol (#2917, #2919)
- Fixed **cold Chrome startup, local port races, and inspect attach**: drained Chrome stderr from launch, bounded launch and connection setup under a single 30s deadline, tied navigation waits to their loader ID, cached CVE checks in the background (#2911), retried local WebDriver, Lightpanda, and Obscura launches when their chosen port was taken (#2916), and kept `agent-browser inspect` waiting for `Target.attachToTarget` when the raw CDP channel lagged (#2951)
- Fixed **proxy routing, CA trust, and platform launches**: tunneled remote CDP HTTP discovery and WebSocket connections through `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` (#2895), propagated `--use-system-ca`, `--ca-cert`, and `SSL_CERT_FILE` to provider API calls and CDP connections (#2774), added `linux-arm64` support and an AppArmor user-namespace hint to Chrome installation and launch (#2773), seeded `Local State` on Windows to skip blank-password logon probes (#2776), and reported `relaunchedBrowser: true` when a pre-launch settings change closed the browser (#2759)
- Fixed **machine-readable engine and driver error codes**: attached stable codes (`engine_not_installed`, `engine_unsupported_version`, `driver_not_installed`, `driver_failed_to_start`, `remote_automation_disabled`, `unknown_engine`, `unknown_provider`, `action_unsupported`) across CLI, batch, and MCP (#2921)
- Fixed **attach socket handling, daemon restarts, and crashed targets**: reused attach sockets, probed discarded tabs concurrently, bounded WebMCP probes, preserved slow external sockets, added Zen browser support (#2840), kept attach intent across daemon restarts, answered idle `close` without starting a daemon, applied `--pin-tab` on launched browsers, slimmed profile copies (#2857), and failed commands immediately when a page crashes or its target detaches (#2775)
- Fixed **tabs, frames, and state isolation**: followed new tabs only during activating commands (#2603), kept peer-pinned tabs visible in `tab list` without attaching, activating, or closing them (#2815), sent `Target.closeTarget` before mutating tab state (#2816), honored selected frames across process swaps in `wait` (#2864), fell back to top-level frame selectors when switching sibling iframes (#2758), gated frame and screencast capabilities by protocol (#2918), and matched `state clear` and `--restore` to exact session names (#2177)
- Fixed **snapshots, diffing, elements, and input**: scoped CDP, BiDi, and WebDriver snapshots to the topmost open modal dialog and stopped printing `null` for missing `get attr` text values (#2894, #2910), read shadowed DOM properties through their prototypes (#2909), disambiguated long-prefix hints and filtered scoped snapshot refs without dropping `RefMap` entries (#2837), supported `diff url` and `diff screenshot` over BiDi (#2920), fixed pseudo-element clicks, hidden checkbox labels, `aria-disabled`, `text=` selectors, shadow DOM semantic locators (#2836), macOS `Meta+a` select-all, dialog-safe `press` recovery (#2838), and `find` flags placed before the action (#2933)
- Fixed **network, downloads, console, recording, and BiDi**: recorded failed requests in `requests`, HAR, and BiDi flows (#2914), blocked anchor downloads while offline and covered PDFs with `--allowed-domains` (#2897), preserved download `context` and `suggestedFilename` across repeated `willBegin` events (#2952), kept source URLs on CDP page exceptions (#2913), demoted Gecko diagnostics out of page `errors` (#2912), refused BiDi commands whose required event groups were rejected (#2915), isolated paste in Firefox's BiDi sandbox (#2751), held the latest video frame across encoder stalls with `ffmpeg < 5.1` fallback (#2762), kept recording clicks on target at emulated DPR (#2761), and scoped `trace stop` and `profiler stop` to the recorder that started the session (#2763)
- Fixed **CLI, MCP, and `doctor` diagnostics**: added JS dialog tools to the core MCP profile, scoped MCP sessions unambiguously, extended `maxOutput` and content boundaries to batch items and diagnostic text (#2858), fixed `get attr`/`request_detail` output, `screenshot` format/viewport, `read` charset decoding, header validation, and `edge://` URLs (#2839), stopped the daemon from inheriting boolean flags resolved to `false` (#2935), read the full piped stdin prompt in `chat` (#2949), printed dedicated `auth` and `trace start` success messages (#2943), printed the binary name once in usage errors (#2955), kept `--capabilities` for `plugin add` (#2932), surfaced credential `userMessage`, made stream enable idempotent, fixed `react renders` bailouts (#2841), selected the `browser-use` provider in `doctor` while treating blank credential values as unset (#2953), checked socket directory writability with effective process credentials in `doctor` (#2942), and isolated `examples/environments` from the root pnpm workspace (#2965)

### Contributors

- @7487
- @Afloat16
- @Apurvsheldiya25
- @Bella-rab
- @J-H99
- @JohnnyDangerously
- @MaxWang007
- @Oscar-Williams
- @Railly
- @Sidreyas
- @ULLAS187
- @Yi-111-a
- @ZhYGuoL
- @alexeypolitov
- @brandon-julio-t
- @cavalcanticampos
- @coldsmirk
- @dwin-gharibi
- @flipcyde101
- @hoangtuan2k5
- @holny
- @jadenfix
- @jaramosperez
- @kanishksingh01
- @kassens
- @lahfir
- @las7
- @lisa0314
- @pei711
- @pqminh27
- @sanjaibalajee
- @shtefcs
- @sx4im
- @tiennm99
- @umer-2k1
- @wasabihu
- @yunhao-tech
- @zhangkom
- @zichen0116

<!-- release:end -->

## 0.45.0

### New Features

- Added a **Firefox engine** driven over WebDriver BiDi: pass `--engine firefox` (or set `AGENT_BROWSER_ENGINE=firefox`) with Firefox 150 or newer to drive a local Firefox install with snapshots and `@eN` refs across open and closed shadow roots and iframes, `find` locators, shared form preconditions and error codes (`fill`, `type`, `check`, `uncheck`, `select --by`), right-click, middle-click, and modifier keys (`--button`, `--modifiers`), network routes and HAR capture, `--allowed-domains`, downloads, viewport, media, geolocation, header, and offline emulation, isolated windows, `--pin-tab`, screenshots, PDF export, and dashboard live view (#2205, #2206, #2207, #2208, #2595, #2633)
- Added **Firefox attach mode**: connect to an existing Firefox instance over WebDriver BiDi with `--cdp` or `connect` (including `ws://.../session?devtools=<port>` endpoints), apply live settings in place, and detach on `close` without closing the running browser (#2227)

### Bug Fixes

- Fixed **keyboard `keydown`, `keyup`, and `press` modifier handling**: `keydown` and `keyup` now send `code`, `keyCode`, `location`, and printable text and carry held modifiers across subsequent keyboard, mouse, and flow-recorder commands. `press` applies US-layout Shift mapping, suppresses printable text for Alt, Control, and Meta chords, and dispatches modifier key events for chords not already held (#2734)
- Fixed **saved flow host rules, write consent, deadlines, and result shaping**: saved host rules now match hostnames regardless of case or a trailing DNS root dot, non-`POST` requests carrying GraphQL queries require write declarations and consent, HTTP preflight cookie and route lookups and in-page fetches stop at the run deadline, empty result lists no longer fail `--fields` or `--where`, and `--limit` shapes only retained rows (#2735)
- Fixed **saved flow replay** finishing before late-reported first-party Chrome requests settle (#2711)
- Fixed **iframe targeting**: `frame` resolves cross-origin, unnamed, and nested iframes by CSS selector or `@ref`, and selector commands, `find` locators, `wait`, `check`, and `uncheck` act inside the selected frame, including same-site cross-origin iframes, without reaching tabs pinned by other sessions (#2737)
- Fixed **`eval` and `console` in iframes**: `eval` runs in the frame selected with `frame` and reports that frame's origin, and `console` and `errors` capture messages from cross-origin iframes on the active tab (#2738)
- Fixed **iframe snapshots and annotated screenshots**: snapshots label iframes by their `title` or `name`, and `screenshot --annotate` places boxes for elements inside iframes in page coordinates, including cross-origin, scrolled, and scaled frames (#2739)
- Fixed **dashboard live view pointer and tabs**: clicks map to the real page size, drags send held buttons, touchpad two-finger taps open the context menu, and a tab that closes itself resyncs the tab bar (#2744)
- Fixed **dashboard live view keyboard and clipboard**: editing shortcuts such as select all, undo, and line navigation reach the page, Option and AltGr characters type, and copy, cut, and paste work through the live view without granting the browser clipboard permissions (#2745)
- Fixed **`state save` collection**: it no longer stalls under `--allowed-domains`, sends requests to previously visited origins, runs their service workers, or brings a temporary tab to the front. It includes origins from attached sessions but not tabs pinned by other sessions, and keeps the previous autosave when collection fails (#2746)
- Fixed **`state list`, `state show`, and bulk storage reads**: `state list` shows modified dates, `state show` reports cookie and origin counts (`cookieCount` and `originCount` in JSON, with `summary` unchanged), and `storage local` and `storage session` keep keys such as `__proto__` (#2747)

### Documentation

- Added the **Firefox engine guide** (`/engines/firefox`) and updated CLI help, MCP tool schemas, command references, and core skills for Firefox support and form command behavior (#2208, #2227, #2595, #2633)

### Contributors

- @Afloat16
- @Bella-rab
- @Ehsan-hash
- @MrCoder
- @OBOneProtocol
- @Railly
- @adity982
- @cavalcanticampos
- @ctate
- @devxoul
- @fitchmultz
- @funnyjacy
- @hanneslipusch
- @hyunjinee
- @kevingatera
- @lahfir
- @leejaew
- @lurenjia534
- @osrjv
- @patrickballard
- @pei711
- @pqminh27
- @shtefcs
- @sx4im
- @thecodeartificerX
- @yusufgngor

## 0.44.0

### New Features

- Added a **Ladybird provider**: `-p ladybird` drives Ladybird over WebDriver, headless by default or with `--headed`. Safari and Ladybird share one local driver launcher, and the WebDriver client now honors `Content-Length`, so it no longer hangs on drivers that keep the connection open. Snapshots and refs stay Chrome-only, as with Safari (#2721)
- Added **background tab controls**: `tab keep live [tab]` keeps a background tab running at full speed instead of throttled, `tab keep throttled` returns it to the default, and `tab keep frozen <tab>` pauses it until the agent switches back. The daemon unfreezes a tab before any command runs on it and when the session closes (#2624, #2627)
- Added **right-click, middle-click, and modifier keys** to `click` and `dblclick` with `--button` and `--modifiers`. A double click now sends two full clicks (#2594)
- **WebMCP announcements** now tell agents what the page's tools are and when to use them, list each tool as `[origin] name [frame]: description` with full descriptions for small catalogs, mark tools from other origins as cross-origin, and include a ready-to-run `webmcp invoke` command for the page's own tools. `webmcp invoke` also accepts the JSON input right after the tool name (#2606, #2591, #2720)
- Added **feature flag overrides** to the `vercel` skill, renamed from `protected-vercel-deployments`. Agents set the Flags SDK override cookie so only their own browser sees a variant, instead of changing the flag for everyone on the environment (#2441)

### Behavior Changes

- **Unknown flags are rejected** across command parsers instead of being read as selectors or file paths, or ignored. Arguments after `--` stay literal in the CLI and MCP (#2665)
- **Refs from a replaced document fail** with a "no longer loaded" error after a full page load or an iframe navigation, instead of acting on the wrong element. Take a new snapshot after each load (#2685)
- **`fill`, `type`, `check`, `uncheck`, and `select` check the target first** and refuse with a stable `code` (`not_editable`, `read_only`, `disabled`, `not_checkable`, `option_not_found`, `ambiguous`, `not_multiple`, `malformed_value`) without changing the field. `fill` sets date, time, color, and range inputs directly, `select --by value` or `--by label` resolves an ambiguous option, and a value the page changes afterward is reported as a warning (#2687)
- **`snapshot -s <sel>` covers every match**, not only the first. The cursor-interactive scan now refs `<summary>`, native controls with non-interactive roles, and clickables inside open shadow roots, without writing attributes to the page (#2688)
- **`upload`, `network har stop`, `diff snapshot`, and `diff url` check their preconditions**. `upload` resolves relative paths against the CLI's working directory and fails on a missing file or a target that is not a file input, `har stop` fails when nothing is recording, `diff snapshot` without `--baseline` compares against the tab's last snapshot, and `diff url` prints its result and honors `--screenshot` and `--full` (#2689)
- **`--restore`, `--restore-save`, and `--restore-check-*` travel only through the settings patch**, like the other session settings. A save policy without a key applies to the running key, a key change on a command that never launches closes the browser without relaunching it, and `get cdp-url` and `session info` leave the restore settings alone. A launch that fails after a key change closes the new browser without saving (#2667)

### Security

- **Stream server `/api` routes** now require a same-origin request and a loopback `Host`, and rejected requests carry no CORS headers (#2678)
- **Stream WebSocket upgrades** require the `Origin` to match the `Host`, so a page on another localhost port can no longer read frames or inject input (#2682)
- **An allowlist that lists no domain is an error** from the flag, environment, config, or MCP, instead of turning containment off. An empty `AGENT_BROWSER_ALLOWED_DOMAINS` now fails for commands that run a browser; unset it to run without containment. `chat` no longer lets the model answer `confirm` or `deny` (#2683)
- **MCP tool arguments** can no longer be read as global CLI flags, and flag-shaped values in fields that are not passed literally are refused (#2681)
- **Saved flow replay** sends only each command's interaction fields and runs under the current session's settings, plugins, and policy (#2607)
- **Daemon warnings** travel out of band, so page-controlled JSON can no longer forge `postActionWarning` or `sessionSetupWarning` (#2693)
- **Session lock files** are created owner-only on Unix (#2676)

### Bug Fixes

- Fixed **clicks on elements at the viewport edge or that reflow** missing while reporting success. Clicks, hover, and tap now scroll the point into view, wait for layout to settle, and press the settled point (#2587)
- Fixed **ref clicks inside nested and cross-origin frames** landing on the parent page. The press is verified to reach the ref, an element it activates, or a frame it embeds (#2611)
- Fixed **refs lost after a failed snapshot**. Snapshot, snapshot diff, and annotated screenshots replace refs only on success (#2666)
- Fixed **session setup lost on relaunch**. Viewport, user agent, media, timezone, locale, geolocation, headers, offline mode, and init scripts carry across a relaunch and apply to new tabs and windows, and `set device` mobile presets enable touch emulation (#2686)
- Fixed **`select` on custom ARIA comboboxes and listboxes** such as Radix and Headless UI, which reported success without changing anything (#2592)
- Fixed **env and config connection targets** replacing a browser attached with `connect`. `AGENT_BROWSER_CDP`, `AGENT_BROWSER_PROVIDER`, `AGENT_BROWSER_AUTO_CONNECT`, and their config keys now apply only to a session with no target, and CDP headers are bound to their endpoint (#2642)
- Fixed **two concurrent first commands** spawning two daemons for one session (#2648)
- Fixed **direct-page providers** dropping page events, which left logs empty and recordings unable to finish (#2445)
- Fixed **WebMCP on Chrome 157 and later**, and cross-origin iframes timing out under `--allowed-domains` on Chrome 157 (#2700)
- Fixed **temporary Chrome profiles** left behind by killed daemons. Each launch removes profiles older than two hours whose Chrome is gone (#2586)
- Fixed **installs under Volta** leaving a dangling global link, and failed fallback downloads leaving a 0-byte binary (#2675)
- Fixed **pin-tab** taking two paths that could disagree; it now travels only through the settings patch (#2643)

### Documentation

- Launched the **agent-browser.dev homepage** with a Browser/Desktop switcher. The docs introduction moved to `/introduction` (#2411, #2625, #2626, #2638, #2658, #2659, #2717, #2718, #2719)

### Contributors

- @FredAmartey
- @HoneyTyagii
- @Mohammad-Maraqa
- @Raed2180416
- @Railly
- @ZhYGuoL
- @Zhao0335
- @cavalcanticampos
- @ctate
- @danted4
- @dwin-gharibi
- @hassnalalshaikh
- @holny
- @hyunjinee
- @jamesvclements
- @jpelaez-23blocks
- @kevingatera
- @lahfir
- @linzch3
- @luxleader
- @on101094
- @riesvriend
- @shtefcs
- @swjtuhuangjunfu
- @xunguangzlj-cloud
- @yavorpunchev

## 0.43.0

### New Features

- Added **snapshot hints** for controls whose accessible name is empty or shared with another ref in the same snapshot. The hint follows the ref and lists the control's icon, image file, `data-testid`, `name` or `id`, and the text of the nearest row or list item (#2578)
- Added a **Modern Web Guidance skill** that retrieves Chrome's guidance for a task and checks the built page in agent-browser (#2577)

### Bug Fixes

- Fixed **commands on closed tabs** waiting for the timeout. A command whose tab closes before Chrome answers now fails with `Target closed: CDP session <id> detached` (#2576)
- Fixed **recordings with an emulated device scale**, which now capture at full density by switching to screenshots when a screencast frame is below the page's scale (#2572)

### Improvements

- Native binaries now ship as **per-platform packages**, so an install downloads only the binary for the host platform, and the global command links to it when install scripts are blocked (#2150)
- **Snapshots of large pages** parse the accessibility tree once, so they finish sooner (#2509)

### Documentation

- Added a **Modern Web Guidance** guide to the docs (#2546, #2573, #2575)

### Contributors

- @ctate
- @lahfir
- @shuding

## 0.42.0

### New Features

- Added **saved flows** (experimental): record a browser task once, then replay its requests. A run tries direct HTTP first, then the same request from the page, then a replay of the recorded commands, and saves the tier that worked. Runs send requests only to public addresses, and saving waits for in-flight requests and follows redirects to the end (#2236, #2397, #2432, #2433, #2444)
- **MCP tools** now list only the shared arguments each tool uses (#2311)

### Bug Fixes

- Fixed **session reuse and relaunch**, now decided in one place in the daemon. A connection target is kept only after an attach succeeds, and security settings persist across daemon restarts (#2396, #2418, #2429)
- Fixed **Safari and iOS WebDriver sessions** being dropped (#2385)
- Fixed **fill and type** altering literal text, and **mouse and element coordinates** losing fractional values (#2394, #2393)
- Fixed **percent-encoded proxy credentials** not being decoded (#2389)
- Fixed **downloads** moving local files from an attached Chrome (#2392)
- Fixed **MCP tool results** that repeated JSON stdout (#2390)
- Fixed **unknown commands and cookie operations**, now rejected, and **misplaced global options** in batch commands (#2383, #2386)
- Fixed **errors output** to print page error text, and labeled `storage clear` as storage rather than the request log (#2427, #2428)
- Fixed **macOS Chrome discovery** for apps installed in the user's Applications folder (#2388)
- Fixed **Windows recording** opening ffmpeg console windows (#2382)
- Skipped a repeat `Browser.getVersion` call after the outdated-browser check (#2420)

### Improvements

- The **core skill** now tells agents to prefer snapshots: screenshot only when asked or for content the DOM cannot represent, and wait and snapshot again when an expected element is missing (#2453, #2461)
- The package now declares a **Node 22 minimum** and drops `engines.pnpm` (#2404)
- Docs and dashboard chat use **openai/gpt-6-luna-fast** (#2440)
- Upgraded the repository to **TypeScript 7**

### Contributors

- @Railly
- @ctate
- @lahfir

## 0.41.2


### New Features

- Added **targeted skill references** with `skills get <name> --ref <ref>` and the MCP `agent_browser_skills_get` tool's `refs` argument, so agents can load one reference or template at a time (#2310)
- Added **Chrome security warnings** when newer stable releases list CVE fixes, without blocking commands. Set `AGENT_BROWSER_NO_VERSION_CHECK=1` to skip the check (#2309)

### Bug Fixes

- Fixed **session restarts** when commands omit or change timeout settings, preserving open pages and reusing the running daemon's default timeout for waits (#2288)
- Fixed **bare `open`** dropping configured profiles and browser arguments and relaunching Chrome with a temporary profile (#2287)
- Fixed **browserless commands** starting a browser when launch options are set in the environment (#2309)
- Fixed **Windows home directory detection** to respect `USERPROFILE`, and kept the MCP tool catalog's line endings consistent for Windows tests (#2305)

### Improvements

- Slimmed **the core agent skill** and routed detailed guidance to references, with instructions to pass `--session` on every command (#2303, #2312)

### Documentation

- Simplified **the README**, moved detailed guidance to the docs site, and corrected source build instructions (#2302)

### Contributors

- @Railly
- @ctate
- @fahimscirex
- @holny
- @lahfir
- @zyz619963502zyz


## 0.41.1

### Bug Fixes

- Fixed **cookie attributes** so `cookies set` honors `--http-only` and `--same-site`, preserves the existing aliases, and rejects unknown arguments (#2256)
- Fixed **page error clearing** so `errors --clear` removes captured errors (#2253)
- Fixed **MCP selector waits** so bare integer selectors return an error instead of becoming timed waits (#2254)
- Fixed **plugin error redaction** so sensitive operations omit unsupported protocol values (#2255)
- Fixed **invalid limit handling** so overflowing idle timeouts and invalid output limits produce warnings instead of overflowing or being silently ignored (#2250, #2258)
- Removed **unpinned npx execution permission** from the installed agent skill (#2249)

### Documentation

- Documented **stdin MCP connections** that reuse one server process in Vercel Sandbox (#2248)
- Configured **desktop documentation routes** and the desktop sitemap for the docs site (#2278)

### Contributors

- @Railly
- @lahfir


## 0.41.0

### Breaking Changes

- **`@agent-browser/eve` tools now come from the MCP tool catalog.** The extension exposes the CLI's MCP tools instead of 21 hand-written ones, so tool names and inputs change: `navigate` is `open`, `evaluate` is `eval`, `press_key` is `press`, `select_option` is `select`, `set_checked` is `check` and `uncheck`, `get` is `get_text`, `get_url` and the other `get_*` tools, `tabs` is the `tab_*` tools, and `wait_for` is the `wait_*` tools. The same names apply to `@agent-browser/eve/tools` overrides. The sandbox needs agent-browser 0.41, which the extension installs by default (#2241)

### New Features

- Added **`agent-browser mcp call <tool> '<json>'`** to run one MCP tool without a stdio session and print its result as JSON with the agent-browser version, for runtimes that cannot keep a process open between tool calls (#2238)
- Added **`@agent-browser/sandbox/mcp-tools.json`**, every MCP tool with its title, description, input schema, annotations and profiles, generated from the CLI and checked by a test (#2240)

### Improvements

- **`@agent-browser/eve` runs each tool as its own short-lived process**, so no `agent-browser` process outlives a tool call. The 28 `core` tools are listed to the model and the other 14 are deferred, found with `eve__search`, which keeps the listed tool context at its previous size (#2241)

### Bug Fixes

- **MCP tool arguments can no longer set global flags.** The CLI reads global flags anywhere in its arguments, so a value such as a selector or `extraArgs` entry could carry its own `--allowed-domains` and override the server or caller allowlist. Tool calls that try are now rejected (#2238)

### Contributors

- @Railly
- @lahfir

## 0.40.0


### Breaking Changes

- **`@agent-browser/eve` now requires eve 0.84.0 or later.** eve 0.84.0 rejects extensions built by earlier releases, so the extension is now built with it. Apps on older eve should stay on `@agent-browser/eve@0.39` (#2226)

### New Features

- Added **one MCP server per Vercel Sandbox** with `startAgentBrowserMcp` in `@agent-browser/sandbox/vercel`, which keeps a single `agent-browser mcp` running over Sandbox stdin, and `connectAgentBrowserMcp` for any runtime that exposes stdin and stdout streams (#2228)
- Added **`--omit-command`** to `batch` and `omitCommand` to the MCP batch tool, replacing repeated raw command arrays in JSON output with zero-based indexes (#2216)

### Bug Fixes

- Fixed **`state load` and launch-time storage restores** exposing saved tokens to page scripts and writing one origin's storage into another after a redirect; storage is now written through DevTools only while the page is on the saved origin, and skipped origins are reported (#2212)
- Fixed **`<session>.config` files** piling up in the socket directory after daemons exit (#2128)
- Fixed **mocked cross-origin responses** failing CORS: `network route --body` now takes `--allow-origin <origin>` (also in the MCP `network_route` tool) to answer preflights and send CORS headers to that origin, and sends a JSON body as `application/json` when no content type is set (#2229)
- Fixed **Windows sessions** where a dead daemon could keep holding a pinned tab, and where two sessions with the same name in different socket directories could connect to each other's daemon (#2223)

### Contributors

- @OwenKephart
- @Railly
- @lahfir
- @hichipli
- @jomatsu


## 0.39.4


### Bug Fixes

- Fixed **`wait --download`** timing out when the download finished before the wait started, and moving the file to the requested path (#2027)
- Fixed **`--allowed-domains` launches** failing with "Cannot find default execution context" on pages that embed cross-origin iframes (#2116)
- Fixed **full-page screenshots** on high-DPI displays being twice the page size with the page in the top-left quarter (#2125)
- Fixed **selector screenshots** being blank for elements outside the first viewport, after scrolling, or inside iframes (#2126)
- Fixed **unresponsive tabs** permanently breaking a session; a wedged tab now fails with `page_wedged` and, in a launched browser, is replaced after a second timeout (#2100)
- Fixed **`--pin-tab`** so another session cannot take a pinned tab with `tab <targetId>` (#2135)

### Contributors

- @Railly
- @WianBroes
- @justjavac
- @aamirhullur
- @zyz619963502zyz


## 0.39.3

### Bug Fixes

- Fixed **auth encryption keys** being overwritten when the configured key or existing key file is invalid, preserving access to previously saved credentials (#2178)
- Fixed **project config trust** so auto-discovered files cannot set executable paths, browser arguments, or plugins; `plugin add` now writes the user config by default (#2180)
- Fixed **MCP access limits** so tool arguments cannot override the server's network, file, policy, or host access settings (#2181)
- Fixed **inspect WebSocket origins** so browser connections must come from the local Chrome DevTools origin (#2182)
- Fixed **stale process cleanup** so daemon restarts, `close --all`, and dashboard shutdown check process identity before sending signals (#2183)
- Fixed **copied Chrome profiles** so their saved preferences mark the copy as cleanly closed, avoiding repeated crash-restore prompts while retaining saved tabs (#2189)
- Fixed **dashboard chat sessions** so commands stay in their thread's session, background turns remain attached to that session, and closed sessions stop their chat (#2190)
- Fixed **Windows output capture** so detached daemons and dashboards do not hold the CLI's output pipes open, and MCP output draining is bounded after child exit (#2160)

### Improvements

- Improved **CDP startup attachment** so `connect` and `--cdp` wait up to two seconds for a debugging port that is still refusing connections (#2159)

### Contributors

- @lahfir
- @holny
- @pei711
- @Muhtasham
- @BetterAndBetterII
- @dwin-gharibi

## 0.39.2

### Bug Fixes

- Fixed **paused network requests** being lost when the CDP event receiver falls behind, preventing requests from remaining stalled (#2110)
- Fixed **domain-filtered redirects** so `open` reports an error when the main document redirects to a blocked host (#2114)
- Fixed **Eve compatibility** with the current tool contract and sandbox execution model (#2157)
- Fixed **browser launch arguments** so commas and negative coordinates inside flag values are preserved in `--args` and `AGENT_BROWSER_ARGS` (#2141)
- Fixed **MCP argument validation** so undeclared keys return an error instead of silently selecting default behavior (#2175)
- Fixed **click and double-click targeting** so hidden, disabled, and off-viewport elements return an error instead of reporting success (#2173)
- Fixed **CDP attachment persistence** so follow-up commands retain the attached browser (#2155)
- Fixed **stale element references** so ambiguous recovery fails instead of selecting another element (#2145)
- Fixed **target and session invalidation** when related CDP events arrive in the same batch (#2176)
- Fixed **policy loading failures** so unreadable or invalid policy files deny actions instead of continuing without the policy (#2179)

### Testing

- Made **native E2E fixtures** independent of live websites and installed the required Obscura binary for engine verification (#2113)

### Contributors

- @Railly
- @lahfir
- @cmpadden
- @holny
- @KimHyeongRae0
- @jin-2-kakaoent
- @asif786ka
- @tlq5l
- @aniketsaurav18
- @jerryfane

## 0.39.1

### Bug Fixes

- Fixed **duplicate command execution after a lost daemon response** so mutating and launch commands are no longer retried after any request bytes have been sent. CLI JSON and MCP responses report `outcome_unknown` so callers can inspect the result before retrying; read-only commands and failures before sending retain their retries (#2085)

### Contributors

- @Railly
- @rotemb-wond

## 0.39.0

### New Features

- Added an experimental **Obscura engine** (`--engine obscura`), launched and cleaned up locally like Chrome with bounded startup and CLI/MCP support. Obscura still has accessibility and rendering gaps, so review the engine page before choosing it (#1876)
- Added **private CA trust for CLI HTTPS requests** so `read`, `install`, `upgrade` and `doctor` work behind TLS inspection. `--ca-cert` now applies to them on every platform, the new `--use-system-ca` uses the operating system trust store, and `SSL_CERT_FILE` is a fallback. Certificate verification always stays on (#2006)

### Bug Fixes

- Fixed **selector-scoped snapshots** (`snapshot -s`) so elements under ignored wrappers are no longer printed twice and shadow root content of a selected custom element is no longer dropped (#2043)
- Fixed **`--auto-connect`** to wait up to 30s while Chrome 144+ shows the remote-debugging prompt, so it no longer opens repeated prompts or fails with "No running Chrome instance found" (#2026)
- Fixed **daemon responsiveness during long commands** so it keeps accepting connections, including `close`, while a command holds the state lock, and a SIGTERM sent in that window is no longer lost (#2059)

### Documentation

- Migrated the **docs site** to Geistdocs (#1887)

### Contributors

- @NamanSatish
- @Railly
- @SGavrl
- @SUSINDRAREDDY
- @godtail
- @jadenfix
- @niieani

## 0.38.2

### Bug Fixes

- Fixed **auth vault login** to pick usable controls when hidden duplicates exist, and to bind credential entry to the selected field so replaced fields or redirected focus are rejected before submitting (#2014)
- Fixed **chat mode** to allow `webmcp`, `skills`, and other top-level browser commands, so the model uses page WebMCP tools instead of falling back to `eval` (#2015)
- Fixed **Kernel profiles** so `KERNEL_PROFILE_NAME` sessions send the profile as an object instead of failing with a 400, and added `KERNEL_PROFILE_SAVE_CHANGES` to opt into saving changes back (#2004)
- Fixed **Chrome freezing after launch** by draining its stderr for the browser's lifetime, so a full log pipe no longer blocks the browser (#2003)
- Fixed **Browser Use** by switching to Cloud V4, which creates, attaches to, and stops the same browser with bounded timeouts (#1879)
- Fixed **Vercel Sandbox shared memory detection** by measuring `/dev/shm` capacity and adding `--disable-dev-shm-usage` below 256 MiB, so Chrome no longer terminates renderers on the undersized mount (#1890)

### Improvements

- Upgraded the **eve integration** from eve 0.47.3 to 0.57.0, so apps on eve 0.50 and later build again (#1945)

### Documentation

- Updated the **contact sheet example** with the loading-flash demo output (#1871)

### Contributors

- @Railly
- @benjamincanac
- @boatri
- @luxleader
- @petehunt
- @robertjamesprior
- @simonellefsen
- @zyz619963502zyz

## 0.38.1

### Bug Fixes

- Fixed **recording cursor and mouse movement timing** so cursor rendering stays synchronized with page content during drags and timed mouse moves (#1869)

### Documentation

- Added Vercel Labs product and project status badges to the README (#1868)

### Contributors

- @ctate
- @Railly

## 0.38.0

### New Features

- Added **conditional screenshots** with `screenshot --if-changed` to skip unchanged captures and `--threshold <0-1>` to tolerate small pixel differences. Screenshot history is scoped to each tab and capture mode, and unchanged captures omit the image path to save tokens (#1813)
- Added **automatic snapshot deltas** with `snapshot --delta`, which returns a full baseline followed by an unchanged revision or compact structural changes. Use `--full` to refresh the baseline (#1811)
- Added **persistent snapshot refs** for surviving DOM elements across same-document changes. Replaced elements and navigated pages or iframes invalidate their refs without recycling identifiers (#1812)
- Added **human-like pointer movement** with session `--input-mode`, per-action `--human` for clicks and drags, and reproducible curved `mouse move` paths (#1810)
- Added **recording presentation tools**: `--cursor` renders an animated pointer and click ripple, while `--contact-sheet` saves a timestamped PNG summary of visual changes (#1807, #1808)
- Added **stateful auth vault login** with `auth login --no-navigate`, which fills an already prepared login page after verifying its origin against the credential URL (#1771)
- Added **WebMCP catalog updates** to normal browser responses. Concise, content-bounded summaries appear on initial discovery and catalog changes, while full schemas remain opt-in (#1842)

### Improvements

- Improved **recording frame timing** by holding the latest Chrome frame between repaints so the output duration follows the requested frame rate (#1806)

### Bug Fixes

- Fixed **CDP transport recovery and shutdown** so malformed transport messages do not strand unrelated commands and failed initialization disconnects cleanly (#1739)
- Fixed **dropdown label matching** to normalize whitespace, including non-breaking spaces, when selecting options by visible label (#1736)

### Documentation

- Clarified **reliable browser wait strategies** by recommending page-specific selectors, text, URLs, or JavaScript conditions and reserving `networkidle` for pages known to become quiet (#1834)

### Contributors

- @ctate
- @Railly
- @mauricioantolin
- @mecampbellsoup
- @evrenverse
- @judegao
- @petehunt

## 0.37.1

### Bug Fixes

- Fixed **Windows headless Chrome desktop artifacts** by isolating owned headless Chrome on a private desktop and ensuring its process tree is cleaned up when the daemon exits or is forcibly terminated. Headed and externally connected browsers retain their existing desktop behavior (#1498, #1820)

### Contributors

- @ctate

## 0.37.0

### New Features

- Added **higher-quality video recording**: `record start` and `record restart` now capture the current active page at 30 fps by default, support `--fps 1-60`, use `Page.startScreencast` for smoother motion, and preserve wall-clock timing. WebM and MP4 output are documented, and `doctor` reports the ffmpeg recording dependencies (#1763, #1776, #1778)
- Added **WebMCP availability output** so navigation responses advertise when a page exposes allowed WebMCP tools, including availability metadata for CLI, JSON, and MCP clients (#1760)
- Added **session setup inheritance for new tabs**. Tabs opened with `tab new` or through page clicks now inherit the active session's headers, credentials, user agent, locale, timezone, geolocation, offline mode, routes, color scheme, and init scripts before their first navigation (#1777)

### Bug Fixes

- Fixed **recording startup validation** so missing ffmpeg, extensionless output paths, and invalid recording options fail before browser or recording state changes. Failed replacements preserve the active take, and ffmpeg errors now include useful diagnostics (#1778)
- Fixed **recording navigation state** so URL navigation during recording clears stale element refs, frame scope, and page WebMCP state like normal navigation (#1776)

### Contributors

- @jamesvclements
- @ctate
- @Railly

## 0.36.0

### New Features

- Added experimental **WebMCP support** for discovering and invoking tools provided by the current page, including frame-aware tool selection, detached results, cancellation, bounded metadata and output handling, and an opt-in MCP tool profile. WebMCP is enabled by default for locally managed Chrome and can be disabled with `--no-webmcp` or `AGENT_BROWSER_NO_WEBMCP`.
- Added a **WebMCP generation skill** that helps agents expose existing page workflows as validated page tools while recording safety constraints, deterministic checks, and fallback behavior.

### Improvements

- Updated the **eve integration** to 0.47.3 and raised its compatibility floor to 0.39.1.
- Updated **brace-expansion dependency resolutions** across the project lockfiles.

### Bug Fixes

- Removed the obsolete **Lightpanda session timeout** argument so launches use the current supported server options.

### Contributors

- @ctate
- @Railly
- @anupamme
- @arrufat

## 0.35.2

### Security

- Hardened **dashboard origin validation and reverse-proxy access** with same-origin provenance enforcement that defends against DNS rebinding, form/header smuggling, and cross-origin requests. Reverse-proxied origins now require exact HTTPS allowlisting and generated token authentication, while tokenless IPv4 and IPv6 loopback access remains supported. Dashboard options are validated strictly, and CLI and MCP lifecycle behavior is aligned (#1738)

### Bug Fixes

- Fixed **root remote CDP WebSocket URLs with query strings** to insert the required slash before the query while preserving the encoded query (#1735)

### Contributors

- @ctate
- @Railly

## 0.35.1

### Bug Fixes

- Fixed **Windows ARM64 launcher selection** to prefer a native ARM64 executable when present and fall back to the published x64 executable through Windows emulation when it is not (#1725)
- Fixed **stream URL tracking** to emit active main-frame URL updates for full-document, History API, and fragment navigation, while rebinding correctly after active-tab changes and ignoring child-frame or background-tab navigation (#1682)
- Fixed **snapshot diff element references** by resetting ref numbering for each diff, invalidating refs across URL navigations, and preserving the previous refs when a diff fails (#1719)

### Improvements

- Updated **Rust dependencies** to `rustls-webpki` 0.103.13 and `quinn-proto` 0.11.17 (#1723, #1720)

### Contributors

- @ctate
- @Railly
- @Angelmmiguel
- @anupamme
- @nexxusbruno-ship-it

## 0.35.0

### New Features

- Added **private proxy CA trust for locally launched Chromium on Linux**. Use `--ca-cert <path>`, `AGENT_BROWSER_CA_CERT`, or `caCert` in config and MCP to import a PEM bundle or DER certificate into an isolated NSS trust store without disabling hostname, validity, or unrelated-authority verification. The effective CA persists across commands in a running session, equivalent certificate content reuses Chromium, and `--no-ca-cert` explicitly clears retained trust. Unsupported launch modes and conflicting CA options return actionable errors (#1669)

### Improvements

- Added a bundled **protected Vercel deployments skill** that guides agents through short-lived Trusted Sources OIDC authentication, authorized automation bypasses, and explicit human handoffs for dashboard-only configuration (#1705)

### Contributors

- @Railly
- @ctate
- @bilby91

## 0.34.0

### New Features

- Added **persistent session-to-tab binding for shared Chrome sessions**. Named sessions connected through `--cdp` or `--auto-connect` now remember their CDP target across commands and daemon restarts, and CDP target ids can be used directly as tab references. Start each session with `--pin-tab` to make the binding strict, so a tab closed externally returns a stable `tab_gone` error instead of silently adopting a neighboring tab. JSON output includes `data.targetId` and an optional sanitized `data.lastUrl`; batch exposes the same recovery data under `result` (#1589)

### Improvements

- Added a **Remote Agent Browser provider guide** covering Vercel authentication, disposable and stable sessions, custom VCR images, snapshots, and live-view URLs (#1648)

### Bug Fixes

- Fixed **parallel sessions sharing one Chrome hijacking each other's tabs**. Event-discovered targets no longer steal a pinned session's active tab, re-attach restores the persisted target instead of selecting index 0, and preliminary plus existing-daemon `--cdp` and `--auto-connect` paths preserve explicit pin enable and disable. Agent skill guidance now requires a named `--session` before the first command (#1589)
- Fixed **`agent-browser doctor` hanging on Chrome version detection**. Windows reads the version from the executable resource table without spawning Chrome; other platforms bound the version subprocess with a deadline, kill, and reap so inherited output handles cannot block forever or leave an orphan browser (#1641)

### Contributors

- @Railly
- @huozhi
- @soichisumi
- @dandaka
- @mvanhorn

## 0.33.2

### New Features

- Added **input priority and per-client delivery settings** to the stream server: each WebSocket connection now splits into a reader task and a writer loop, so clicks and keystrokes dispatch to the browser without queueing behind a frame write. Adds a per-client `{"type":"config","maxFps":N}` cap (1 to 120, `0` uncapped) and opt-in ack pacing via `{"type":"config","pacing":"ack"}` with `{"type":"ack","seq":N}`, which keeps one frame in flight so a stalled client never drains a backlog. Both settings can also be declared on the connection URL (`?pacing=ack&maxFps=10`), the only way to cover the opening frame. Every frame now carries a monotonic `seq` (#1594)
- Added **configurable stream encoding**: frames were hardcoded to jpeg quality 80 at the session viewport, so frame rate was the only bandwidth lever. `AGENT_BROWSER_STREAM_QUALITY`, `AGENT_BROWSER_STREAM_MAX_WIDTH` and `AGENT_BROWSER_STREAM_MAX_HEIGHT` are read once per daemon and cut bytes without dropping frames: on a busy page at 1280x720, quality 20 takes a frame from 54 KB to 25 KB, and quality 20 at 640x360 takes it to 9 KB, frame rate unchanged in both. Width and height default to the session viewport, so a larger viewport is never downscaled unless both are set (#1626)

### Behavior Changes

- **Frame delivery is now latest-wins.** The stream server holds only the newest frame and reads it at send time, so frames produced while an earlier one is still being written are skipped. A client that assumed it received every frame from the WebSocket now receives fewer. Nothing in this repo consumes the stream that way, since `record` captures through CDP and the dashboard is a viewer, so this affects external consumers only (#1594)
- **`metadata.timestamp` now carries a real value.** It was always 0, because CDP sends the capture time as a float in seconds and the code read it as an integer. It is now epoch milliseconds, so a client can measure how stale the frame it is drawing is. A client that treated 0 as unknown is unaffected (#1594)

### Bug Fixes

- Fixed **keyboard input over the stream**, which worked in none of the three shapes the docs publish: an absent `key`, `code`, or `text` reached CDP as an explicit null, which rejects the whole command, so every key release and every non-printable key was silently dropped, the dashboard's own payloads included (#1594)
- Fixed **click latency behind mouse movement**: input dispatch awaited Chrome's reply before reading the next message, so a click sat one round trip behind every queued mouse move. After a 300-event sweep a click landed 2471ms late; it now lands in 6ms (#1627)
- Fixed **`stream disable`** returning while a slow client's input reader was still running (#1594)

### Contributors

- @Railly
- @kevingatera
- @WebCloud

## 0.33.1

### Behavior Changes

- The daemon now ships a **default idle timeout of 1 hour**: after an hour with no commands or dashboard input it saves configured restore state, closes the browser, and exits, so integrations that die without calling `close` no longer leak the daemon and its Chrome tree indefinitely. Sessions without `--restore` or another restore key discard transient browser state and open tabs when they shut down. Set `AGENT_BROWSER_IDLE_TIMEOUT_MS=0` to restore the old always-persist behavior, or any other value to tune it. Dashboard mouse, keyboard, and touch input reset the timer. The default never closes headed browsers, including Safari and iOS WebDriver sessions, or user-attached browsers that may be in direct human use. Provider-owned cloud browsers remain eligible for cleanup, and an explicitly configured timeout applies to all browsers, as before (#1605)

### Bug Fixes

- Fixed **tab recovery and selection** to avoid daemon hangs on Memory Saver-discarded tabs by selecting a live renderer on CDP connect, reviving tabs on switch or after close, treating dialog-blocked tabs as live, preserving refs on rejected operations, and surfacing recovery state across CLI, JSON, and MCP output (#1543)
- Fixed **a11y selector errors** to report invalid CSS selectors cleanly instead of exposing raw browser evaluation stack traces in text and JSON output (#1604)

### Contributors

- @ctate
- @Railly
- @joelhooks
- @jadenfix

## 0.33.0

### New Features

- Added **axe-core accessibility audits** with `agent-browser a11y [url]`, WCAG tag filtering, selector scoping, iframe-aware text and JSON results, an embedded offline and CSP-safe audit engine, and a matching MCP tool (#1596)

### Contributors

- @ctate

## 0.32.4

### Bug Fixes

- Fixed **find role** to match implicit ARIA roles and browser-computed accessible names through the accessibility tree, so semantic elements like `<h2>` (heading) and `<ul>` (list) resolve, with case-insensitive substring name matching that mirrors Playwright's `getByRole` (#1552)
- Fixed **element-not-found errors** to preserve the locator detail (selector, role, name, or index) instead of flattening every miss into one generic message, and aligned the advertised `find` actions with the set the dispatcher actually accepts (#1553)

### Contributors

- @Railly
- @cooleryu

## 0.32.3

### New Features

- Added **HAR response body capture** with text bodies embedded by default and configurable `all`, `text`, and `none` content modes across the CLI and MCP surfaces (#1578)
- Added a **derive-client skill** for recording browser traffic and generating reusable API clients from HAR request and response data (#1578)

### Contributors

- @ctate

## 0.32.2

### Improvements

- Updated **eve extension packaging** for eve 0.25.1, adopting the new source and dist extension manifest format, updating the eve example to stable AI SDK releases, and keeping extension tests aligned with eve's scoped config registry (#1570)

### Contributors

- @AndrewBarba

## 0.32.1

### Improvements

- Widened **eve compatibility** for `@agent-browser/eve` to accept eve 0.23 and future major releases without peer-resolution warnings (#1563)

### Documentation

- Standardized **eve branding** to use lowercase styling across the docs, examples, package readmes, and release notes (#1557)

### Contributors

- @ctate

## 0.32.0

### New Features

- **eve extension** - Added `@agent-browser/eve`, an eve extension that mounts the agent-browser tool set with namespaced browser tools, sandbox bootstrap helpers, docs, examples, CI, and release packaging (#1547)

### Security

- Hardened **domain allowlists** by blocking WebRTC bypasses, applying network containment across launch modes, workers, popups, restored state, and reused daemon sessions, rejecting unsafe startup arguments, and adding Chrome regression coverage (#1546)

### Bug Fixes

- Fixed **completed-page waits** so load and DOMContentLoaded waits resolve immediately when the current document is already ready, with structured eve wait timeout handling and focused coverage (#1554)

### Contributors

- @ctate
- @dnukumamras

## 0.31.2

### New Features

- **WebGPU launch preset** - Added `--webgpu` across the CLI, config, environment, and MCP surfaces, with hardware backends on macOS and Windows, software Vulkan on Linux, automatic Xvfb for displayless headed sessions, and a `doctor --webgpu` render and screenshot probe (#1529)

### Improvements

- Added periodic **restore-state autosaves** while the browser remains open, preserving recent state after a browser window is closed by hand and capturing background page changes while honoring the restore save policy. The interval is configurable with `AGENT_BROWSER_AUTOSAVE_INTERVAL_MS` (#1509)

### Contributors

- @ctate

## 0.31.1

### Bug Fixes

- Fixed the **React renderer** so it picks the react-dom renderer instead of hardcoding renderer id 1, which prevented reading an empty tree on Next.js 16.3 Turbopack (#1491)

### Contributors

- @gaojude

## 0.31.0

### New Features

- **Restore workflow** - Added `--restore`, `--restore-save`, restore validation flags, worktree-scoped `session id`, `session info`, and `--namespace` so agent runs can use stable, isolated, automatically restored browser state without managing state files by hand (#1486)

### Improvements

- Hardened **session lifecycle handling** with explicit daemon and browser compatibility checks, lifecycle status output, MCP support for restore options, and safer auto-save behavior that avoids overwriting good state after a failed restore or failed validation (#1486)

### Bug Fixes

- Fixed **restore lifecycle edge cases** around switching restore keys with a live browser, daemon configuration startup races, launch mode validation, and clearing restore failures after an explicit state load (#1486)

### Contributors

- @ctate

## 0.30.1

### Bug Fixes

- Fixed **URL waits** so `wait --url` and `waitforurl` honor glob patterns such as `**/dashboard` against the full active URL (#1483)

### Contributors

- @gaearon

## 0.30.0

### New Features

- **Read command** - Added `agent-browser read [url]` and the matching MCP tool for agent-readable text extraction. URL reads prefer Markdown, try `.md` and nearby `llms.txt` docs, support outlines, filters, raw and JSON output, headers, and domain/output safeguards; omitting the URL reads the rendered active tab DOM with current browser state (#1480)

### Contributors

- @ctate

## 0.29.1

### Improvements

- Defaulted **sandbox system dependency installs** so the eve and Vercel sandbox helpers install Chromium's required libraries unless explicitly disabled, making first-run sandbox setup simpler (#1469)

### Contributors

- @ctate

## 0.29.0

### New Features

- **Sandbox package** - Added `@agent-browser/sandbox` with shared, eve, and Vercel Sandbox helpers, example projects, and docs for running agent-browser in hosted sandbox environments (#1465)

### Improvements

- Updated **sandbox release flow** so the new package stays version-synced with the CLI release and publishes from the correct workspace path (#1465)
- Reflowed **documentation prose** across the README, docs site, examples, and skills so Markdown and MDX wrap naturally in editors and renderers (#1466)

### Contributors

- @ctate

## 0.28.0

### New Features

- **MCP server** - Added `agent-browser mcp`, a stdio Model Context Protocol server with typed tools, paginated discovery, protocol negotiation, and startup tool profiles. The default `core` profile keeps context small, while `--tools all` exposes full CLI parity and composed profiles such as `core,network,react` are supported (#1454)
- **Plugin system** - Added out-of-process plugin support over the `agent-browser.plugin.v1` stdio protocol, with `plugin add/list/show/run`, manifest discovery, npm and GitHub refs, credential providers, browser provider plugins, launch mutators, custom command capabilities, config and env registry support, and capability-scoped policy gates (#1452)

### Infrastructure

- Added **context footprint eval coverage** for CLI skills, MCP core, and MCP full-profile surfaces, plus MCP parity tests to keep tool behavior aligned with the CLI (#1454)

### Contributors

- @ctate

## 0.27.3

### Bug Fixes

- Fixed **Windows ARM64 installs** by falling back to the Windows x64 binary during postinstall, avoiding failed downloads for a native ARM64 artifact that is not published (#1269)

### Contributors

- @EternalRights

## 0.27.2

### Bug Fixes

- Fixed **click reliability** by scrolling off-viewport elements into view before resolving coordinates, handling JavaScript dialogs promptly, recovering mouse state after dialog-opening clicks, and detecting click interception by overlays before dispatching input (#1432, #1434)
- Fixed **frame-scoped selectors and waits** so CSS-selector actions and `wait` respect the selected iframe, including cross-process iframes, with translated click coordinates (#1432)
- Fixed **wait timeout handling** so the documented 25s default is used, `--timeout` is honored across wait variants, and long waits receive an appropriate client read budget (#1432)
- Fixed **agent-facing form commands** so `find label` matches `aria-label` and `aria-labelledby`, `select` errors when no option matches, and `type` parses `--clear` and `--delay` instead of typing them as text (#1432)

### Improvements

- Cut **warm CLI command latency** from about 150ms to about 1ms by removing the unconditional daemon settle sleep and retrying once when a stale daemon socket is discovered (#1432)
- Extended **daemon respawn and retry** handling to batch commands so batches recover from a daemon exit after the initial liveness check (#1432)

### Infrastructure

- Pinned **GNU Linux release artifacts** to glibc 2.28 with zigbuild, added a release guard for newer GLIBC symbols, and aligned Docker release helpers with the pinned target (#1417)

### Contributors

- @ctate
- @heshamkhaledd

## 0.27.1

### Improvements

- Improved **`vitals` command** output formatting for better readability (#1404)

### Documentation

- Surfaced agent-browser feature coverage in documentation (#1403)

## 0.27.0

### New Features

- **React introspection** - First-class React DevTools integration with new `react tree`, `react inspect <fiberId>`, `react renders start|stop`, and `react suspense` commands for full component-tree visibility, per-fiber props/hooks/state inspection, render profiling with mount/re-render counts and change details, and Suspense boundary classification with root-cause grouping and recommendations. React DevTools hook is vendored (MIT) and embedded in the binary with zero runtime dependencies (#1257)
- **Web Vitals** - New `vitals [url]` command that reports Core Web Vitals (LCP, CLS, TTFB, FCP, INP) plus React hydration phases for any page (#1257)
- **SPA navigation** - New `pushstate <url>` command for client-side SPA navigations without a full page load (#1257)
- **Init scripts and feature flags** - New `--init-script <path>` flag (repeatable; env `AGENT_BROWSER_INIT_SCRIPTS`) to register scripts before first navigation, and `--enable <feature>` flag (repeatable; env `AGENT_BROWSER_ENABLE`) for built-in init scripts such as `react-devtools` (#1257)
- **Network route resource type filter** - `network route` now accepts `--resource-type <csv>` to filter intercepted requests by CDP resource type (#1257)
- **cURL cookie import** - `cookies set --curl <file>` auto-detects JSON, cURL, and Cookie-header formats for bulk cookie import (#1257)
- **Dashboard proxy support** - The observability dashboard now works from proxied origins via a same-origin proxy, enabling deployment behind reverse proxies and path-based routing (#1111)

### Bug Fixes

- Fixed **`doctor` command** generating duplicate check ids when called multiple times in the same process (#1330)

### Infrastructure

- Switched npm publishing to **trusted publishing** via GitHub Actions OIDC, removing the need for manually managed npm tokens (#1273)

### Contributors

- @ctate
- @quuu
- @shaper
- @ThomasK33

## 0.26.0

### New Features

- **`doctor` command** - Added `agent-browser doctor` for one-shot diagnosis of an install. Checks environment, Chrome, running daemons, config files, security, providers, and network connectivity; auto-cleans stale daemon sidecar files on every run; and performs a live headless launch test. Supports `--offline` to skip network probes, `--quick` to skip the launch test, `--fix` for opt-in repairs (install missing Chrome, close version-mismatched daemons, prune expired state files), and `--json` for structured output (#1254)
- **Stable tab ids and labels** - Tabs now have stable string ids like `t1`, `t2`, `t3` that don't shift when other tabs close or popups appear. Tabs can be created with a memorable label via `tab new --label <name> [<url>]`, and labels are interchangeable with `t<N>` ids everywhere a tab ref is accepted (`tab <id|label>`, `tab close <id|label>`). Bare-integer input is rejected with a teaching error so agents can't mistake stable handles for positional indices (#892, #1249, #1250)
- **`core` skill** - Renamed the built-in `agent-browser` skill to `core` and replaced its ~40-line discovery stub with a ~420-line usage guide covering the core snapshot-ref-act loop, reading, interacting, waiting, common workflows, troubleshooting, and global flags. `agent-browser skills get core` now returns content agents can use directly; `--full` adds references and templates. Added a `hidden:` frontmatter flag so the original `agent-browser` stub stays reachable for `npx skills add` discovery without polluting `skills list` (#1253)
- **JSON Schema for config files** - Added `agent-browser.schema.json` describing every config option with types and descriptions, enabling IDE autocomplete and validation when referenced via `$schema` in `agent-browser.json` or `~/.agent-browser/config.json`. The schema is served from the docs site at `https://agent-browser.dev/schema.json` (#1242, #1248)

### Bug Fixes

- Fixed **`--state` / `AGENT_BROWSER_STATE`** not actually loading saved browser state (cookies and localStorage) at launch. The flag had been fully plumbed through parsing, env propagation, and validation since the native Rust rewrite, but the load step was never wired up. Storage state now loads after launch across all four paths: explicit launch, auto-connect, provider, and local Chrome (#1241)

### Documentation

- `--help` output now shows the **skills** section first so agents discover `skills get core` (the canonical usage guide) before the core command list (#1251)

### Contributors

- @ctate
- @DJRHails
- @michael-farah
- @tomdale

## 0.25.5

### Bug Fixes

- Fixed **`--auto-connect` CDP discovery** preferring HTTP endpoint discovery over the DevToolsActivePort websocket path, which could fail on some setups. The CLI now reads the websocket path from DevToolsActivePort first and only falls back to HTTP discovery (#1218)
- Fixed **recording context viewport** not inheriting the active viewport dimensions, causing recordings to use default resolution instead of the configured viewport (#1208)
- Fixed **`get box` and `get styles`** printing no data in text mode (#1231, #1233)
- Fixed **active page changing** when closing or removing earlier tabs. The previously focused page is now preserved correctly (#1220)

### Contributors

- @ctate
- @jin-2-kakaoent
- @officialasishkumar

## 0.25.4

### New Features

- **`skills` command** - Added `agent-browser skills` command for discovering and installing agent skills, with built-in evaluation support for testing skills against live browser sessions (#1225, #1227)

### Bug Fixes

- Fixed **custom viewport dimensions** not being used in streaming frame metadata and image resolution (#1033)
- Fixed **`--ignore-https-errors`** not being re-applied to recording contexts, causing TLS errors during screen recordings (#1178)
- Fixed **duplicate option numbering** in the auth skill documentation (#1161)

### Documentation

- The docs site header now **dynamically fetches** the GitHub star count (#1202)

### Contributors

- @ctate
- @jin-2-kakaoent
- @juniper929
- @Marshall-Sun

## 0.25.3

### Bug Fixes

- Fixed **hidden radio/checkbox inputs missing from snapshot refs** when a `<label>` wraps a `display:none` `<input type="radio">` or `<input type="checkbox">`. Chrome excludes these inputs from the accessibility tree entirely, making it impossible for AI agents to identify radio buttons and checkboxes via refs. Hidden inputs inside elements are now detected during cursor-interactive scanning and their parent nodes are promoted to the correct role with proper name and checked state (#1085)

### Documentation

- Added **clickable heading anchors** to the docs site, making it easy to link directly to any section (#1175)

### Contributors

- @ctate
- @jin-2-kakaoent
- @hyunjinee

## 0.25.2

### Bug Fixes

- Fixed **Chrome being killed after ~10s idle on Linux** caused by `PR_SET_PDEATHSIG` tracking the blocking thread that spawned Chrome rather than the daemon process. When Tokio reaped the idle thread, the kernel sent SIGKILL to Chrome even though the daemon was still alive. Orphan cleanup is handled by the existing process-group kill in `ChromeProcess::kill()` (#1157, #1173)

### Contributors

- @ctate

## 0.25.1

### Improvements

- **Embedded dashboard** - The observability dashboard is now bundled directly into the CLI binary using `rust-embed`, eliminating the need for `dashboard install`. The dashboard is available immediately after installing agent-browser (#1169)

### Contributors

- @ctate

## 0.25.0

### New Features

- **AI chat command** - Added `chat` command for AI-powered browser automation. Supports single-shot mode (`chat "open google.com"`) and an interactive REPL. The AI agent can execute any agent-browser command via tool calls. Requires `AI_GATEWAY_API_KEY`. Configure the model with `--model` or `AI_GATEWAY_MODEL` (#1160, #1163)
- **Dashboard AI chat** - The observability dashboard now includes a built-in AI chat interface for conversational browser control alongside live session views (#1160, #1163)
- **`snapshot --urls`** - New `-u`/`--urls` flag to include href URLs for link elements in snapshot output, giving agents direct access to link targets without additional queries (#1160)
- **Batch argument mode** - The `batch` command now accepts commands as inline arguments in addition to reading from stdin, simplifying single-invocation multi-command workflows (#1160)

### Bug Fixes

- Fixed **`getByRole`** matching wrong elements (e.g. `<link>` stylesheet elements instead of `<a>` anchors) by rewriting the implementation to use the CDP accessibility tree with ref-based element resolution instead of CSS selectors (#1145)
- Fixed **`upload` command** not supporting accessibility tree refs (`@eN`) for file upload element selection (#1156)
- Fixed **`AGENT_BROWSER_DEFAULT_TIMEOUT`** not being applied to `wait` commands. The environment variable now propagates to all wait variants (`wait`, `wait --url`, `wait --text`, `wait --load`, `wait --fn`, `wait --download`) (#1153)
- Fixed **dashboard download** error handling with improved retry logic for more reliable dashboard installation (#1154)

### Tests

- Fixed CI test failures on Windows and E2E (#1165)

### Contributors

- @ctate
- @jin-2-kakaoent
- @hyunjinee

## 0.24.1

### New Features

- **Chrome profile login state reuse** - `--profile <name>` now resolves Chrome profile names (e.g. `Default`, `Profile 1`) and copies the profile to a temp directory to reuse login state, cookies, and extensions without modifying the original. Added `profiles` command to list available Chrome profiles with `--json` support (#1131)

### Bug Fixes

- Fixed **`--ignore-https-errors`** not passing `--ignore-certificate-errors` as a Chrome launch flag, causing TLS errors like `ERR_SSL_PROTOCOL_ERROR` to be rejected at the network layer before CDP could intervene (#1132)
- Fixed **orphaned Chrome processes** on daemon exit by spawning Chrome in its own process group and killing the entire group on shutdown. On Linux, `PR_SET_PDEATHSIG` ensures Chrome is killed even if the daemon is OOM-killed (#1137)
- Fixed **CDP attach hang on Chrome 144+** when connecting to real browser sessions. Targets paused waiting for the debugger after attach are now resumed with `Runtime.runIfWaitingForDebugger` (#1133)
- Fixed **stale daemon after upgrade** silently reusing the old daemon process with broken CDP behavior. The daemon now writes a `.version` sidecar file and auto-restarts on version mismatch (#1134)
- Fixed **stale daemon/socket recovery** where `close --all` failed to clean up zombie daemons and stale files. Unreachable daemons are now force-killed and orphaned socket/pid files are removed (#1136)
- Fixed **idle timeout** not being respected because the sleep future was recreated on every select loop iteration, preventing the deadline from being reached (#1110)
- Fixed **browser not relaunching** when launch options change (e.g. adding extensions to `config.json`) between consecutive launch commands (#996)
- Fixed **`auto_launch()`** not honouring `AGENT_BROWSER_PROVIDER` for cloud providers, causing non-launch commands to fall back to local Chrome instead of connecting via the provider API (#1126)
- Fixed **HAR capture missing API requests** under heavy traffic by increasing the CDP broadcast buffer from 256 to 4096 events, reducing the drain interval from 500ms to 100ms, and enabling network tracking in cross-origin iframes (#1135)

### Tests

- Fixed **`e2e_relaunch_on_options_change`** launching headed Chrome on CI where no display is available. The test now stays headless and only changes extensions to trigger the relaunch (#996)
- Fixed **`e2e_auth_login`** flake by reducing the SPA render delay from 1200ms to 800ms, giving more headroom within the selector wait window on slower CI runners

### Contributors

- @ctate
- @desenmeng
- @jin-2-kakaoent
- @snese

## 0.24.0

### New Features

- **AWS Bedrock AgentCore provider** - Added AWS Bedrock AgentCore as a cloud browser provider. Connect with `--provider agentcore` or `AGENT_BROWSER_PROVIDER=agentcore`. Uses lightweight manual SigV4 signing for authentication with support for the full AWS credential provider chain (environment variables, AWS CLI, SSO, IAM roles). Configure with `AGENTCORE_REGION`, `AGENTCORE_PROFILE_ID`, and `AGENTCORE_BROWSER_ID` environment variables. Returns session ID and Live View URL in the launch response (#397)

### Documentation

- Added AgentCore provider page to docs site, README options table, SKILL.md, and dashboard provider icons (#1120)

### Contributors

- @ctate
- @pahud

## 0.23.4

### Bug Fixes

- Fixed **daemon hang on Linux** caused by a `waitpid(-1)` race condition in the SIGCHLD handler that stole exit statuses from Rust's `Child` handles, leaving the daemon in a broken state. Replaced the global signal handler with targeted crash detection via the existing drain interval (#1098)

## 0.23.3

### Bug Fixes

- Fixed **drag and drop** not working because `mouseMoved` events during the drag omitted the `buttons` bitmask, causing the browser to see `event.buttons === 0` and never fire `dragstart`/`dragover`/`drop` (#1087)

## 0.23.2

### Patch Changes

- 3c942e2: ### New Features

  - **Dashboard session creation** - Sessions can now be created directly from the dashboard UI. A new session dialog provides a unified selector grid for local engines (Chrome, Lightpanda) and cloud providers (Browserbase, Browserless, Browser Use, Kernel) with async creation, loading state, and error display (#1092)
  - **Dashboard provider icons** - The session sidebar now shows the provider or engine icon for each session, making it easy to identify which backend a session is using (#1092)

  ### Bug Fixes

  - Fixed **Browser Use** provider using an intermediate API call instead of connecting directly via WSS (`wss://connect.browser-use.com`), which caused connection failures (#1092)
  - Fixed **Browserbase** provider not sending an explicit JSON body and `Content-Type` header, causing session creation to fail (#1092)
  - Fixed **provider navigation** hanging because `wait_for_lifecycle` waited for page load events that remote providers may not emit. Navigation with `--provider` now automatically sets `waitUntil=none` (#1092)
  - Fixed **remote CDP connections** timing out by increasing the CDP connect timeout from 10s to 25s for cloud providers (#1092)
  - Fixed **zombie daemon processes** not being cleaned up when a provider connection fails during session creation from the dashboard (#1092)

## 0.23.1

### Patch Changes

- fbcab37: ### New Features

  - **Auto-dismissal for alert and beforeunload dialogs** - JavaScript `alert()` and `beforeunload` dialogs are now automatically accepted to prevent the agent from blocking indefinitely. `confirm` and `prompt` dialogs still require explicit `dialog accept/dismiss` commands. Disable with `--no-auto-dialog` flag or `AGENT_BROWSER_NO_AUTO_DIALOG` environment variable (#1075)
  - **Puppeteer browser cache fallback** - Chrome discovery now searches `~/.cache/puppeteer/chrome/` (or `PUPPETEER_CACHE_DIR`) for Chrome binaries, so users with an existing Puppeteer installation can use agent-browser without a separate install step (#1088)
  - **Console output improvements** - `console.log` of objects now shows the actual object preview (e.g. `{userId: "abc", count: 42}`) instead of `"Object"`. JSON output includes a raw `args` array for programmatic access (#1040)

  ### Bug Fixes

  - Fixed **same-document navigation** (e.g. SPA hash routing) hanging forever because `wait_for_lifecycle` waited for a `Page.loadEventFired` that never fires on same-document navigations (#1059)
  - Fixed **save_state** only capturing cookies and localStorage for the current origin, silently dropping cross-domain data (e.g. SSO/CAS auth cookies). Now uses `Network.getAllCookies` and collects localStorage from all visited origins (#1064)
  - Fixed **externally opened tabs** not appearing in `tab list` when using `--cdp` mode. Tabs opened by the user or another CDP client are now detected and tracked (#1042)
  - Fixed **dashboard server** not picking up installed files without a restart. `dashboard install` now takes effect immediately on a running server (#1066)
  - Fixed **Windows Chrome extraction** failing because zip path normalization used forward slashes while the extraction code expected backslashes (#1088)

## 0.23.0

### Minor Changes

- 0f0f300: ### New Features

  - **Observability dashboard** - Added a local web UI (`dashboard`) that shows live browser viewports, command activity feeds, console output, network requests, storage, and extensions for all sessions. Manage it with `dashboard start`, `dashboard stop`, and `dashboard install`. The dashboard runs as a standalone background process and all sessions stream to it automatically (#1034)
  - **Runtime stream management** - Added `stream enable`, `stream disable`, and `stream status` commands to control WebSocket streaming at runtime. Streaming is now always enabled by default; `AGENT_BROWSER_STREAM_PORT` overrides the port instead of toggling the feature (#951)
  - **Close all sessions** - Added `close --all` flag to close every active browser session at once

  ### Bug Fixes

  - Fixed **Lightpanda engine** compatibility (#1050)
  - Fixed **Windows daemon TCP bind** failing when Hyper-V reserves the port by falling back to an OS-assigned port and writing it to a `.port` file (#1041)
  - Fixed **Windows dashboard relay** using Unix socket instead of TCP (#1038)
  - Fixed **radio/checkbox elements** being dropped from compact snapshot tree because the `ref=` check required a leading `[` that those elements lack (#1008)

## 0.22.3

### Patch Changes

- eb64ca4: ### Bug Fixes

  - **Re-apply download behavior on recording context** - Fixed an issue where downloads were silently dropped in recording contexts because `Browser.setDownloadBehavior` set at launch only applied to the default context. The download behavior is now re-applied when a new recording context is created (#1019)
  - **Reap zombie Chrome process and fast-detect crash for auto-restart** - Added a non-blocking process-exit check before attempting CDP connection checks. This prevents a 3-second CDP timeout when Chrome has already crashed or exited, enabling faster detection and auto-restart of the browser (#1023)
  - **Route keyboard `type` through text input** - Fixed keyboard `type` subaction to correctly route through the text input handler, and added support for an `insertText` subaction using `Input.insertText` (#1014)
  - **Handle `--clear` flag in `console` command** - Fixed the `console` command to accept and process a `clear` parameter, allowing console event history to be cleared (#1015)

## 0.22.2

### Patch Changes

- a098197: ### New Features

  - **Dialog status command** - Added `dialog status` command to check whether a JavaScript dialog is currently open (#999)
  - **Dialog warning field** - Command responses now include a `warning` field when a JavaScript dialog is pending, indicating the dialog type and message (#999)

  ### Improvements

  - **Standard proxy environment variables** - The proxy setting now automatically falls back to standard environment variables (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and their lowercase variants), with `NO_PROXY`/`no_proxy` respected for bypass rules (#1000)
  - **Font packages for `--with-deps`** - Installing with `--with-deps` now includes CJK and emoji font packages on Linux (Debian, RPM, and yum-based distros) to prevent missing glyphs when rendering international content (#1002)

  ### Bug Fixes

  - Fixed `state show` always failing with "Missing 'path' parameter" due to a mismatched JSON field name (`filename` → `path`) (#994)
  - Fixed `console` command returning only `Done` due to a JSON field name mismatch in the response (#986)
  - Fixed browser-domain CDP events being dropped during downloads due to a `sessionId` mismatch (#998)
  - Fixed proxy authentication by handling credentials via the CDP `Fetch.authRequired` event rather than passing them inline (#1000)

## 0.22.1

### Patch Changes

- 3a3317b: ### Bug Fixes

  - Fixed **modifier key chords** (e.g. `Control+a`, `Shift+Enter`, `Control+Shift+a`) not being handled correctly when using `press`. Modifier keys (`Alt`, `Control`/`Ctrl`, `Meta`/`Cmd`, `Shift`) are now parsed and forwarded as CDP modifier bitmasks rather than treated as part of the key name (#980)
  - Fixed **query parameters being dropped** from `--cdp` HTTP URLs (e.g. `http://host:9222?mode=Hello`). Query strings are now preserved and forwarded to the remote CDP endpoint (#982)

## 0.22.0

### Minor Changes

- be30bc9: ### New Features

  - **Cross-origin iframe support** - Added support for snapshots and interactions within cross-origin iframes via `Target.setAutoAttach` (#949)
  - **Network request detail and filtering** - Added `network request <requestId>` command to view full request/response detail, and new filtering options for `network requests` including `--type` (e.g. `xhr,fetch`), `--method` (e.g. `POST`), and `--status` (e.g. `2xx`, `400-499`) (#935)

  ### Improvements

  - **Snapshot usability** - Reduced AI cognitive load by filtering semantic noise from snapshot output; cursor-interactive elements are now included by default, making the `-C` flag unnecessary (#968)
  - **Upgrade command** - Improved robustness of installation method detection in the upgrade command (#960)
  - **Target tracking** - Enhanced target tracking and page information handling for more reliable browser session management (#969)

  ### Bug Fixes

  - Fixed **viewport dimensions** being reported incorrectly in streaming status messages and screencast (#952)
  - Fixed **`find` command** flags such as `--exact` and `--name` leaking into fill values when used with fill actions (#955)
  - Fixed **state commands** incorrectly starting the daemon when no `session_name` is provided (#677, #964)
  - Fixed **auto-connect** triggering when the daemon is already running, preventing duplicate connections (#971)
  - Fixed **Enter key press** not working by adding a text field to `keyDown` events (#972)
  - Fixed **download command** to properly handle absolute paths and correctly click target elements (#970)

  ### Breaking Changes

  - The `-C` / `--cursor` flag for `snapshot` is deprecated; cursor-interactive elements are now included by default and the flag has no additional effect (#968)

  ### Documentation

  - Updated `README.md` with new `network requests` filtering options and `network request <requestId>` command usage
  - Removed references to the deprecated `-C` / `--cursor` snapshot flag from docs and command reference

## 0.21.4

### Patch Changes

- aed466b: ### Bug Fixes

  - **Auth login readiness** - `agent-browser auth login` now navigates with `load`, waits for usable login form selectors, and uses staged username detection (targeted email/username selectors first, then broad text-input fallback). This reduces SPA timing failures, avoids false matches on unrelated text fields, and prevents `networkidle` hangs on pages with continuous background requests.

## 0.21.3

### Patch Changes

- 6daad22: ### Bug Fixes

  - **WebSocket keepalive for remote browsers** - Added WebSocket Ping frames and TCP `SO_KEEPALIVE` to prevent CDP connections from being silently dropped by intermediate proxies (reverse proxies, load balancers, service meshes) during idle periods (#936)
  - **XPath selector support** - Fixed element resolution to correctly handle the `xpath=` selector prefix (#908)

  ### Performance

  - **Fast-path for identical snapshots** - Short-circuits the Myers diff algorithm when comparing a snapshot to itself, avoiding unnecessary computation in retry and loop workloads where repeated identical snapshots are common (#922)

  ### Documentation

  - Migrated page metadata from MDX files to `layout.tsx` (#904)
  - Added search functionality and color improvements to docs (#927)
  - Fixed desktop browser list in the iOS comparison table (#926)
  - Created a new `providers/` section with dedicated provider pages (#928)

## 0.21.2

### Patch Changes

- 757626f: ### Bug Fixes

  - **Deduplicate text content in snapshots** - Fixed an issue where duplicate text content appeared in page snapshots (#909)
  - **Native mouse drag state** - Fixed incorrect raw native mouse drag state not being properly tracked across `down`, `move`, and `up` events (#872)
  - **Chrome headless launch failures** - Fixed browser launch failures caused by the `--enable-unsafe-swiftshader` flag in Chrome headless mode (#915)
  - **Origin-scoped `--headers` persistence** - Restored correct persistence of origin-scoped headers set via `--headers` across navigation commands (#894)
  - **Relative URLs in WebSocket domain filter** - Fixed handling of relative URLs in the WebSocket domain filter script (#624)

## 0.21.1

### Patch Changes

- 1e7619d: ### New Features

  - **HAR 1.2 network capture** - Added commands to capture and export network traffic in HAR 1.2 format, including accurate request/response timing, headers, body sizes, and resource types sourced from Chrome DevTools Protocol events (#864)
  - **Built-in `upgrade` command** - Added `agent-browser upgrade` to self-update the CLI; automatically detects your installation method (npm, Homebrew, or Cargo) and runs the appropriate update command (#898)

  ### Documentation

  - Added `upgrade` command to the README command reference and installation guide
  - Added a dedicated **Updating** section to the README with usage instructions for `agent-browser upgrade`

## 0.21.0

### Minor Changes

- c6de80b: ### New Features

  - **`batch` command** -- Execute multiple commands from stdin in a single invocation. Accepts a JSON array of string arrays and returns results sequentially. Supports `--bail` to stop on first error and `--json` for structured output (#865)
  - **iframe support** -- CLI interactions and snapshots now traverse into iframe content, enabling automation of cross-frame pages (#869)
  - **`network har start/stop` command** -- Capture and export network traffic in HAR 1.2 format (#874)
  - **WebSocket fallback for CDP discovery** -- When HTTP-based CDP endpoint discovery fails, the CLI now falls back to a WebSocket connection automatically (#873)

  ### Improvements

  - **`--full`/`-f` refactored to command-level flag** -- Moved from a global flag to a per-command flag for clearer scoping (#877)
  - **Enhanced Chrome launch** -- Added `--user-data-dir` support and configurable launch timeout for more reliable browser startup (#852)

  ### Bug Fixes

  - Fixed `/json/list` fallback when `/json/version` endpoint is unavailable, improving compatibility with non-standard CDP implementations (#861)
  - Fixed daemon liveness detection for PID namespace isolation (e.g. `unshare`). Uses socket connectivity as the sole liveness check instead of `kill(pid, 0)`, which fails when the caller cannot see the daemon's PID (#879)
  - Fixed Ubuntu dependency install accidentally removing system packages (#884)

## 0.20.14

### Patch Changes

- c0d4cf6: ### New Features

  - **Idle timeout for daemon auto-shutdown** - Added `--idle-timeout` CLI flag (and `AGENT_BROWSER_IDLE_TIMEOUT_MS` environment variable) to automatically shut down the daemon after a period of inactivity. Accepts human-friendly formats such as `10s`, `3m`, `1h`, or raw milliseconds (#856)
  - **Cursor-interactive elements in snapshot tree** - Cursor-interactive elements are now embedded directly into the snapshot tree for richer context (#855)

  ### Bug Fixes

  - Fixed **remote host support** in CDP discovery, enabling connection to browsers running on non-local hosts (#854)
  - Fixed **CDP flag propagation** to the daemon process, ensuring reliable CDP reconnection across sessions (#857)
  - Fixed **Windows auto-connect profiling** to correctly handle browser connection on Windows (#835, #840)
  - Fixed **Windows transient error detection** by recognising Windows-specific socket error codes (`os error 10061` connection refused, `os error 10054` connection reset) during daemon reconnection attempts

## 0.20.13

### Patch Changes

- eda956b: ### Bug Fixes

  - **Network idle detection for cached pages** - Fixed an issue where `poll_network_idle` could return immediately when no network events were observed (e.g. pages served from cache). The idle timer is now only satisfied after a consistent **500 ms idle period** has elapsed, preventing false-positive idle detection. The core polling logic has also been extracted into a standalone `poll_network_idle` function to improve testability (#847)

## 0.20.12

### Patch Changes

- 5fa2396: ### Bug Fixes

  - Fixed **`snapshot -C`** and **`screenshot --annotate`** hanging when connected over WSS (WebSocket Secure) due to sequential CDP round-trips per interactive element (#842)

  ### Performance

  - **`snapshot -C` (cursor-interactive mode)** now batches CDP calls instead of issuing N×2 sequential round-trips per cursor-interactive element, preventing timeouts on high-latency WSS connections (#842)
  - **`screenshot --annotate`** now batches element queries, reducing completion time from potentially 20–40s (e.g. 50+ buttons over WSS) to within expected bounds (#842)

## 0.20.11

### Patch Changes

- 4b5fc78: ### Bug Fixes

  - **Material Design checkbox/radio parity** - Restored Playwright-parity behavior for `check`/`uncheck` actions on Material Design controls. These components hide the native `<input>` off-screen and use overlay elements that intercept coordinate-based clicks; the actions now detect this pattern and fall back to a JS `.click()` to correctly toggle state. Also improves `ischecked` to handle nested hidden inputs and ARIA-only checkboxes (#837)
  - **Punctuation handling in `type` command** - Fixed incorrect virtual key (VK) codes being used for punctuation characters (e.g. `.`, `@`) in the `type` action, which previously caused those characters to be dropped or mistyped (#836)

## 0.20.10

### Patch Changes

- a3d9662: ### Bug Fixes

  - **Restored WebSocket streaming** - Fixed broken WebSocket streaming in the native daemon by keeping the **StreamServer** instance alive so the broadcast channel remains open, and ensuring CDP session IDs and connection status are correctly propagated to stream clients (#826)
  - **Filtered internal Chrome targets** - Fixed auto-connect discovery incorrectly attempting to attach to Chrome-internal pages (e.g. `chrome://`, `chrome-extension://`, `devtools://` URLs), which could cause unexpected connection failures (#827)

## 0.20.9

### Patch Changes

- 51d9ab4: ### Bug Fixes

  - **Appium v3 iOS capabilities** - Added `appium:` vendor prefix to iOS capabilities (e.g., `appium:automationName`, `appium:deviceName`, `appium:platformVersion`) to comply with the Appium v3 WebDriver protocol requirements (#810)
  - **Snapshot `--selector` scoping** - Fixed `snapshot --selector` so that the output is properly scoped to the matched element's subtree rather than returning the full accessibility tree. The selector now resolves the target DOM node's backend IDs and filters the accessibility tree to only include nodes within that subtree (#825)

## 0.20.8

### Patch Changes

- daf7263: ### Bug Fixes

  - Fixed **video duration** being reported incorrectly when using real-time ffmpeg encoding for screen recording (#812)
  - Removed obsolete **`BrowserManager` TypeScript API** references that no longer reflect the current CLI-based usage model (#821)

  ### Documentation

  - Updated README to replace outdated **`BrowserManager` programmatic API** examples with the current CLI-based approach using `execSync` and `agent-browser` commands (#821)
  - Removed the **Programmatic API** section covering `BrowserManager` screencast and input injection methods, which are no longer part of the public API (#821)

## 0.20.7

### Patch Changes

- 25a1526: ### New Features

  - **Brave Browser support** - Added auto-discovery of Brave Browser for CDP connections on macOS, Linux, and Windows. The agent will now automatically detect and connect to Brave alongside Chrome, Chromium, and Canary installations (#817)

  ### Improvements

  - **Postinstall message** - The post-install message now detects existing Chrome installations on the system. If a compatible browser is found, it confirms the path and notes it will be used automatically instead of prompting an install. If no browser is detected, the warning is clearer and mentions that installation can be skipped when using `--cdp`, `--provider`, `--engine`, or `--executable-path` (#815)

## 0.20.6

### Patch Changes

- fa91c22: ### Bug Fixes

  - **Stale accessibility tree reference fallback** - Fixed an issue where interacting with an element whose **`backend_node_id`** had become stale (e.g. after the DOM was replaced) would fail with a `Could not compute box model` CDP error. Element resolution now re-queries the accessibility tree using role/name lookup to obtain a fresh node ID before retrying the operation (#806)

## 0.20.5

### Patch Changes

- fc091d2: ### Bug Fixes

  - **Daemon panic on broken stderr pipe** - Replaced all `eprintln!` calls with `writeln!(std::io::stderr(), ...)` wrapped in `let _ =` to silently discard write errors, preventing the daemon from panicking when the parent process drops the stderr pipe during Chrome launch (#802)

## 0.20.4

### Patch Changes

- e2ebde2: ### Bug Fixes

  - **Broadcast channel lag handling** - Fixed an issue where **broadcast channel lag** errors were incorrectly treated as stream closure, causing premature termination of event listeners in reload, response body, download, and navigation wait operations. Lagged messages are now skipped and the loop continues instead of breaking (#797)

  ### Improvements

  - Removed unused **pnpm setup** steps from the `global-install` CI job, simplifying the workflow configuration (#798)

## 0.20.3

### Patch Changes

- e365909: ### Bug Fixes

  - **Chrome launch retry** - Chrome will now retry launching up to 3 times with a 500ms delay between attempts, improving resilience against transient startup failures (#791)
  - **Remote CDP snapshot hang** - Resolved an issue where snapshots would hang indefinitely over remote CDP (WSS) connections by removing WebSocket message and frame size limits to accommodate large responses (e.g. `Accessibility.getFullAXTree`), accepting binary frames from remote proxies such as Browserless, and immediately clearing pending commands when the connection closes rather than waiting for the 30-second timeout (#792)

## 0.20.2

### Patch Changes

- 944fa01: ### New Features

  - **Linux musl (Alpine) builds** - Added pre-built binaries for **linux-musl** targeting both **x64** and **arm64** architectures, enabling native support for Alpine Linux and other musl-based distributions without requiring glibc (#784)

  ### Improvements

  - **Consecutive `--auto-connect` commands** - Added support for issuing multiple consecutive `--auto-connect` commands without requiring a full browser relaunch; external connections are now correctly identified and reused (#786)
  - **External browser disconnect behavior** - When using `--auto-connect` or `--cdp`, closing the agent session now disconnects cleanly without shutting down the user's browser process

  ### Bug Fixes

  - **Restored `refs` dict in `--json` snapshot output** - The `refs` map containing role and name metadata for referenced elements is now correctly included in JSON snapshot responses (#787)
  - Fixed e2e test assertions for `diff_snapshot` and `domain_filter` to correctly reflect expected behavior (#783)
  - Fixed Chrome temp-dir cleanup test failing on Windows (#766)

## 0.20.1

### Patch Changes

- bd05917: ### Bug Fixes

  - Fixed **AX tree deserialization** to accept integer `nodeId` and `childIds` values for compatibility with Lightpanda, which sends numeric IDs where Chrome sends strings (#775)
  - Fixed **misleading SIGPIPE comment** to accurately describe the default Rust SIGPIPE behavior and why it is reset to `SIG_DFL` (#776)
  - Fixed **WebM recording output** to use the VP9 codec (`libvpx-vp9`) instead of H.264, producing valid WebM files; also adds a padding filter to ensure even frame dimensions (#779)

## 0.20.0

### Minor Changes

- 235fa88: ### Full Native Rust

  - **100% native Rust** -- Removed the entire Node.js/Playwright daemon. The Rust native daemon is now the only implementation. No Node.js runtime or Playwright dependency required. (#754)
  - **99x smaller install** -- Install size reduced from 710 MB to 7 MB by eliminating the Node.js dependency tree.
  - **18x less memory** -- Daemon memory usage reduced from 143 MB to 8 MB.
  - **1.6x faster cold start** -- Cold start time reduced from 1002ms to 617ms.
  - **Benchmarks** -- Added benchmark suite comparing native vs Node.js daemon performance.
  - **Chromium installer hardened** -- Fixed zip path traversal vulnerability in Chrome for Testing installer.

  ### Bug Fixes

  - Fixed `--headed false` flag not being respected in CLI (#757)
  - Fixed "not found" error pattern in `to_ai_friendly_error` incorrectly catching non-element errors (#759)
  - Fixed storage local key lookup parsing and text output (#761)
  - Fixed Lightpanda engine launch with release binaries (#760)
  - Hardened Lightpanda startup timeouts (#762)

## 0.19.0

### Minor Changes

- 56bb92b: ### New Features

  - **Browserless.io provider** -- Added browserless.io as a browser provider, supported in both Node.js and native daemon paths. Connect to remote Browserless instances with `--provider browserless` or `AGENT_BROWSER_PROVIDER=browserless`. Configurable via `BROWSERLESS_API_KEY`, `BROWSERLESS_API_URL`, and `BROWSERLESS_BROWSER_TYPE` environment variables. (#502, #746)
  - **`clipboard` command** -- Read from and write to the browser clipboard. Supports `read`, `write <text>`, `copy` (simulates Ctrl+C), and `paste` (simulates Ctrl+V) operations. (#749)
  - **Screenshot output configuration** -- New global flags `--screenshot-dir`, `--screenshot-quality`, `--screenshot-format` and corresponding `AGENT_BROWSER_SCREENSHOT_DIR`, `AGENT_BROWSER_SCREENSHOT_QUALITY`, `AGENT_BROWSER_SCREENSHOT_FORMAT` environment variables for persistent screenshot settings. (#749)

  ### Bug Fixes

  - Fixed `wait --text` not working in native daemon path (#749)
  - Fixed `BrowserManager.navigate()` and package entry point (#748)
  - Fixed extensions not being loaded from `config.json` (#750)
  - Fixed scroll on page load (#747)
  - Fixed HTML retrieval by using `browser.getLocator()` for selector operations (#745)

## 0.18.0

### Minor Changes

- 942b8cd: ### New Features

  - **`inspect` command** - Opens Chrome DevTools for the active page by launching a local proxy server that forwards the DevTools frontend to the browser's CDP WebSocket. Commands continue to work while DevTools is open. Implemented in both Node.js and native paths. (#736)
  - **`get cdp-url` subcommand** - Retrieve the Chrome DevTools Protocol WebSocket URL for the active page, useful for external debugging tools. (#736)
  - **Native screenshot annotate** - The `--annotate` flag for screenshots now works in the native Rust daemon, bringing parity with the Node.js path. (#706)

  ### Improvements

  - **KERNEL_API_KEY now optional** - External credential injection no longer requires `KERNEL_API_KEY` to be set, making it easier to use Kernel with pre-configured environments. (#687)
  - **Browserbase simplified** - Removed the `BROWSERBASE_PROJECT_ID` requirement, reducing setup friction for Browserbase users. (#625)

  ### Bug Fixes

  - Fixed Browserbase API using incorrect endpoint to release sessions (#707)
  - Fixed CDP connect paths using hardcoded 10s timeout instead of `getDefaultTimeout()` (#704)
  - Fixed lone Unicode surrogates causing errors by sanitizing with `toWellFormed()` (#720)
  - Fixed CDP connection failure on IPv6-first systems (#717)
  - Fixed recordings not inheriting the current viewport settings (#718)

## 0.17.1

### Patch Changes

- 94cd888: Added support for device scale factor (retina display) in the viewport command via an optional scale parameter. Also added webview target type support for better Electron application compatibility, and the pages list now includes target type information.

## 0.17.0

### Minor Changes

- 94521e7: ### New Features

  - **Lightpanda browser engine support** - Added `--engine <name>` flag to select the browser engine (`chrome` by default, or `lightpanda`), implying `--native` mode. Configurable via `AGENT_BROWSER_ENGINE` environment variable (#646)
  - **Dialog dismiss command** - Added support for `dismiss` subcommand in dialog command parsing (#605)

  ### Improvements

  - **Daemon startup error reporting** - Daemon startup errors are now surfaced directly instead of showing an opaque timeout message (#614)
  - **CDP port discovery** - Replaced broken hand-rolled HTTP client with `reqwest` for more reliable CDP port discovery (#619)
  - **Chrome extensions** - Extensions now load correctly by forcing headed mode when extensions are present (#652)
  - **Google Translate bar suppression** - Suppressed the Google Translate bar in native headless mode to avoid interference (#649)
  - **Auth cookie persistence** - Auth cookies are now persisted on browser close in native mode (#650)

  ### Bug Fixes

  - Fixed native auth login failing due to incompatible encryption format (#648)

  ### Documentation

  - Improved snapshot usage guidance and added reproducibility check (#630)
  - Added `--engine` flag to the README options table

  ### Performance

  - Added benchmarks to the CLI codebase (#637)

## 0.16.3

### Patch Changes

- 7d2c895: Fixed an issue where the --native flag was being passed to child processes even when not explicitly specified on the command line. The flag is now only forwarded when the user explicitly provides it, consistent with how other CLI flags like --allow-file-access and --download-path are handled.

## 0.16.2

### Patch Changes

- 01ac557: Added AGENT_BROWSER_HEADED environment variable support for running the browser in headed mode, and improved temporary profile cleanup when launching Chrome directly. Also includes documentation clarification that browser extensions work in both headed and headless modes.

## 0.16.1

### Patch Changes

- c4180c8: Improved Chrome launch reliability by automatically detecting containerized environments (Docker, Podman, Kubernetes) and enabling --no-sandbox when needed. Added support for discovering Playwright-installed Chromium browsers and enhanced error messages with helpful diagnostics when Chrome fails to launch.

## 0.16.0

### Minor Changes

- 05018b3: Added experimental native Rust daemon (`--native` flag, `AGENT_BROWSER_NATIVE=1` env, or `"native": true` in config). The native daemon communicates with Chrome directly via CDP, eliminating Node.js and Playwright dependencies. Supports 150+ commands with full parity to the default Node.js daemon. Includes WebDriver backend for Safari/iOS, CDP protocol codegen, request tracking, frame context management, and comprehensive e2e and parity tests.

## 0.15.3

### Patch Changes

- 62241b5: Fixed Windows compatibility issues including proper handling of extended-length path prefixes from canonicalize(), prevention of MSYS/Git Bash path translation that could mangle arguments, and improved daemon startup reliability. Also added ARM64 Windows support in postinstall shims and expanded CI testing with a full daemon lifecycle test on Windows.

## 0.15.2

### Patch Changes

- 6aea316: Documentation site improvements and internal tooling updates including enhanced code blocks, mobile navigation, and docs chat components. CLI connection and output handling refinements. Skill creator reference documentation and scripts have been reorganized.

## 0.15.1

### Patch Changes

- 7bd8ce9: Added support for chrome:// and chrome-extension:// URLs in navigation and recording commands. These special browser URLs are now preserved as-is instead of having https:// incorrectly prepended.

## 0.15.0

### Minor Changes

- 2e38882: - Added security hardening: authentication vault, content boundary markers, domain allowlist, action policy, action confirmation, and output length limits.
  - Added `--download-path` flag (and `AGENT_BROWSER_DOWNLOAD_PATH` env / `downloadPath` config key) to set a default download directory.
  - Added `--selector` flag to `scroll` command for scrolling within specific container elements.

## 0.14.0

### Minor Changes

- b7665e5: - Added `keyboard` command for raw keyboard input -- type with real keystrokes, insert text, and press shortcuts at the currently focused element without needing a selector.
  - Added `--color-scheme` flag and `AGENT_BROWSER_COLOR_SCHEME` env var for persistent dark/light mode preference across browser sessions.
  - Fixed IPC EAGAIN errors (os error 35/11) by adding backpressure-aware socket writes, command serialization, and lowering the default Playwright timeout to 25s (configurable via `AGENT_BROWSER_DEFAULT_TIMEOUT`).
  - Fixed remote debugging (CDP) reconnection.
  - Fixed state load failing when no browser is running.
  - Fixed `--annotate` flag warning appearing when not explicitly passed via CLI.

## 0.13.0

### Minor Changes

- ebd8717: Added new diff commands for comparing snapshots, screenshots, and URLs between page states. You can now run visual pixel diffs against baseline images, compare accessibility tree snapshots with customizable depth and selectors, and diff two URLs side-by-side with optional screenshot comparison.

## 0.12.0

### Minor Changes

- 69ffad0: Add annotated screenshots with the new --annotate flag, which overlays numbered labels on interactive elements and prints a legend mapping each label to its element ref. This enables multimodal AI models to reason about visual layout while using the same @eN refs for subsequent interactions. The flag can also be set via the AGENT_BROWSER_ANNOTATE environment variable.

## 0.11.1

### Patch Changes

- c6fc7df: Added documentation for command chaining with && across README, CLI help output, docs, and skill files, explaining how to efficiently chain multiple agent-browser commands in a single shell invocation since the browser persists via a background daemon.

## 0.11.0

### Minor Changes

- 5dc40b4: Added configuration file support with automatic loading from user and project directories, new profiler commands for Chrome DevTools profiling, computed styles getter, browser extension loading, storage state management, and iOS device emulation. Expanded click command with new-tab option, improved find command with additional actions and filtering options, and enhanced CDP connection to accept WebSocket URLs. Documentation has been significantly expanded with new sections for configuration, profiling, and proxy support.

## 0.10.0

### Minor Changes

- 1112a16: Added session persistence with automatic save/restore of cookies and localStorage across browser restarts using --session-name flag, with optional AES-256-GCM encryption for saved state data. New state management commands allow listing, showing, renaming, clearing, and cleaning up old session files. Also added --new-tab option for click commands to open links in new tabs.

## 0.9.4

### Patch Changes

- 323b6cd: Fix all Clippy lint warnings in the Rust CLI: remove redundant import, use `.first()` instead of `.get(0)`, use `.copied()` instead of `.map(|s| *s)`, use `.contains()` instead of `.iter().any()`, use `then_some` instead of lazy `then`, and simplify redundant match guards.

## 0.9.3

### Patch Changes

- d03e238: Added support for custom executable path in CLI browser launch options. Documentation site received UI improvements including a new chat component with sheet-based interface and updated dependencies.

## 0.9.2

### Patch Changes

- 76d23db: Documentation site migrated to MDX for improved content authoring, added AI-powered docs chat feature, and updated README with Homebrew installation instructions for macOS users.

## 0.9.1

### Patch Changes

- ae34945: Added --allow-file-access flag to enable opening and interacting with local file:// URLs (PDFs, HTML files) by passing Chromium flags that allow JavaScript access to local files. Added -C/--cursor flag for snapshots to include cursor-interactive elements like divs with onclick handlers or cursor:pointer styles, which is useful for modern web apps using custom clickable elements.

## 0.9.0

### Minor Changes

- 9d021bd: Add iOS Simulator and real device support for mobile Safari testing via Appium. New CLI commands include `device list` to show available simulators, `tap` and `swipe` for touch interactions, and the `--device` flag to specify which iOS device to use. Configure with `-p ios` provider flag or `AGENT_BROWSER_PROVIDER=ios` environment variable.

## 0.8.10

### Patch Changes

- 17dba8f: Add --stdin flag for eval command to read JavaScript from stdin, enabling heredoc usage for multiline scripts
- daeede4: Add --stdin flag for the eval command to read JavaScript from stdin, enabling heredoc usage for multiline scripts. Also fix binary permission issues on macOS/Linux when postinstall scripts don't run (e.g., with bun).

## 0.8.9

### Patch Changes

- 0dc36f2: Add --stdin flag for eval command to read JavaScript from stdin, enabling heredoc usage for multiline scripts

## 0.8.8

### Patch Changes

- 2771588: Added base64 encoding support for the eval command with -b/--base64 flag to avoid shell escaping issues when executing JavaScript. Updated documentation with AI agent setup instructions and reorganized the docs structure by consolidating agent mode content into the installation page.

## 0.8.7

### Patch Changes

- d24f753: Fixed browser launch options not being passed correctly when using persistent profiles, ensuring args, userAgent, proxy, and ignoreHTTPSErrors settings now work properly. Added pre-flight checks for socket path length limits and directory write permissions to provide clearer error messages when daemon startup fails. Improved error handling to properly exit with failure status when browser launch fails.

## 0.8.6

### Patch Changes

- d75350a: Improved daemon connection reliability by adding automatic retry logic for transient errors like connection resets, broken pipes, and temporary resource unavailability. The CLI now cleans up stale socket and PID files before starting a new daemon, and includes better detection of daemon responsiveness to handle race conditions during shutdown.

## 0.8.5

### Patch Changes

- cb2f8c3: Fixed version synchronization to automatically update Cargo.lock alongside Cargo.toml during releases, and made the CLI binary executable. This ensures the Rust CLI version stays in sync with the npm package version.

## 0.8.4

### Patch Changes

- 759302e: Fixed "Daemon not found" error when running through AI agents (e.g., Claude Code) by resolving symlinks in the executable path. Previously, npm global bin symlinks weren't being resolved correctly, causing intermittent daemon discovery failures.

## 0.8.3

### Patch Changes

- 4116a8a: Replaced shell-based CLI wrappers with a cross-platform Node.js wrapper to enable npx support on Windows. Added postinstall logic to patch npm's bin entry on global installs, allowing the native binary to be invoked directly with zero overhead. Added CI tests to verify global installation works correctly across all platforms.

## 0.8.2

### Patch Changes

- 7e6336f: Fixed the Windows CMD wrapper to use the native binary directly instead of routing through Node.js, improving startup performance and reliability. Added retry logic to the CI install command to handle transient failures during browser installation.

## 0.8.1

### Patch Changes

- 8eec634: Improved release workflow to validate binary file sizes and ensure binaries are executable after npm install. Updated documentation site with a new mobile navigation system and added v0.8.0 changelog entries. Reformatted CHANGELOG.md for better readability.

## v0.8.0

### New Features

- **Kernel cloud browser provider** - Connect to Kernel (https://kernel.sh) for remote browser infrastructure via `-p kernel` flag or `AGENT_BROWSER_PROVIDER=kernel`. Supports stealth mode, persistent profiles, and automatic profile find-or-create.
- **Ignore HTTPS certificate errors** - New `--ignore-https-errors` flag for working with self-signed certificates and development environments
- **Enhanced cookie management** - Extended `cookies set` command with `--url`, `--domain`, `--path`, `--httpOnly`, `--secure`, `--sameSite`, and `--expires` flags for setting cookies before page load

### Bug Fixes

- Fixed tab list command not recognizing new pages opened via clicks or `target="_blank"` links (#275)
- Fixed `check` command hanging indefinitely (#272)
- Fixed `set device` not applying deviceScaleFactor - HiDPI screenshots now work correctly (#270)
- Fixed state load and profile persistence not working in v0.7.6 (#268)
- Screenshots now save to temp directory when no path is provided (#247)

### Security

- Daemon and stream server now reject cross-origin connections (#274)

## 0.7.6

### Patch Changes

- a4d0c26: Allow null values for the screenshot selector field. Previously, passing a null selector would fail validation, but now it is properly handled as an optional value.

## 0.7.5

### Patch Changes

- 8c2a6ec: Fix GitHub release workflow to handle existing releases. If a release already exists, binaries are uploaded to it instead of failing.

## 0.7.4

### Patch Changes

- 957b5e5: Fix binary permissions on install. npm doesn't preserve execute bits, so postinstall now ensures the native binary is executable.

## 0.7.3

### Patch Changes

- 161d8f5: Fix native binary distribution in npm package. Native binaries for all platforms (Linux x64/arm64, macOS x64/arm64, Windows x64) are now correctly included when publishing.

## 0.7.2

### Patch Changes

- 6afede2: Fix native binary distribution in npm package

  Native binaries for all platforms (Linux x64/arm64, macOS x64/arm64, Windows x64) are now included in the npm package. Previously, the release workflow published to npm before building binaries, causing "No binary found" errors on installation.

## 0.7.1

### Patch Changes

- Fix native binary distribution in npm package. Native binaries for all platforms (Linux x64/arm64, macOS x64/arm64, Windows x64) are now included in the npm package. Previously, the release workflow published to npm before building binaries, causing "No binary found" errors on installation.

## 0.7.0

### Minor Changes

- 316e649: ## New Features

  - **Cloud browser providers** - Connect to Browserbase or Browser Use for remote browser infrastructure via `-p` flag or `AGENT_BROWSER_PROVIDER` env var
  - **Persistent browser profiles** - Store cookies, localStorage, and login sessions across browser restarts with `--profile`
  - **Remote CDP WebSocket URLs** - Connect to remote browser services via WebSocket URL (e.g., `--cdp "wss://..."`)
  - **Download commands** - New `download` command and `wait --download` for file downloads with ref support
  - **Browser launch configuration** - New `--args`, `--user-agent`, and `--proxy-bypass` flags for fine-grained browser control
  - **Enhanced skills** - Hierarchical structure with references and templates for Claude Code

  ## Bug Fixes

  - Screenshot command now supports refs and has improved error messages
  - WebSocket URLs work in `connect` command
  - Fixed socket file location (uses `~/.agent-browser` instead of TMPDIR)
  - Windows binary path fix (.exe extension)
  - State load and path-based actions now show correct output messages

  ## Documentation

  - Added Claude Code marketplace plugin installation instructions
  - Updated skill documentation with references and templates
  - Improved error documentation
