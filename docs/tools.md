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
| Slack | `slack-cli` | `bash_run` + `slack` |

Load the skill with `skill_load` before running the CLI; harness nudges enforce this for `gh` / `acli` / `slack`.

## Large tool outputs

Bodies over ~8k characters are spilled via the store: **SQLite** →
`chat_tool_outputs` table; **JSON** → `{storage}/chat/tool-outputs/…` files.
The LLM sees a head/tail preview plus the logical path and should use
`read_file` / `grep` for the rest. See [context-budget.md](./context-budget.md).

## Skills

Author skills under `skills/<name>/SKILL.md`. Frontmatter fields: `name`, `description`, optional `always`, `intent_*`, `tools` (warm native/MCP schemas). See existing skills (`general-agent-tone`, `code-edit`, `gh-cli`, `atlassian-cli`, `slack-cli`) for patterns.
