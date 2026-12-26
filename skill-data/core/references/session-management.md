# Session Management

Multiple isolated browser sessions with state persistence and concurrent browsing.

**Related**: [authentication.md](authentication.md) for login patterns, [SKILL.md](../SKILL.md) for quick start.

## Contents

- [Named Sessions](#named-sessions)
- [Session Isolation Properties](#session-isolation-properties)
- [Attaching to a Running Firefox](#attaching-to-a-running-firefox)
- [Tab Pinning in a Shared Browser](#tab-pinning-in-a-shared-browser)
- [Limiting Concurrent Sessions](#limiting-concurrent-sessions)
- [Command Deadlines](#command-deadlines)
- [Changing settings on a running session](#changing-settings-on-a-running-session)
- [Session State Persistence](#session-state-persistence)
- [Common Patterns](#common-patterns)
- [Default Session](#default-session)
- [Session Cleanup](#session-cleanup)
- [Best Practices](#best-practices)

## Named Sessions

Use `--session` to isolate browser contexts. Agent skills should derive one stable id and reuse it on every command:

```bash
SESSION="$(agent-browser session id --scope worktree --prefix my-skill)"
agent-browser --session "$SESSION" --restore open https://app.example.com/login
```

`--scope worktree` uses the Git worktree root when available, then the Git root, then the canonical current directory. This is the recommended default for agents because worktrees are commonly used for parallel agent runs.

Session names accept Unicode letters and numbers, hyphens, and underscores only. For example, `café-東京_7` is valid, while `my session` is rejected because it contains a space.

```bash
# Session 1: Authentication flow
agent-browser --session auth open https://app.example.com/login

# Session 2: Public browsing (separate cookies, storage)
agent-browser --session public open https://example.com

# Commands are isolated by session
agent-browser --session auth fill @e1 "user@example.com"
agent-browser --session public get text body
```

## Session Isolation Properties

Each session has independent:
- Cookies
- LocalStorage / SessionStorage
- IndexedDB
- Cache
- Browsing history
- Open tabs

## Attaching to a Running Firefox

Firefox attaches over WebDriver BiDi with `connect <port|url>` or `--cdp <port|url>`, for example `agent-browser connect 9222`. Start Firefox 150 or newer with `--remote-debugging-port 9222`. No Firefox preferences or extra debugger server are needed. agent-browser probes the endpoint on the wire: a port or `http://` URL is tried as CDP and then as a WebDriver server, and a `ws://` or `wss://` URL is probed as CDP or BiDi.

The attached browser is externally owned, so `close` ends the BiDi session and leaves Firefox running. Only one client can hold a Firefox BiDi session at a time, so close the other client before attaching; a client that exits without ending its session keeps it until Firefox restarts. `--user-agent` and `--download-path` apply to the attached browser in place. Attaching leaves the size of your tabs alone. `close` resets the download folder and every override the session set (viewport, user agent, locale, timezone, geolocation, and offline mode), so Firefox keeps its own settings, and media emulation ends when the session closes. Overrides reach the tabs that show web pages, while Firefox's own pages such as `about:home` cannot be changed and are skipped. `download` is refused on an attached Firefox; `wait --download` reports the path Firefox saved to. The BiDi connection is unencrypted, so for a remote Firefox forward its port through an encrypted tunnel such as `ssh -L`, then connect to `127.0.0.1`.

## Tab Pinning in a Shared Browser

Full isolation applies when each session launches its own browser. When sessions instead share one Chrome over `--cdp <port>`, cookies and storage are shared, and only the tab selection separates the sessions. Add `--pin-tab` so each session sticks to its own tab. The strict binding described here is CDP-based; `--pin-tab` also works on owned Firefox BiDi and owned local Safari/Ladybird/iOS launches, but attached BiDi and WebDriver sessions reject it:

```bash
agent-browser --session agent1 --cdp 9222 --pin-tab open https://site-a.com
agent-browser --session agent2 --cdp 9222 --pin-tab open https://site-b.com
```

Every session remembers which tab it is bound to (by CDP target id, persisted in the session's state directory), so a restarted daemon reattaches to the session's own tab instead of adopting the most recently active one. `--pin-tab` (env `AGENT_BROWSER_PIN_TAB=1`) additionally makes the binding strict:

- Attaching with no binding opens a fresh tab instead of adopting an existing one
- If the bound tab is closed, commands fail with a `tab_gone` error instead of silently acting on another tab. JSON output includes `"code": "tab_gone"`, `data.targetId`, and optional `data.lastUrl`
- Recovery commands still work in that state: run `tab new <url>` to bind a fresh tab, or `tab list` and switch to an existing one
- Tabs opened by other sessions or the user never steal the pinned session's active tab
- Another session cannot take a pinned tab with `tab <ref>` while the pinning session is running; the switch fails with `tab_locked` naming the owner

The flag is sticky per session: pass it once at session creation and later commands keep the strict semantics. Daemon restarts keep the pin; an explicit `close` releases it so other sessions can take the tab, and the next `--pin-tab` command pins again. Pass `--no-pin-tab` to explicitly turn the pin off again. Use each tab's `targetId` from `tab list --json` when one session needs to reference another session's tab; target ids stay stable across daemon restarts.

The structured `lastUrl` is limited to sanitized HTTP(S) URLs and `about:blank`. Credentials, query strings, and fragments are removed from HTTP(S) URLs. Opaque URLs such as `data:` are omitted. In batch JSON, the recovery object appears under `result` instead of `data`.

When re-running a shared-tab script such as the repro from #1530, add `--pin-tab` to the first command for every session. Without it, `open` intentionally preserves the legacy behavior and navigates the shared active tab, so the original script still collides. The same rule applies when sessions attach with `--auto-connect` instead of `--cdp`.

## Changing settings on a running session

Each command carries the settings you set for it (flag, environment variable, or config). The daemon compares them with the running session. A setting you omit keeps its running value, and a setting equal to the running one does nothing, so repeating `--profile ./work` on every command never relaunches the browser. Timeouts, `--action-policy`, `--confirm-actions`, `--no-auto-dialog`, and pin settings apply in place. The restore key, save policy and checks apply together, once the command has passed the policy gates and any confirmation, on every command including `close`. A denied or unconfirmed command changes none of them. A `--restore-save` without a restore key applies to the running key, so `close --restore-save never` skips the save. A changed restore key saves the running browser under the key it ran with and closes it; a command that launches then starts it under the new key, and one that never launches, such as `close` or `read`, leaves it closed and its stderr line ends in `closed browser`. `--allowed-domains` set while no browser is running is installed at once, and its line ends in `launched browser` when the command launches one. A relaunched browser that agent-browser launches itself gets runtime settings (`set viewport`, `set device` with touch, user agent, media, timezone, locale, geolocation, headers, offline, init scripts) applied again; a launch setting changed in the same relaunch replaces only its own runtime value, `--window-size`, `--start-maximized` or `--start-fullscreen` added or changed by the relaunch drop the remembered viewport, and `close`, `--cdp`, `--auto-connect` and provider sessions start without them. Launch settings (`--profile`, `--args`, `--headed`, `--proxy`, `--state`, `--allowed-domains`, and similar) relaunch the browser without restarting the daemon. Each change that takes effect prints one line on stderr, for example `⚠ profile: ./a → ./b (--profile), relaunched browser`. Every change appears in `lifecycle.settings.changes` with `--json`, as `applied: true` or `applied: false` (a launch setting changed while no browser is running waits for the next launch). Commands that never launch, such as `read`, apply live settings and the restore unit but not launch settings. `get cdp-url` sends live settings only, without launch settings or the restore unit, and `session info` sends no settings, so both leave the restore key, save policy and checks as they are. Settings that only describe a browser agent-browser launches itself (`--profile`, `--args`, `--executable-path`, `--extension`, `--proxy`, `--state`) are ignored for `--cdp`, `--auto-connect` and provider sessions and show as `effect: "ignored"`, except a restore key and `--state`, which are refused for `--cdp` and `--auto-connect` because saved state loaded into an attached browser replaces its login, and `state load`, which is refused in any session attached to a browser agent-browser did not launch; `--user-agent` is the exception on an attached Firefox, where it applies in place and resets on `close`. Inherited `--state`, `--profile`, `--extension`, `--proxy` (and credentials), `--executable-path` and `--args` values are dropped when the session switches to an external browser, an empty `--provider` resets a provider session to a local launch, and `--no-auto-connect` resets an `--auto-connect` session. Secrets are redacted: passwords and CDP headers are hidden, and CDP URLs lose their credentials and query string. A launch setting is kept only after the launch succeeds, except `--allowed-domains`, which stays installed. A command denied by policy or waiting for confirmation changes no launch setting. Setting `--state` replaces an inherited `--profile` or `--extension`, and the reverse. The first command of a session still seeds from the environment the daemon was spawned with, except the connection target, which is kept only after an attach succeeds. `--state <path>` loads the file at launch only; pass `--relaunch` to relaunch the browser and load it again.

A connection target from the environment or config (`AGENT_BROWSER_CDP`, `AGENT_BROWSER_PROVIDER`, `AGENT_BROWSER_AUTO_CONNECT`, or config `cdp`, `provider`, `autoConnect`) is a session default. It applies only to a session that has no target yet, so it never replaces a browser the session is attached to, for example one attached with `connect <port|url>`. The same target on the command line (`--cdp`, `--provider`, `--auto-connect`) is explicit and replaces the session target. `--no-auto-connect` and an empty `--provider` reset the session to a local launch; a default target from the environment or config then applies to it. When the environment or config names more than one target, the first of cdp, auto-connect, provider applies. `--cdp-headers` values are credentials of an endpoint, not a target, and go only to the endpoint they were given for. Headers from `AGENT_BROWSER_CDP_HEADERS` or config belong to the endpoint the environment or config names (`AGENT_BROWSER_CDP`, `cdp`): they go with that endpoint when it applies or is the session's, and never to a different one named by `--cdp` or `connect <port|url>`; with no endpoint named there, they go with whichever the command names. Headers on the command line go with the endpoint the same command names, and alone they update the headers of the endpoint the session is attached to. If the endpoint a command names is skipped because the session stays attached to another, its headers are dropped, never sent to the attached endpoint. A changed value reconnects the same endpoint.

Security settings (`--allowed-domains`, `--action-policy`, `--confirm-actions`) are stored in an owner-only `<session>.settings` file in the socket directory before they take effect, so they survive a daemon restart (idle expiry, crash, kill, upgrade). The file wins over the environment when the daemon starts, a new value replaces it, an empty `--allowed-domains` is an error (`--relaunch` keeps the filter; only `close` removes it), and a successful `close` (or `close --all`, which also closes sessions whose daemon is gone, under their stored policy) removes the file. A relative `--action-policy` path is stored absolute. A denied or confirmation-pending `close`, and CLI-triggered daemon restarts, keep the file. A file that cannot be read or parsed, or is readable by other users on Unix, stops the daemon from starting and names the file; `agent-browser --session <name> close` clears it.

## Session State Persistence

### Automatic Restore

```bash
# Bare --restore uses the current --session as the persistence key
SESSION="$(agent-browser session id --scope worktree --prefix next-dev-loop)"
agent-browser --session "$SESSION" --restore open https://app.example.com/dashboard
```

When `--restore` or another restore key is configured, state is loaded before navigation and saved on close, daemon shutdown, idle timeout, and compatible relaunch. It is also saved periodically while the browser is open (after commands settle, at most once per `AGENT_BROWSER_AUTOSAVE_INTERVAL_MS`, default 30000; set to `0` to save only on close), so a browser window the user closes by hand still leaves a recent save behind. A session ID by itself only isolates the daemon and does not enable persistence; without a restore key, shutdown discards transient browser state and open tabs. Idle sessions with configured persistence keep saving on the same interval, capturing changes the page makes on its own such as token refreshes. The daemon exits after one hour without commands or dashboard input by default; `--idle-timeout <time>` or `AGENT_BROWSER_IDLE_TIMEOUT_MS` tunes this, and `0` disables it. Values too large to convert to milliseconds produce a warning and are ignored. Headed, Safari/iOS WebDriver, and user-attached browsers are exempt from the default timeout; provider-owned cloud browsers are not. The default save policy is `--restore-save auto`, which skips auto-save if restore failed or validation failed; `never` disables periodic autosave too. `close` saves under the key currently in force, and a failed launch puts the previous key, save policy and checks back together. Firefox auto-saves include active iframe origins and retain previously saved origins they cannot read; explicit `state save` overwrites its target.

Firefox state saves include local storage from visited origins and previously saved session storage from closed origins; session storage that was never saved cannot be recovered.

```bash
agent-browser --session "$SESSION" --restore --restore-check-url "**/dashboard" open https://app.example.com/dashboard
agent-browser --session "$SESSION" --restore --restore-check-text Dashboard open https://app.example.com/dashboard
agent-browser --session "$SESSION" --restore --restore-check-fn "!!localStorage.getItem('session')" open https://app.example.com/dashboard
```

Use `agent-browser session info --json` for diagnostics:

```bash
agent-browser --session "$SESSION" session info --json
```

### Manual State Files

Use `state save`, `state load`, and `--state <path>` when you need an explicit portable JSON file. `state save` overwrites its target. Do not make agents construct paths under `~/.agent-browser/sessions/`; prefer `--restore` for reusable agent sessions. New automatically saved files use `v2@.<restore-key>.<session-id>.json`, or `.json.enc` when encrypted. A namespace uses its own sessions directory. `state clear <name>` removes only that restore key's saved states, including backups; `state clear --all` removes every saved state, and bare `state clear` is an error.

### Ambiguous legacy state files

If a legacy filename has multiple plausible owners for a restore key, automatic restore skips it (`restoreStatus: "skipped_ambiguous"` when no unambiguous state file exists) and allows the session to launch and save a new `v2@.<restore-key>.<session-id>.json` file. Named `state clear <name>` deletes only the files that `<name>` alone owns, keeps ambiguous legacy files and their `.previous` backups, and lists the kept paths in `skipped`.

Preserve the reported files in a secure location outside the managed sessions directory, keeping their filenames and suffixes. Verify each file's owner from your records; if you cannot confirm ownership, do not load it. After confirming ownership, use `agent-browser state load <path>` to load the preserved file into the intended session. Encrypted files require the original `AGENT_BROWSER_ENCRYPTION_KEY` in the daemon's environment.

## Common Patterns

### Authenticated Session Reuse

```bash
#!/bin/bash
SESSION="$(agent-browser session id --scope worktree --prefix app)"
agent-browser --session "$SESSION" --restore open https://app.example.com/dashboard
```

### Concurrent Scraping

```bash
#!/bin/bash
# Scrape multiple sites concurrently

# Start all sessions
agent-browser --session site1 open https://site1.com &
agent-browser --session site2 open https://site2.com &
agent-browser --session site3 open https://site3.com &
wait

# Extract from each
agent-browser --session site1 get text body > site1.txt
agent-browser --session site2 get text body > site2.txt
agent-browser --session site3 get text body > site3.txt

# Cleanup
agent-browser --session site1 close
agent-browser --session site2 close
agent-browser --session site3 close
```

### A/B Testing Sessions

```bash
# Test different user experiences
agent-browser --session variant-a open "https://app.com?variant=a"
agent-browser --session variant-b open "https://app.com?variant=b"

# Compare
agent-browser --session variant-a screenshot /tmp/variant-a.png
agent-browser --session variant-b screenshot /tmp/variant-b.png
```

## Default Session

When `--session` is omitted, commands use the default session:

```bash
# These use the same default session
agent-browser open https://example.com
agent-browser snapshot -i
agent-browser close  # Closes default session
```

## Limiting Concurrent Sessions

`--max-sessions <n>`, `AGENT_BROWSER_MAX_SESSIONS=<n>`, or `"maxSessions": <n>` in a trusted config caps the live session daemons in the socket directory. It is opt-in: unset or `0` is unlimited, and a flag beats the env var, which beats config. The cap is enforced when a daemon starts, so a running session keeps answering commands at the cap and `close` (including `close --all`) always runs. A daemon a `close` started is exempt only while it runs, so the next command for that session is refused at the cap instead of reusing an uncapped daemon. A new session is refused rather than evicting another one, and a crashed session's slot is reclaimed on the next start.

The cap is per socket directory, so namespaces are capped separately, and every caller sharing a directory should use the same value. MCP tool calls are CLI subprocesses, so the MCP server passes the cap it resolved from its own flags, environment, or config to every call it starts; `extraArgs` cannot raise the cap, and a capped server refuses a tool's `namespace` argument because a namespace keeps its own sessions. When a command or tool fails with `type: session_limit`, close a session you no longer need or reuse a running one, then retry.

## Command Deadlines

A session runs one command at a time. The daemon gives each command a deadline one second under the read timeout the CLI waits with (30 seconds, or longer for a command with its own `--timeout`, a cold browser start, or `--observe`), so a command stuck on a page that stopped answering never holds the session past the point where the CLI gives up. A command still running at its deadline is dropped and fails with code `command_timeout`; `data.action` and `data.deadlineMs` name the command and its deadline. The next command runs normally. Whatever the dropped command already sent to the page may have landed, so inspect the page before you retry a write.

When the dropped command was waiting on the page, the daemon checks the page after replying. If the page is still not answering, the next command fails with `page_wedged`, whatever it is, and only that command. In a browser agent-browser launched, a second dropped command on the same tab replaces it with a blank one, as two `page_wedged` timeouts in a row do, so navigate again and snapshot. With `--cdp` or `--auto-connect` the tab is left as is. A dropped `tab new`, `tab switch`, `tab close`, or `click --new-tab` is finished by the next command, so it acts on the tab the browser left active, with the session's settings applied to a new tab.

`close` waits for the session up to the ordinary deadline and then has 20 more seconds to tear it down, and the CLI waits for both. It fails with `command_timeout` in two cases: another command held the session the whole time, so nothing was closed and you can retry, or the teardown ran past its 20 seconds, in which case the browser agent-browser launched was killed and the daemon finishes closing and exits on its own. A browser you attached with `--cdp` or `--auto-connect` is never killed. `confirm` of a parked `close` follows the same rules.

## Session Cleanup

```bash
# Close specific session
agent-browser --session auth close

# List active sessions
agent-browser session list
```

## Best Practices

### 1. Name Sessions Semantically

```bash
# GOOD: Clear purpose
agent-browser --session github-auth open https://github.com
agent-browser --session docs-scrape open https://docs.example.com

# AVOID: Generic names
agent-browser --session s1 open https://github.com
```

### 2. Always Clean Up

```bash
# Close sessions when done
agent-browser --session auth close
agent-browser --session scrape close
```

### 3. Handle State Files Securely

```bash
# Don't commit state files (contain auth tokens!)
echo "*.auth-state.json" >> .gitignore

# Delete after use
rm /tmp/auth-state.json
```

### 4. Timeout Long Sessions

```bash
# Set timeout for automated scripts
timeout 60 agent-browser --session long-task get text body
```
