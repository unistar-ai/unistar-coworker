---
name: atlassian-cli
description: >-
  Run Atlassian Cloud operations via official ACLI (`acli`): Jira work items,
  projects/boards/sprints, Confluence, org admin, and auth troubleshooting —
  including when the user gives a Jira/Confluence URL, JQL, work-item key, or
  asks to search/create/edit/transition issues.
intent_keywords: [atlassian, acli, jira, confluence, jql, workitem, atlassian.net]
intent_phrases: [acli jira, acli admin, acli confluence, jira workitem, jql]
intent_bonus_keywords: ["/browse/", "PROJ-"]
tools:
  - bash_run
---

# Atlassian CLI (`acli`)

Use the **official** Atlassian CLI binary **`acli`** for Jira Cloud / Confluence
Cloud and related admin tasks. Run every command via **`bash_run`** after this
skill is loaded. Do not invent flags or substitute other CLIs.

**Load first:** `skill_load` with `name: "atlassian-cli"` before any `bash_run`
that invokes `acli`. The harness nudges if you skip this.

**Not this skill:** Appfire CLI, community `atlassian-cli` / `jira-cli`, raw
Jira REST `curl` when `acli` can do the job. If `acli` is missing, install from
Atlassian docs — do not invent a wrapper.

## Pre-flight (every task)

```bash
acli --version
acli jira auth status
```

For organization admin commands:

```bash
acli admin auth status
```

Confirm **site** and **project key** with the user when missing. Do **not**
invent a site hostname or project key. Prefer placeholders until the user
provides them (e.g. `SITE.atlassian.net`, `PROJ`).

If a command changes remote state, state the impact before running. High-risk
ops (bulk edit/transition/delete, admin user activate/deactivate, project or
board create/delete) need explicit user confirmation unless they already asked
for that exact action.

## Core rules

1. **Help before unknown flags** — `acli <cmd> --help`. Never invent flags.
2. **Machine-readable output** — prefer `--json` / `--csv` when the
   **subcommand** documents them. Do not assume every command accepts `--json`.
3. **Non-interactive** — pass all required flags; avoid `--web` login in
   unattended runs unless the user is present.
4. **Secrets** — never log API tokens, API keys, emails used only for auth, or
   full auth debug. Prefer
   `echo "$ATLASSIAN_API_TOKEN" | acli jira auth login … --token` (or stdin
   redirect) over pasting secrets into chat.
5. **Failures** — keep raw stderr; check auth, site, project key, permissions;
   then re-read help. Do not invent causes.
6. **No session dumps** — do not persist discovered boards, projects, users, or
   site hostnames into this skill or other repo files.

## Authentication

API token (Jira):

```bash
echo "$ATLASSIAN_API_TOKEN" | acli jira auth login \
  --site "SITE.atlassian.net" \
  --email "$ATLASSIAN_EMAIL" \
  --token
```

OAuth (browser — interactive):

```bash
acli jira auth login --web
```

Status / switch / logout:

```bash
acli jira auth status
acli jira auth switch
acli jira auth logout
```

Admin API key (org admin commands only) — follow `acli admin auth login --help`;
never echo the key. Check with `acli admin auth status`.

## Common workflows

### Search / view work items

**My open / in-progress tickets** (assigned to the logged-in user, unresolved —
use this when the user asks what they are working on / their current tickets):

```bash
acli jira workitem search \
  --jql "assignee = currentUser() AND resolution = Unresolved ORDER BY updated DESC" \
  --json
```

Project-scoped search / single work item:

```bash
acli jira workitem search \
  --jql "project = PROJ AND status = 'In Progress'" \
  --json

acli jira workitem view --key "PROJ-123" --json
```

### Create / edit / transition / comment

```bash
acli jira workitem create \
  --summary "Short summary" \
  --project "PROJ" \
  --type "Task"

acli jira workitem edit --key "PROJ-123" --summary "Updated summary"

acli jira workitem transition --key "PROJ-123" --status "Done"

acli jira workitem comment create --key "PROJ-123" --body "Update from agent"
```

### Projects / boards / sprints

```bash
acli jira project list --paginate --json
acli jira project view --key "PROJ" --json

# Boards: use `search` / `view` / `list-sprints` (see --help). Prefer --json when listed.
acli jira board search --project "PROJ" --json
acli jira board view --id BOARD_ID --json
acli jira board list-sprints --id BOARD_ID --state active
```

### Confluence (when needed)

```bash
acli confluence --help
# Then follow subcommand --help; do not invent space keys or page IDs.
```

### Admin (high-risk — confirm first)

```bash
acli admin user activate --email "user@example.com"
```

Prefer `acli <area> --help` when unsure of exact flags.

## Command cheat sheet

| Area | Examples |
|------|----------|
| Auth | `acli jira auth status\|login\|logout\|switch` |
| Work items | `acli jira workitem search\|view\|create\|edit\|transition\|comment\|delete` |
| Projects | `acli jira project list\|view` |
| Boards | `acli jira board search\|view\|list-sprints\|create\|delete` |
| Sprints | `acli jira sprint …` (see `--help`) |
| Confluence | `acli confluence …` |
| Admin | `acli admin …` (separate auth) |

## Flag pitfalls

- Always check **`acli <cmd> --help`** for that subcommand — `--json` is **not**
  universal. If a flag is rejected (`unknown flag`), drop it and use the format
  the help lists (`--json`, `--csv`, or table).
- Board discovery is under **`acli jira board search`** (and `view` /
  `list-sprints`), not a fictional `board list` mega-command.
- Site host may be `*.atlassian.net` or a custom domain — use whatever
  `acli jira auth status` reports; do not hard-code a customer site into skills.

## Troubleshooting

| Symptom | Likely cause | Action |
|---------|--------------|--------|
| `acli: command not found` | CLI not installed | Install official ACLI; fix `PATH` |
| Auth / unauthorized | Not logged in or wrong site | `acli jira auth status`; re-login |
| Project / issue not found | Wrong key or site | Confirm with user; re-search |
| `unknown flag: --json` | Subcommand does not support it | Use formats from `--help` only |
| Admin command fails | Missing admin auth | `acli admin auth status`; admin login |
| Interactive hang | Waiting for prompt / browser | Pass all flags; avoid `--web` unattended |

**Investigation order:** exact command + stderr → `acli jira auth status` →
site/project from user → `acli … --help`.

## Agent notes (unistar-coworker)

- Always: `skill_load` → `bash_run` with `acli …`. Network is required for API calls.
- Ask the user for site / project / issue keys when unknown — never scrape or
  commit real org inventories into the repo.
- Do not invent Jira REST curl scripts when `acli` covers the task.

## Report format

**Success:**

```text
Site: <from auth status or user>
Action: <what>
Result: success
Ref: PROJ-123 / filter / sprint / board id
URL: <link if known>
Command: <key acli command>
Notes: <optional>
```

**Failure:** site/project (if known), action, exact command, raw error,
evidence-based cause (if any), and one verifiable next step.
