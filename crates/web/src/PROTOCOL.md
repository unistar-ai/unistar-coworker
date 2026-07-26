# Web UI WebSocket Protocol

> Contract for the one-way WebSocket stream from `unistar-coworker serve` to
> the browser SPA. The client never sends data over WS (apart from ping/pong);
> mutations go through REST `POST` handlers.

## Connection

- Endpoint: `GET /ws` (upgrade)
- Auth (when `web.auth_token` is set):
  - `Authorization: Bearer <token>` header, **or**
  - `?token=<token>` query parameter (browsers cannot set headers on `new WebSocket()`)
- On connect, the server sends one **full snapshot** message (no `_type` field).
- Subsequent messages are either `live` or `chat` patches (see below).
- The server does not expect any client frames except protocol-level Ping/Close.

## Message shapes

### 1. Full snapshot (initial state)

No `_type` field. The browser treats the entire JSON as the new `state`.

Fields (see [`snapshot.rs`](./snapshot.rs) `WebSnapshot` for the authoritative list):

| Field | Type | Notes |
|-------|------|-------|
| `tab` | string | active tab id |
| `tabs` | string[] | enabled tab ids |
| `status` | string | status bar text |
| `engine_busy` | bool | background task running |
| `engine_task_label` | string? | task label when busy (e.g. `triage:org/repo#42`) |
| `chat_enabled` | bool | chat tab available |
| `chat_busy` | bool | chat turn in progress |
| `chat_session_id` | string? | current session UUID |
| `chat_lines` | string[] | transcript lines |
| `chat_tool_outputs` | map<string,string> | line index → tool output body (expand in UI) |
| `chat_assistant_ids` | map<string,string> | line index → assistant UUID (regenerate) |
| `chat_history_revision` | u64 | bumps on history change |
| `chat_turn_parts` | object[]? | in-flight turn process parts (`null` when idle) |
| `chat_history_turn_parts` | map<string, object[]> | completed-turn process parts keyed by `you>` line index |
| `chat_older_available` | bool | `chat_lines_truncated \|\| chat_older_in_store` (UI: show load-older) |
| `chat_lines_truncated` | bool | in-memory `chat_lines` window dropped oldest rows |
| `chat_older_in_store` | bool | store has messages before the loaded transcript window |
| `chat_context_revision` | u64 | bumps on context change |
| `chat_streaming` | string? | in-progress assistant text |
| `chat_reasoning` | string? | in-progress reasoning text |
| `chat_tool_running` | string? | tool currently executing |
| `chat_tool_running_detail` | string? | extra detail for running tool |
| `chat_tool_pending` | string? | tool queued for approval |
| `chat_turn_phase` | string? | derived: `model`/`tool`/`streaming`/`reasoning`/`summarizing`/`activity` (null when not busy) |
| `chat_reasoning_compressing` | bool | context summarization in progress |
| `chat_activity_flow` | {kind,text}? | activity flow card |
| `chat_context_visible` | bool | context pane open |
| `chat_context` | object | context panel payload (stats, tools, skills, messages) |
| `chat_pending_approval` | object? | pending approval metadata |
| `chat_pending_user_question` | object? | pending `ask_user` question (next message is the answer) |
| `approval_dialog` | object? | approval modal payload |
| `approvals` | object[] | pending approvals |
| `log_filter` | string | |
| `logs` | object[] | recent log entries (≤ 200) |
| `config_path` | string | |
| `llm_model` | string | |
| `llm_ok` | bool | connectivity probes |
| `github_latency_ms` / `llm_latency_ms` | u128? | |
| `mcp_servers` | object[] | per-server status |
| `auto_approve_mutations` | bool | `chat.auto_approve_mutations` |
| `ui_theme` | string | `dark` / `light` |

### 2. Live patch (`_type: "live"`)

High-frequency (~100ms throttle) patch for streaming/tool progress. Avoids
re-sending history/context/log payload.

| Field | Type |
|-------|------|
| `_type` | `"live"` |
| `status` | string |
| `chat_busy` | bool |
| `chat_streaming` | string? |
| `chat_reasoning` | string? |
| `chat_tool_running` | string? |
| `chat_tool_running_detail` | string? |
| `chat_tool_pending` | string? |
| `chat_turn_phase` | string? |
| `chat_reasoning_compressing` | bool |
| `chat_activity_flow` | {kind,text}? |

Client applies these into `state` and triggers a **live-only render** (no
history/context sync).

### 3. Chat patch (`_type: "chat"`)

Lower-frequency patch that includes history/context/approval changes plus the
live fields. Tool output bodies are truncated to **8,000 chars** (full snapshot
is not truncated).

| Field | Type |
|-------|------|
| `_type` | `"chat"` |
| `status` | string |
| `chat_busy` | bool |
| `chat_session_id` | string? |
| `chat_lines` | string[] |
| `chat_tool_outputs` | map<string,string> | truncated to 16k chars per body (large results spill via store: SQLite table / JSON files under `chat/tool-outputs/`) |
| `chat_assistant_ids` | map<string,string> |
| `chat_history_revision` | u64 |
| `chat_turn_parts` | object[]? |
| `chat_history_turn_parts` | map<string, object[]> |
| `chat_older_available` | bool | same as snapshot |
| `chat_lines_truncated` | bool | same as snapshot |
| `chat_older_in_store` | bool | same as snapshot |
| `chat_context_revision` | u64 |
| `chat_streaming` | string? |
| `chat_reasoning` | string? |
| `chat_tool_running` | string? |
| `chat_tool_running_detail` | string? |
| `chat_tool_pending` | string? |
| `chat_turn_phase` | string? |
| `chat_reasoning_compressing` | bool |
| `chat_activity_flow` | {kind,text}? |
| `chat_context_visible` | bool |
| `chat_context` | object |
| `chat_pending_approval` | object? |
| `chat_pending_user_question` | object? |
| `approval_dialog` | object? |

Client applies these and triggers a **structural chat render** (history +
context + live zone).

## Server event loop classification

`spawn_event_loop` in [`lib.rs`](./lib.rs) classifies each
`AppEvent` into a snapshot kind:

| `AppEvent` variant | Kind | Effect |
|--------------------|------|--------|
| `ChatProgress(p)` where `p` is live-only (streaming/reasoning/tool/flow) | `Live` | `live_dirty = true` |
| `ChatProgress(_)` (other) | `Chat` | `chat_dirty = true` |
| `ChatReply` | `Chat` | `chat_dirty = true` |
| anything else | `Full` | publish full snapshot immediately |

A 100ms tick coalesces dirty flags: `chat_dirty` wins over `live_dirty` (a
chat patch supersedes a live patch).

## Client apply order (`web-ui/src/store/wsStore.ts`)

```
ws.onmessage:
  if data._type === "live":  apply live patch fields → React re-render
  if data._type === "chat":  apply chat patch fields → React re-render
  else:                      merge full snapshot     → React re-render
```

Live and chat patches merge partial fields into the Zustand store. The full
snapshot replaces client state on connect and after non-streaming events.

## Reconnection

The client reconnects on `ws.onclose` with exponential backoff
(1s → 2s → 4s → 8s → 16s → cap 30s). On reconnect it refetches `/api/state`
to recover any patches missed during the disconnect.

## Adding / removing a patch field — checklist

1. **Rust**: update `WebLivePatch` / `WebChatPatch` in
   [`snapshot.rs`](./snapshot.rs) and the corresponding
   `build_*_from` builder.
2. **Rust tests**: update `EXPECTED_LIVE_PATCH_KEYS` / `EXPECTED_CHAT_PATCH_KEYS`
   in `snapshot::tests` (the contract test will fail until you do).
3. **React**: update `protocol.ts` types and `wsStore.ts` patch applicators.
4. **Docs**: update the table above.

The contract test (`live_patch_serializes_expected_keys` /
`chat_patch_serializes_expected_keys`) is the single source of truth for the
field set — any drift fails CI.
