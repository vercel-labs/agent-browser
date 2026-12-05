---
name: agent-browser-contribute
description: Contribute to the agent-browser repository (vercel-labs/agent-browser). Use when changing the Rust CLI, MCP server, dashboard, docs site, skill-data, or release metadata; when the user asks how to build, test, lint, or document this project; or when reviewing a PR against AGENTS.md requirements.
hidden: true
---

# Contribute to agent-browser

This skill is for work on the agent-browser codebase itself. For driving a browser as an end user, load `skills/agent-browser` (or run `agent-browser skills get core`) instead.

Canonical contributor rules live in [AGENTS.md](../../AGENTS.md). Prefer that file when this skill and the tree disagree.

## Layout

| Path                                                    | Role                                                                                            |
| ------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| `cli/`                                                  | Native Rust CLI, daemon, CDP client, MCP server (`cli/src/mcp.rs`)                              |
| `skill-data/`                                           | Versioned skill content served by `agent-browser skills get`                                    |
| `skills/agent-browser/`                                 | Thin discovery stub for `npx skills add` and plugin marketplaces; do not put feature docs there |
| `docs/`                                                 | Geistdocs site (`docs/content/docs/` MDX, routes in `docs/src/app/`)                            |
| `packages/dashboard/`                                   | Session dashboard UI                                                                            |
| `bin/`, `scripts/`                                      | Launcher and install helpers                                                                    |
| `.agents/plugins/`, `.claude-plugin/`, `.codex-plugin/` | Agent skills marketplace manifests                                                              |

## Toolchain

Use **pnpm** (never npm or yarn for workspace installs). Node.js 22+ (24+ for a from-source build per the README), pnpm 11+, and Rust are required.

```bash
pnpm install
pnpm build:source               # dashboard + native CLI
pnpm link --global
agent-browser install
```

Rust checks from `cli/`:

```bash
cargo fmt -- --check
cargo clippy
cargo test
cargo test e2e -- --ignored --test-threads=1
```

Docs changes also need `pnpm --filter docs test`, `type-check`, `build`, and `test:routes`.

## User-facing change checklist

When you add or change a flag, command, behavior, environment variable, or parser semantics, update **all** of:

1. `cli/src/output.rs` (`--help` text, examples, env vars)
2. `README.md` only if install, quick start, or the command groups table changes
3. `skill-data/core/references/*.md`, and `skill-data/core/SKILL.md` when the core loop or routing table changes. Keep `SKILL.md` focused on the loop, refs, waits, common tasks, troubleshooting, safety, and the routing table; put flags and edge cases in the matching reference. Never put feature content in `skills/agent-browser/SKILL.md`.
4. `docs/content/docs/` MDX pages (HTML `<table>` syntax, not markdown pipe tables; titles in frontmatter only)
5. Inline doc comments in the relevant source

Keep CLI and MCP aligned in the same change: update `cli/src/mcp.rs` (delegate through the normal CLI parser when possible) and add or update tests that prove parity. If a CLI command has no MCP tool, add one or document why it is omitted.

## Style

- No emojis in code, output, or documentation. Unicode symbols such as ✓ ✗ → ⚠ are fine.
- In markdown and docs prose, do not use double hyphens or em dashes as dashes; rephrase instead.
- CLI flags are kebab-case only (`--auto-connect`, never `--autoConnect`).
- Colored CLI output goes through `cli/src/color.rs` and must respect `NO_COLOR`.
- Do not hard-wrap prose in Markdown, MDX, or READMEs.
- Dashboard UI: no native `alert` / `confirm` / `prompt`; use shadcn dialogs. File and folder names are param-case.

## Releases

Releases are manual single-PR bumps (no changesets). Bump `package.json` version, run `pnpm version:sync`, write `CHANGELOG.md` between `<!-- release:start -->` and `<!-- release:end -->` (only the current release keeps those markers), mirror the entry in `docs/content/docs/changelog.mdx`, then open the PR. CI publishes when the npm version differs after merge.

## Plugin marketplace files

Agent-agnostic listing: `.agents/plugins/marketplace.json`. Claude Code and Codex also ship `.claude-plugin/` and `.codex-plugin/` manifests, plus root `.mcp.json` for the bundled `agent-browser mcp` stdio server. Do not add `.cursor-plugin` files.
