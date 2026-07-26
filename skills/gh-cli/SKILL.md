---
name: gh-cli
description: >-
  Run GitHub operations via the GitHub CLI (`gh`). Use for PRs, issues, Actions
  workflows/runs, releases, secrets, `gh api`, auth, and repo context — including
  when the user gives a GitHub URL, asks to create/review/merge a PR, rerun CI,
  inspect checks, or troubleshoot `gh` failures.
intent_keywords: [github, gh, pull request, github.com, workflow, dependabot, actions]
intent_phrases: [gh pr, gh api, gh run, gh issue, gh repo, gh auth]
intent_bonus_keywords: ["/pull/", "#"]
tools:
  - bash_run
---

# GitHub CLI (`gh`)

Use **`gh`** for all GitHub tasks. Run every command via **`bash_run`** (after
this skill is loaded). Do not invent flags; do not invent in-process GitHub tools.

**Load first:** `skill_load` with `name: "gh-cli"` before any `bash_run` that
invokes `gh`. The harness nudges if you skip this.

## Pre-flight (every task)

```bash
gh --version
gh auth status
```

Confirm repo context:

```bash
# In a git checkout
gh repo view --json nameWithOwner,defaultBranchRef \
  -q '.nameWithOwner + " default=" + .defaultBranchRef.name'

# Outside a repo, or for another repo
export GH_REPO='OWNER/REPO'
# or per command: -R OWNER/REPO
```

If a command changes remote state, state the impact before running. High-risk
ops (merge, delete branch, release publish, secret set, workflow dispatch) need
explicit user confirmation unless they already asked for that exact action.

## Core rules

1. **Help before unknown flags** — `gh <cmd> --help` or `gh help <cmd>`.
2. **Machine-readable output** — for resource commands (`gh pr`, `gh run`,
   `gh repo`, …) prefer `--json fields` + `-q` / `--jq` / `--template`. Do not
   scrape table text. `gh` embeds jq for `-q`; a system `jq` binary is not
   required.
3. **`gh api` never takes `--json`** — the REST/GraphQL response is already
   JSON. Use `-q` / `--jq` / `--template` only. `gh api … --json …` fails with
   `unknown flag: --json`.
4. **Non-interactive** — `export GH_PROMPT_DISABLED=1`; pass `--body` /
   `--body-file` / `--title` / `--fill` instead of opening an editor.
5. **Secrets** — never log tokens, secret values, or raw `GH_DEBUG` output.
6. **Failures** — keep raw stderr; check auth, `-R`/`GH_REPO`, permissions,
   branch protection; then re-read help. Do not invent causes.

## Common workflows

### Inspect PR and CI

```bash
gh pr view "$PR" -R OWNER/REPO \
  --json number,title,state,mergeable,reviewDecision,statusCheckRollup,url
gh pr checks "$PR" -R OWNER/REPO
gh pr checks "$PR" -R OWNER/REPO --json name,state,bucket,link,workflow
```

### Create PR (non-interactive)

Gather git context first (`git status`, `git diff`, `git log` vs base). Then:

```bash
gh pr create \
  --title "title" \
  --body "$(cat <<'EOF'
## Summary
- ...

## Test plan
- [ ] ...
EOF
)" \
  --base main \
  -R OWNER/REPO
```

Use `--fill` when title/body can come from commits. Add `--draft` if requested.
Omit `--head` when already on the pushed branch; use `USER:BRANCH` for forks.

### Rerun failed CI for a PR

```bash
SHA=$(gh pr view "$PR" -R OWNER/REPO --json headRefOid -q .headRefOid)
gh run list -R OWNER/REPO --commit "$SHA" -L 100 \
  --json databaseId,conclusion,workflowName,status \
  -q '.[] | select(.conclusion == "failure" or .conclusion == "cancelled" or .conclusion == "timed_out") | "\(.workflowName)\t\(.databaseId)"'
gh run rerun "$RUN_ID" -R OWNER/REPO --failed
gh run watch "$RUN_ID" -R OWNER/REPO
```

Runs older than ~30 days or with 0 jobs cannot be rerun — push a new commit
instead. `gh run rerun --job` needs job **`databaseId`** from
`gh run view "$RUN_ID" --json jobs`, not the URL job number.

### Merge PR (confirm first)

```bash
gh pr merge "$PR" --squash --delete-branch -R OWNER/REPO
```

Only one of `--merge` / `--squash` / `--rebase`. Fails if required checks or
reviews are missing.

## Command cheat sheet

Prefer `gh <cmd> --help` for valid `--json` fields. Short forms:

| Area | Examples |
|------|----------|
| Auth | `gh auth status`; `gh auth login --web`; `gh auth refresh --hostname github.com --scopes repo,workflow,read:org` |
| Repo | `gh repo view --json nameWithOwner,url`; `gh repo set-default OWNER/REPO`; `-R OWNER/REPO` / `GH_REPO` |
| PRs | `gh pr list\|view\|checkout\|create\|comment\|review\|edit\|merge\|update-branch` |
| Issues | `gh issue list\|view\|create\|comment\|edit` |
| Actions | `gh workflow list\|run`; `gh run list\|view\|watch\|rerun`; `gh pr checks` |
| Releases | `gh release list\|view\|create\|upload` |
| Secrets | `echo -n "$VALUE" \| gh secret set NAME -R OWNER/REPO`; `--body`; `-f` / `--env-file` (no `--body-file`) |
| API | **`gh api` has no `--json`** — use `gh api repos/{owner}/{repo}/… -q '…'`; `gh api --paginate …`; `gh api graphql -f query=…` |

CI / automation env:

```bash
export GH_PROMPT_DISABLED=1
export GH_TOKEN="$GITHUB_TOKEN"   # never echo
```

Formatting / debug:

```bash
gh pr list --json number,title -q '.[] | "\(.number)\t\(.title)"'
GH_DEBUG=api gh pr list -R OWNER/REPO   # may leak tokens — do not paste raw logs
```

`gh help formatting` documents `--template` helpers (`tablerow`, `pluck`, …).

## Troubleshooting

| Symptom | Likely cause | Action |
|---------|--------------|--------|
| `gh: command not found` | CLI not installed | Install from https://cli.github.com/ ; ensure `PATH` |
| exit `4` / auth failed | Not logged in / expired token | `gh auth status`; `gh auth login` or refresh; set `GH_TOKEN` in CI |
| `HTTP 404` on private repo | Wrong repo, no access, or scopes | Verify `-R`, auth scopes, org SSO |
| `not a git repository` | CWD is not a checkout | `cd` into repo or set `GH_REPO` / `-R` |
| `could not determine base repository` | No default repo | `gh repo set-default` or `-R` |
| `No commits between` | Branch not pushed or identical to base | `git push -u origin HEAD`; confirm diff |
| Protected branch / merge blocked | Required checks or reviews | `gh pr checks`; `gh pr view --json reviewDecision,statusCheckRollup` |
| `Resource not accessible by integration` | Token scope too narrow | Add `workflow`/`repo` or use a suitable PAT |
| `gh run rerun` fails | Run >30d, fork changed, or 0 jobs | Push new commit; fix workflow if 0 jobs |
| `404` on `gh run rerun --job` | Used URL job id, not `databaseId` | `gh run view RUN --json jobs -q '.jobs[] \| {name, databaseId}'` |
| `unknown flag: --json` on `gh api` | `--json` is not valid for `gh api` | Drop `--json`; filter with `-q` / `--jq` / `--template` only |
| Prompt hangs | Interactive prompt | `GH_PROMPT_DISABLED=1`; pass all flags |

**When rerun is not enough:** YAML errors (0 jobs) need a workflow fix + push.
Fallback: `git commit --allow-empty -m "trigger CI" && git push`.

**Investigation order:** exact command + stderr → `gh auth status` → repo
context → `--help` → `GH_DEBUG=api` (redact before sharing).

## Agent notes (unistar-coworker)

- Always: `skill_load` → `bash_run` with `gh …`. Network is required for API calls.
- Exit `4` → auth. Exit `8` from `gh pr checks --watch` → checks still pending
  (not necessarily failure).
- Prefer `-R OWNER/REPO` over `cd` when switching repos mid-session.
- Never pass `--json` to `gh api` (use `-q` / `--jq`). Resource commands like
  `gh pr view --json …` are fine.

## Report format

**Success:**

```text
Repo: OWNER/REPO
Action: <what>
Result: success
Ref: PR #123 / issue #45 / run 999 / tag v1.0
URL: <link>
Command: <key gh command>
Notes: <optional>
```

**Failure:** repo, action, exact command, raw error, evidence-based cause (if
any), and one verifiable next step.
