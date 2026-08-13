---
name: slack-cli
description: >-
  Run Slack operations via the official Slack CLI (`slack`): Web API methods
  (`slack api`), auth/doctor, and Slack app platform (project, platform run/
  deploy, manifest, triggers, datastore) — including when the user mentions
  Slack channels, chat.postMessage, Block Kit, workspace apps, or asks to
  troubleshoot `slack` failures.
intent_keywords: [slack, slack.com, block kit, chat.postMessage, workspace]
intent_phrases: [slack api, slack auth, slack platform, slack project, post to slack]
intent_bonus_keywords: ["#", "C0", "U0", "xoxb-", "xoxp-"]
tools:
  - bash_run
---

# Slack CLI (`slack`)

Use the **official** Slack CLI binary **`slack`** (https://docs.slack.dev/tools/slack-cli)
for Slack Web API calls and Slack app platform work. Run every command via
**`bash_run`** after this skill is loaded. Do not invent flags or substitute
unofficial Slack CLIs / raw `curl` when `slack` can do the job.

**Load first:** `skill_load` with `name: "slack-cli"` before any `bash_run` that
invokes `slack`. The harness nudges if you skip this.

**Not this skill:** Slack MCP servers, browser UI automation, or inventing a
wrapper around the Web API. Prefer `slack api <method>` for messaging and
workspace reads/writes.

## Pre-flight (every task)

```bash
slack --version
slack auth list
slack doctor
```

Prefer machine-friendly flags on long runs:

```bash
export SLACK_CLI_NO_COLOR=1   # if supported in env; always safe to also pass:
slack --no-color --skip-update <cmd>
```

Confirm **team** (`-w` / `--team` name or ID) when multiple accounts are
logged in. Do **not** invent channel IDs, user IDs, or tokens.

### Web API auth (`slack api`)

`slack auth login` stores **CLI workspace credentials** (app install / deploy).
That is **not** always enough for `slack api` — Web API token resolution is:

1. `--token` flag
2. `--app` (installed app bot token, inside a Slack project)
3. `SLACK_BOT_TOKEN`
4. `SLACK_USER_TOKEN`

```bash
# Prefer env (never echo the value)
export SLACK_BOT_TOKEN='xoxb-…'    # or SLACK_USER_TOKEN='xoxp-…'
slack --no-color api auth.test

# Or one-shot (still never log the token)
slack --no-color --token "$SLACK_BOT_TOKEN" api auth.test
```

If `auth.test` returns `not_authed`, stop and fix tokens / `--app` / project
context — do not retry blind mutations.

If a command changes remote state (post message, create channel, deploy, delete
app/trigger), state the impact before running. High-risk ops need explicit user
confirmation unless they already asked for that exact action.

## Core rules

1. **Help before unknown flags** — `slack <cmd> --help` or `slack help`.
2. **Machine-readable output** — `slack api` returns JSON. Parse with `jq` when
   available; do not scrape human tables from other subcommands when JSON or
   structured output exists.
3. **Non-interactive** — pass `--team` / `--token` / `--app` / required IDs up
   front. Avoid browser login (`slack auth login` without `--token` /
   `--no-prompt` ticket flow) in unattended runs unless the user is present.
4. **Secrets** — never log `xoxb-` / `xoxp-` / `xoxe-` tokens, service tokens,
   or `--verbose` auth traces. Prefer env vars over pasting tokens into chat.
5. **Failures** — keep raw stderr/JSON `error` field; check auth, scopes, channel
   membership, then re-read help. Do not invent causes.
6. **IDs** — use channel `C…`, user `U…`, team `T…` IDs from API responses. Do
   not guess. Resolve names via `conversations.list` / `users.list` first.

## Common workflows

### Auth / identity

```bash
slack auth list
slack doctor
slack --no-color api auth.test
```

### Post / update a message

```bash
slack --no-color api chat.postMessage channel=C0123456 text='Hello from agent'

slack --no-color api chat.postMessage --json '{"channel":"C0123456","text":"Hello"}'

slack --no-color api chat.update \
  channel=C0123456 ts=1234567890.123456 text='Updated'
```

### Channels / history

```bash
slack --no-color api conversations.list
slack --no-color api conversations.info channel=C0123456
slack --no-color api conversations.history channel=C0123456
slack --no-color api conversations.members channel=C0123456
slack --no-color api conversations.create name=new-channel
```

### Users

```bash
slack --no-color api users.list
slack --no-color api users.info user=U0123456
slack --no-color api users.profile.get user=U0123456
```

### Reactions / pins / bookmarks

```bash
slack --no-color api reactions.add \
  channel=C0123456 timestamp=1234567890.123456 name=thumbsup

slack --no-color api pins.add \
  channel=C0123456 timestamp=1234567890.123456

slack --no-color api bookmarks.add \
  channel_id=C0123456 title=Docs link=https://example.com
```

### Block Kit preview / validate

```bash
slack blocks preview --help
slack --no-color api blocks.validate --no-auth \
  blocks='[{"type":"section","text":{"type":"mrkdwn","text":"Hello"}}]'
```

### Slack app platform (project / deploy)

Only when the user is working on a Slack app project (manifest, triggers, local
run, deploy) — confirm CWD / project first:

```bash
slack project create --help
slack project init
slack manifest validate
slack platform run
slack platform deploy
slack platform activity
slack trigger list
slack app list
```

Prefer `slack <area> --help` when unsure of exact flags. Deploy / delete /
uninstall require explicit confirmation.

## Command cheat sheet

| Area | Examples |
|------|----------|
| Auth | `slack auth list\|login\|logout\|revoke\|token`; `slack doctor` |
| Web API | `slack api <method> key=value…`; `slack api <method> --json '…'` |
| Apps | `slack app list\|install\|uninstall\|link\|unlink\|delete\|settings` |
| Project | `slack project create\|init\|samples` |
| Platform | `slack platform run\|deploy\|activity` |
| Manifest | `slack manifest info\|validate\|diff` |
| Triggers | `slack trigger list\|create\|info\|update\|delete\|access` |
| Datastore | `slack datastore get\|put\|query\|delete\|…` |
| Docs | `slack docs search` |

Method catalog: https://docs.slack.dev/reference/methods

## Flag pitfalls

- **`slack api` body forms** — multiple `key=value` → form body; single `{…}` /
  `--json` → JSON + Bearer header. Do not mix carelessly.
- **`--json` on `slack api`** is the **request body**, not an output-format
  switch (unlike `gh pr --json`).
- **`--team` / `-w`** selects workspace auth context; still need a Web API token
  for `slack api` as above.
- **`--force` / `-f`** skips warnings — use only when the user accepts the risk.
- Channel **name** `#general` is not always accepted; resolve to `C…` first.

## Troubleshooting

| Symptom | Likely cause | Action |
|---------|--------------|--------|
| `slack: command not found` | CLI not installed | Install from https://docs.slack.dev/tools/slack-cli ; fix `PATH` |
| `not_authed` / `invalid_auth` | No / bad Web API token | Set `SLACK_BOT_TOKEN` / `SLACK_USER_TOKEN` or `--token`; `auth.test` |
| `missing_scope` | Token lacks scope | Add scopes in app settings; reinstall; use a suitable token |
| `channel_not_found` | Wrong ID or no access | `conversations.list`; invite bot; confirm `--team` |
| `not_in_channel` | Bot/user not in channel | Join / invite; then retry |
| `is_archived` | Archived channel | Pick another channel or unarchive |
| `invalid_blocks` | Bad Block Kit JSON | `blocks.validate`; fix structure |
| Interactive hang | Login / app picker prompt | Pass `--token` / `--app` / `--team`; avoid bare `auth login` unattended |
| Deploy fails | Manifest / auth / project | `slack doctor`; `manifest validate`; re-read `platform deploy --help` |

**Investigation order:** exact command + JSON/stderr → `slack auth list` /
`doctor` → `api auth.test` → scopes / channel ID → `slack … --help`.

## Agent notes (unistar-coworker)

- Always: `skill_load` → `bash_run` with `slack …`. Network is required.
- Ask for channel/user IDs or resolve via list APIs — never invent them.
- Prefer `slack api` over hand-rolled `curl` to `https://slack.com/api/…`.
- Do not persist workspace inventories, tokens, or member lists into the repo.

## Report format

**Success:**

```text
Team: <domain or T… from auth/doctor>
Action: <what>
Result: success
Ref: channel C… / message ts … / trigger … / app …
URL: <permalink if returned>
Command: <key slack command>
Notes: <optional>
```

**Failure:** team (if known), action, exact command, raw error JSON/stderr,
evidence-based cause (if any), and one verifiable next step.
