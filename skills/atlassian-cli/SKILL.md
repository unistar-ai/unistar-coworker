---
name: atlassian-cli
description: >-
  Run Atlassian Cloud operations via official ACLI (`acli`): Jira work items,
  projects/boards/sprints, org admin, and auth troubleshooting — including when
  the user gives a Jira URL, JQL, work-item key, or asks to search/create/edit/
  transition issues.
intent_keywords: [atlassian, acli, jira, confluence, jql, workitem, atlassian.net]
intent_phrases: [acli jira, acli admin, acli rovodev, jira workitem, jql]
intent_bonus_keywords: ["/browse/", "PROJ-"]
---

# Atlassian CLI (`acli`)

Use the **official** Atlassian CLI binary **`acli`** for Jira Cloud and related
admin tasks. Run commands via `bash_run`; do not guess flags.

**Not this skill:** Appfire CLI, community `atlassian-cli` / `jira-cli`, or
invented wrappers. If `acli` is missing, install from Atlassian docs — do not
substitute another CLI.

## Pre-flight (every task)

```bash
acli --version
acli jira auth status
```

For organization admin commands:

```bash
acli admin auth status
```

Confirm site / project context with the user when missing (site hostname,
project key). Do **not** invent a site or project.

If a command will change remote state, state the impact before running.
High-risk ops (bulk edit/transition/delete, admin user activate/deactivate,
project create) need explicit user confirmation unless they already asked for
that exact action.

## Core rules

1. **Help before unknown flags** — `acli <cmd> --help`. Never invent flags.
2. **Machine-readable output** — prefer `--json` when available. Do not parse
   table text unless that is all the command returns.
3. **Non-interactive** — pass all required flags; avoid interactive prompts.
4. **Secrets** — never log API tokens, API keys, or full auth debug output.
   Prefer piping tokens (`echo "$TOKEN" | acli … --token`) over pasting into
   chat history.
5. **Failures** — keep raw stderr; check auth, site, project key, permissions;
   then re-read help. Do not invent causes.

## Authentication

API token (Jira):

```bash
echo "$ATLASSIAN_API_TOKEN" | acli jira auth login \
  --site "mysite.atlassian.net" \
  --email "user@example.com" \
  --token
# or: acli jira auth login --site "…" --email "…" --token < token.txt
```

OAuth (browser):

```bash
acli jira auth login --web
```

Admin API key (org admin commands only):

```bash
# Follow acli admin auth login --help; never echo the key
acli admin auth status
```

## Common workflows

### Search work items (JQL)

```bash
acli jira workitem search \
  --jql "project = TEAM AND status = 'In Progress'" \
  --json
```

### View / create / edit

```bash
acli jira workitem view --key "TEAM-123" --json

acli jira workitem create \
  --summary "New Task" \
  --project "TEAM" \
  --type "Task"

acli jira workitem edit \
  --key "TEAM-123" \
  --summary "Updated summary"
```

### Transition / comment

```bash
acli jira workitem transition --key "TEAM-123" --status "Done"

acli jira workitem comment create --key "TEAM-123" --body "Update from agent"
```

### Projects / boards / sprints

```bash
acli jira project list --paginate --json
acli jira project view --key "TEAM" --json
acli jira board search --project "TEAM"
acli jira board list-sprints --id 123 --state active
```

### Admin (high-risk — confirm first)

```bash
acli admin user activate --email "user@example.com"
```

Prefer `acli <area> --help` for exact subcommands when unsure.

## Troubleshooting

| Symptom | Likely cause | Action |
|---------|--------------|--------|
| `acli: command not found` | CLI not installed | Install official ACLI; re-check `PATH` |
| Auth / unauthorized errors | Not logged in or wrong site | `acli jira auth status`; re-login with token/OAuth |
| Project / issue not found | Wrong key or site | Confirm site + project with user; re-run search |
| Admin command fails | Missing API key auth | `acli admin auth status`; admin login |
| Interactive hang | Waiting for prompt | Pass all flags; avoid `--web` in unattended runs unless user is present |

**Investigation order:** exact command + stderr → `acli jira auth status` → site/project context → `acli … --help`.

## Agent execution notes

- Request network / unrestricted shell permissions when `acli` hits auth or API errors.
- Load this skill (`skill_load` `atlassian-cli`) before any `acli` via `bash_run`.
- Do not invent Jira REST curl scripts when `acli` can do the job.

## Report format

**Success:**

```text
Site: mysite.atlassian.net
Action: <what>
Result: success
Ref: TEAM-123 / filter / sprint
URL: <link if known>
Command: <key acli command>
Notes: <optional>
```

**Failure:** include site/project, action, exact command, raw error, evidence-based cause (if any), and one verifiable next step.
