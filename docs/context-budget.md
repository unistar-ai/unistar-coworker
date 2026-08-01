# Context budget and compaction

How unistar-coworker fits chat history, tool results, and skills into the LLM context window — especially for **25B+** local models at **64K–128K**.

See also: [local-models.md](./local-models.md), [AGENTS.md](../AGENTS.md) (context section).

---

## Token budget

| Piece | Typical share | Notes |
|-------|---------------|--------|
| System prompt + skills | Fixed per session | `general-agent-tone` always-on; more skills via `skill_load` |
| Tool schemas | Variable | `tool_mode: auto` / `native` sends more definitions than `lazy` |
| Message history | ~40% of input budget | User/assistant/tool turns |
| Headroom | Reserved | Avoid filling to 100% — trimming starts before hard limit |

Configured via `llm.context_limit` (default **64000**). The harness estimates tokens and trims when over budget.

---

## Trimming order

When estimated tokens exceed the budget:

1. **LLM batch summary** (optional) — older turns rolled into `[earlier context summary — archival, not a new user request]` via `trim_llm_messages_with_llm`. Summaries must keep the **user goal, constraints, and open tasks** first; they are archival context, not new instructions.
2. **Incremental trim** — `trim_llm_messages` compresses oldest tool results, then drops/summarizes middle messages while keeping a **tail** of recent turns (default protect last ~8 messages).
3. **Protected from fold** — harness nudges, `[session context]`, prior rolling summaries, and the pinned `[current user task]` for the in-flight turn. Messages **after** the last real user message (active turn) are not batch-collapsed mid-loop.

Recent tool results (verification `bash_run`, `edit_file` outcomes) are prioritized in the protected tail during coding sessions.

### Goal pinning

Each chat turn injects a protected `[current user task]` message (verbatim user text) and re-asserts it after every compaction pass so the model does not lose the live goal when older turns are summarized.

## Large tool outputs

Outputs larger than ~8k characters are spilled through the **store backend**:

| `storage.backend` | Where full output lives |
|-------------------|-------------------------|
| `sqlite` | `chat_tool_outputs` table (logical path `chat/tool-outputs/{session}/{call}.txt`) |
| `json` | `{storage}/chat/tool-outputs/{session}/{call}.txt` files |

The LLM tool result keeps a head/tail preview plus that path — use `read_file` /
`grep` to inspect the rest (the harness resolves spill paths via the store).
Context compaction preserves the path stub instead of summarizing spilled
results into a short bash tail.

---

## `chat.compaction`

Controls how tool results and history batches are summarized when space is tight.

```yaml
chat:
  compaction: code   # default for workspace coding
  # compaction: ops      # GitHub/CI sessions — keep CI_KIND, verdicts, PR refs
  # compaction: generic  # domain-neutral LLM summaries
  # compaction:
  #   strategy: code
  #   summary_model: fast   # optional lighter LLM profile for summaries only
```

| Strategy | Use when | Keeps |
|----------|----------|--------|
| **`code`** (default) | Workspace coding, tests, edits | Exit codes, errors, paths, edit targets |
| **`ops`** | PR/CI triage, MCP ops | `CI_KIND`, verdicts, PR numbers, compact CI excerpts |
| **`generic`** | Mixed / unknown | Short neutral summaries |

`summary_model` lets compaction use a faster/cheaper profile (e.g. remote API) while the main chat stays on your local 25B+ model.

---

## Session limits

```yaml
chat:
  max_turns: 0           # 0 = unlimited LLM rounds (default)
  max_tool_calls: 0      # 0 = unlimited tool executions per session
  max_duration_secs: 900 # wall clock cap (default 15 min)
  llm_step_timeout_secs: 180   # per LLM step; raise for slow local 25B+ cold start
  reasoning_only_warn_secs: 30 # Web/TUI: warn when only reasoning tokens grow
```

For long multi-file tasks on 64K context, defaults are usually fine. Set `max_turns` only to bound runaway loops.

---

## Tuning for 25B+ local models

| Goal | Suggestion |
|------|------------|
| Long coding sessions | `context_limit: 64000` or `128000` if the model supports it |
| Preserve build/test output | `compaction: code` (default) |
| GitHub-heavy chat | `compaction: ops` + `skill_load gh-cli` |
| Faster compaction | `compaction: { strategy: code, summary_model: remote-fast }` |
| Tight VRAM | `tool_mode: lazy` — smaller tool schema in context |

---

## UI behavior

- **Web UI** — long tool output collapses automatically; bash-style output shows **head + tail** when collapsed (exit line visible); click to expand full output.
- **TUI** — scroll the transcript; toggle a tool row to show up to **80 lines** of output (no head/tail fold — terminal has no expand-to-full affordance like Web).

---

## Verify

```bash
./unistar-coworker doctor    # context_limit / model tier
# After a long chat session, open Web → Chat → Context panel for token breakdown
```
