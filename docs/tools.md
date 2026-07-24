# Chat tools

Tool definitions for chat live in **[`crates/core/src/agent/tool_catalog.rs`](../crates/core/src/agent/tool_catalog.rs)** (`TOOLS` table + schemas). That file is the SSOT — there is no separate `TOOLS.md`.

## Adding a tool

1. Add a `ToolSpec` (and schema wiring) in `tool_catalog.rs`.
2. Implement dispatch in the chat agent (workspace / MCP / etc.).
3. Add or update tests in `tool_catalog.rs` / related agent modules.

## Domain CLIs (not catalog tools)

| Domain | Skill | Via |
|--------|-------|-----|
| GitHub | `gh-cli` | `bash_run` + `gh` |
| Atlassian | `atlassian-cli` | `bash_run` + `acli` |

Load the skill with `skill_load` before running the CLI; harness nudges enforce this for `gh` / `acli`.

## Skills

Author skills under `skills/<name>/SKILL.md`. Frontmatter fields: `name`, `description`, optional `always`, `intent_*`, `tools` (warm native/MCP schemas). See existing skills (`general-agent-tone`, `code-edit`, `gh-cli`, `atlassian-cli`) for patterns.
