//! Skill registry: lazy loading, skill catalog in system prompt, and skill_load for chat.

use std::collections::HashSet;
use std::path::PathBuf;

use crate::error::Result;

use super::skill::{load_prompt, load_skills, SkillSpec};

const INTENT_KEYWORD_SCORE: i32 = 10;
const INTENT_PHRASE_SCORE: i32 = 14;
const INTENT_BONUS_SCORE: i32 = 6;
const INTENT_THRESHOLD: i32 = 8;
const DEFAULT_INTENT_PENALTY: i32 = 6;

/// All technique skills available to a chat session.
#[derive(Debug, Clone)]
pub struct SkillRegistry {
    pub skills: Vec<SkillSpec>,
}

#[cfg(test)]
impl SkillRegistry {
    pub fn from_skills(skills: Vec<SkillSpec>) -> Self {
        Self { skills }
    }
}

impl SkillRegistry {
    /// Load skills for the chat system prompt.
    ///
    /// Skill resolution order:
    /// 1. Explicit `skill_paths` from config (full override).
    /// 2. Otherwise, scan the `skills/` directory for every `SKILL.md` — this
    ///    is the default. No need to list skills in the prompt frontmatter;
    ///    anything dropped into `skills/` is automatically registered and
    ///    surfaced in the "Available skills" catalog (loadable via skill_load).
    ///
    /// In lazy mode only `always: true` skills are injected into the prompt
    /// (## Techniques); the rest appear in the catalog and are loaded on demand.
    pub fn load_for_chat(prompt_path: &str, skill_paths: &[PathBuf]) -> Result<Self> {
        let prompt_path = if prompt_path.is_empty() {
            super::prompt::default_chat_prompt_path()
        } else {
            PathBuf::from(prompt_path)
        };
        let _chat_prompt = load_prompt(&prompt_path)?;
        let skills = if !skill_paths.is_empty() {
            load_skills(skill_paths)?
        } else {
            load_skills(&super::prompt::default_chat_skill_paths())?
        };
        Ok(Self { skills })
    }

    pub fn get(&self, name: &str) -> Option<&SkillSpec> {
        let want = name.trim().to_ascii_lowercase();
        self.skills.iter().find(|s| skill_key(s) == want)
    }

    /// Lazy chat: `always_load` skills plus intent-matched techniques for this user message.
    pub fn select_for_message(&self, message: &str, lazy: bool) -> Vec<SkillSpec> {
        if lazy {
            return self.select_lazy_skills(message);
        }
        self.skills.clone()
    }

    /// Same as lazy [`select_for_message`](Self::select_for_message) (tests / diagnostics).
    pub fn select_for_message_by_intent(&self, message: &str) -> Vec<SkillSpec> {
        self.select_lazy_skills(message)
    }

    fn select_lazy_skills(&self, message: &str) -> Vec<SkillSpec> {
        let lower = message.trim().to_ascii_lowercase();
        let mut selected = self.always_load_skills();
        if lower.is_empty() {
            return selected;
        }
        for skill in &self.skills {
            if skill.always_load {
                continue;
            }
            if skill_intent_score(skill, &lower) >= INTENT_THRESHOLD
                && !selected.iter().any(|s| s.name == skill.name)
            {
                selected.push(skill.clone());
            }
        }
        selected
    }

    /// Skills with `always: true` in frontmatter — injected under ## Techniques in lazy chat.
    pub fn always_load_skills(&self) -> Vec<SkillSpec> {
        self.skills
            .iter()
            .filter(|s| s.always_load)
            .cloned()
            .collect()
    }

    /// Name + description catalog for lazy chat (## Available skills in system prompt).
    pub fn format_catalog(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut lines = vec![
            "Use **skill_load** with the skill `name` when a task matches.".into(),
            String::new(),
        ];
        for s in &self.skills {
            let desc = trim_desc(&s.description);
            if desc.is_empty() {
                lines.push(format!("- **{}**", s.name));
            } else {
                lines.push(format!("- **{}** — {}", s.name, desc));
            }
        }
        lines.join("\n")
    }

    /// Union of `tools[]` from the given skills (deduped, catalog order preserved).
    pub fn collect_tool_refs(skills: &[SkillSpec]) -> Vec<String> {
        let mut out = Vec::new();
        for skill in skills {
            for tool in &skill.tool_refs {
                let t = tool.trim();
                if t.is_empty() {
                    continue;
                }
                if !out.iter().any(|x: &String| x == t) {
                    out.push(t.to_string());
                }
            }
        }
        out
    }

    pub fn format_skill_load(skill: &SkillSpec) -> String {
        format!(
            "### {}\n{}",
            skill.name,
            crate::engine::skill::skill_body_for_prompt(&skill.body)
        )
    }
}

fn skill_key(skill: &SkillSpec) -> String {
    if skill.name.is_empty() {
        String::new()
    } else {
        skill.name.to_ascii_lowercase()
    }
}

/// Append skills from `extra` into `base` that aren't already present (by
/// lowercased name), so a directory scan can add skills the prompt didn't list
/// without duplicating ones it did.
#[allow(dead_code)]
fn merge_skills(base: &mut Vec<SkillSpec>, extra: Vec<SkillSpec>) {
    let existing: std::collections::HashSet<String> = base.iter().map(skill_key).collect();
    for s in extra {
        let key = skill_key(&s);
        if !key.is_empty() && !existing.contains(&key) {
            base.push(s);
        }
    }
}

fn trim_desc(desc: &str) -> &str {
    desc.trim()
}

fn skill_intent_score(skill: &SkillSpec, lower: &str) -> i32 {
    if skill.intent_keywords.is_empty()
        && skill.intent_phrases.is_empty()
        && skill.intent_bonus_keywords.is_empty()
    {
        return generic_intent_score(lower);
    }
    score_from_intent_metadata(skill, lower)
}

fn score_from_intent_metadata(skill: &SkillSpec, lower: &str) -> i32 {
    let mut score = 0i32;
    for kw in &skill.intent_keywords {
        let kw = kw.trim().to_ascii_lowercase();
        if !kw.is_empty() && match_keyword(lower, &kw) {
            score += INTENT_KEYWORD_SCORE;
        }
    }
    for phrase in &skill.intent_phrases {
        let phrase = phrase.trim().to_ascii_lowercase();
        if !phrase.is_empty() && lower.contains(&phrase) {
            score += INTENT_PHRASE_SCORE;
        }
    }
    for bonus in &skill.intent_bonus_keywords {
        let bonus = bonus.trim().to_ascii_lowercase();
        if bonus == "#" {
            // `#` alone is far too noisy (`#include`, `#[cfg(...)]`); only
            // count it when it reads as a PR/issue reference (e.g. `#123`).
            if issue_number_like(lower) {
                score += INTENT_BONUS_SCORE;
            }
        } else if !bonus.is_empty() && lower.contains(&bonus) {
            score += INTENT_BONUS_SCORE;
        }
    }
    let penalty = if skill.intent_penalty > 0 {
        skill.intent_penalty
    } else {
        DEFAULT_INTENT_PENALTY
    };
    for pk in &skill.intent_penalty_keywords {
        let pk = pk.trim().to_ascii_lowercase();
        if !pk.is_empty() && match_keyword(lower, &pk) {
            score = score.saturating_sub(penalty);
        }
    }
    for pp in &skill.intent_penalty_phrases {
        let pp = pp.trim().to_ascii_lowercase();
        if !pp.is_empty() && lower.contains(&pp) {
            score = score.saturating_sub(penalty);
        }
    }
    score
}

/// A single token (no internal whitespace) must match on word boundaries so a
/// short keyword like `gh` doesn't fire inside `though/through/rough`. Multiword
/// keywords/phrases are precise enough for substring matching.
fn match_keyword(text: &str, kw: &str) -> bool {
    if kw.is_empty() {
        return false;
    }
    if kw.contains(char::is_whitespace) {
        return text.contains(kw);
    }
    let mut start = 0usize;
    while let Some(rel) = text[start..].find(kw) {
        let i = start + rel;
        let before_ok = i == 0 || !text[..i].chars().next_back().is_some_and(is_word_char);
        let end = i + kw.len();
        let after_ok = end >= text.len() || !text[end..].chars().next().is_some_and(is_word_char);
        if before_ok && after_ok {
            return true;
        }
        start = i + kw.len();
        if start >= text.len() {
            break;
        }
    }
    false
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// True when text contains a `#` immediately followed by digits (PR/issue ref).
fn issue_number_like(text: &str) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len().saturating_sub(1)).any(|i| bytes[i] == b'#' && bytes[i + 1].is_ascii_digit())
}

fn generic_intent_score(lower: &str) -> i32 {
    if lower.len() < 8 {
        0
    } else {
        4
    }
}

/// Harness nudge when the model runs `gh` via `bash_run` without loading **gh-cli**.
pub fn nudge_if_gh_bash_without_gh_cli_skill(
    bash_commands: impl IntoIterator<Item = impl AsRef<str>>,
    loaded_skills: &HashSet<String>,
) -> Option<String> {
    if loaded_skills
        .iter()
        .any(|s| s.eq_ignore_ascii_case("gh-cli"))
    {
        return None;
    }
    for cmd in bash_commands {
        if bash_command_uses_gh_cli(cmd.as_ref()) {
            return Some(
                "This turn uses the GitHub CLI (`gh`) via **bash_run**, but **gh-cli** is not \
loaded. Call **skill_load** with `name: \"gh-cli\"` first. Follow gh-cli for auth checks, \
`--json`, and non-interactive flags (`GH_PROMPT_DISABLED=1`)."
                    .into(),
            );
        }
    }
    None
}

/// Harness nudge when the model runs `acli` via `bash_run` without loading **atlassian-cli**.
pub fn nudge_if_acli_bash_without_atlassian_cli_skill(
    bash_commands: impl IntoIterator<Item = impl AsRef<str>>,
    loaded_skills: &HashSet<String>,
) -> Option<String> {
    if loaded_skills
        .iter()
        .any(|s| s.eq_ignore_ascii_case("atlassian-cli"))
    {
        return None;
    }
    for cmd in bash_commands {
        if bash_command_uses_acli(cmd.as_ref()) {
            return Some(
                "This turn uses the Atlassian CLI (`acli`) via **bash_run**, but **atlassian-cli** \
is not loaded. Call **skill_load** with `name: \"atlassian-cli\"` first. Follow atlassian-cli \
for auth checks (`acli jira auth status`), `--json`, and non-interactive flags."
                    .into(),
            );
        }
    }
    None
}

/// Harness nudge when the model runs `slack` via `bash_run` without loading **slack-cli**.
pub fn nudge_if_slack_bash_without_slack_cli_skill(
    bash_commands: impl IntoIterator<Item = impl AsRef<str>>,
    loaded_skills: &HashSet<String>,
) -> Option<String> {
    if loaded_skills
        .iter()
        .any(|s| s.eq_ignore_ascii_case("slack-cli"))
    {
        return None;
    }
    for cmd in bash_commands {
        if bash_command_uses_slack(cmd.as_ref()) {
            return Some(
                "This turn uses the Slack CLI (`slack`) via **bash_run**, but **slack-cli** is not \
loaded. Call **skill_load** with `name: \"slack-cli\"` first. Follow slack-cli for auth \
(`slack auth list` / `api auth.test`), Web API tokens, and non-interactive flags."
                    .into(),
            );
        }
    }
    None
}

fn bash_command_uses_cli_token(command: &str, bin: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    let prefix = format!("{bin} ");
    let tab_prefix = format!("{bin}\t");
    let mid = format!(" {bin} ");
    for line in trimmed.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if line == bin || line.starts_with(&prefix) || line.contains(&mid) {
            return true;
        }
        if line.starts_with(&tab_prefix) {
            return true;
        }
        for sep in ["&&", "||", "|", ";"] {
            for part in line.split(sep) {
                let part = part.trim();
                if part == bin || part.starts_with(&prefix) {
                    return true;
                }
            }
        }
    }
    false
}

fn bash_command_uses_gh_cli(command: &str) -> bool {
    bash_command_uses_cli_token(command, "gh")
}

fn bash_command_uses_acli(command: &str) -> bool {
    bash_command_uses_cli_token(command, "acli")
}

fn bash_command_uses_slack(command: &str) -> bool {
    bash_command_uses_cli_token(command, "slack")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_registry() -> SkillRegistry {
        SkillRegistry::from_skills(vec![
            SkillSpec {
                name: "general-agent-tone".into(),
                description: "General agent tone".into(),
                body: "Be accurate".into(),
                argument_hint: String::new(),
                skill_refs: vec![],
                tool_refs: vec![],
                always_load: true,
                intent_keywords: vec![],
                intent_phrases: vec![],
                intent_bonus_keywords: vec![],
                intent_penalty_keywords: vec![],
                intent_penalty_phrases: vec![],
                intent_penalty: 0,
            },
            SkillSpec {
                name: "code-edit".into(),
                description: "Workspace coding workflow".into(),
                body: "Explore then patch".into(),
                argument_hint: String::new(),
                skill_refs: vec![],
                tool_refs: vec!["edit_file".into()],
                always_load: false,
                intent_keywords: vec!["fix".into(), "refactor".into(), "implement".into()],
                intent_phrases: vec![],
                intent_bonus_keywords: vec![],
                intent_penalty_keywords: vec![],
                intent_penalty_phrases: vec![],
                intent_penalty: 0,
            },
            SkillSpec {
                name: "gh-cli".into(),
                description: "GitHub CLI operations".into(),
                body: "Use gh via bash_run".into(),
                argument_hint: String::new(),
                skill_refs: vec![],
                tool_refs: vec!["bash_run".into()],
                always_load: false,
                intent_keywords: vec!["ci".into(), "fail".into(), "test".into(), "github".into()],
                intent_phrases: vec![],
                intent_bonus_keywords: vec!["pr".into(), "#".into()],
                intent_penalty_keywords: vec![],
                intent_penalty_phrases: vec![],
                intent_penalty: 0,
            },
            SkillSpec {
                name: "atlassian-cli".into(),
                description: "Atlassian CLI operations".into(),
                body: "Use acli via bash_run".into(),
                argument_hint: String::new(),
                skill_refs: vec![],
                tool_refs: vec!["bash_run".into()],
                always_load: false,
                intent_keywords: vec!["jira".into(), "atlassian".into(), "jql".into()],
                intent_phrases: vec!["work item".into()],
                intent_bonus_keywords: vec![],
                intent_penalty_keywords: vec![],
                intent_penalty_phrases: vec![],
                intent_penalty: 0,
            },
        ])
    }

    #[test]
    fn lazy_select_includes_intent_matched_skills() {
        let reg = sample_registry();
        let picked = reg.select_for_message("Why is CI failing on PR #42?", true);
        let names: Vec<_> = picked.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"general-agent-tone"));
        assert!(names.contains(&"gh-cli"));
        assert!(!names.contains(&"atlassian-cli"));
    }

    #[test]
    fn format_catalog_lists_name_and_description() {
        let reg = sample_registry();
        let cat = reg.format_catalog();
        assert!(cat.contains("**gh-cli**"));
        assert!(cat.contains("**atlassian-cli**"));
        assert!(cat.contains("skill_load"));
    }

    #[test]
    fn intent_select_always_plus_ci() {
        let reg = sample_registry();
        let picked = reg.select_for_message_by_intent("Why is CI failing on PR #42?");
        let names: Vec<_> = picked.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"general-agent-tone"));
        assert!(names.contains(&"gh-cli"));
        assert!(!names.contains(&"atlassian-cli"));
    }

    #[test]
    fn intent_select_atlassian() {
        let reg = sample_registry();
        let picked = reg.select_for_message_by_intent("Search Jira work items with JQL");
        let names: Vec<_> = picked.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"atlassian-cli"));
    }

    #[test]
    fn native_mode_loads_all() {
        let reg = sample_registry();
        assert_eq!(reg.select_for_message("hello", false).len(), 4);
    }

    #[test]
    fn intent_select_code_edit() {
        let reg = sample_registry();
        let picked = reg.select_for_message_by_intent("please fix and refactor this module");
        assert!(picked.iter().any(|s| s.name == "code-edit"));
    }

    #[test]
    fn intent_select_security_keyword() {
        let reg = SkillRegistry::from_skills(vec![SkillSpec {
            name: "gh-cli".into(),
            description: "github cli".into(),
            body: String::new(),
            argument_hint: String::new(),
            skill_refs: vec![],
            tool_refs: vec![],
            always_load: false,
            intent_keywords: vec!["dependabot".into(), "security".into()],
            intent_phrases: vec![],
            intent_bonus_keywords: vec![],
            intent_penalty_keywords: vec![],
            intent_penalty_phrases: vec![],
            intent_penalty: 0,
        }]);
        let picked = reg.select_for_message_by_intent("show dependabot vulnerabilities");
        assert!(picked.iter().any(|s| s.name == "gh-cli"));
    }

    #[test]
    fn short_intent_keyword_requires_word_boundary() {
        // `gh` must not fire inside larger English words, or C++/Rust tokens.
        let reg = SkillRegistry::from_skills(vec![SkillSpec {
            name: "gh-cli".into(),
            description: "gh cli".into(),
            body: String::new(),
            argument_hint: String::new(),
            skill_refs: vec![],
            tool_refs: vec![],
            always_load: false,
            intent_keywords: vec!["gh".into()],
            intent_phrases: vec![],
            intent_bonus_keywords: vec![],
            intent_penalty_keywords: vec![],
            intent_penalty_phrases: vec![],
            intent_penalty: 0,
        }]);

        for false_positive in [
            "though I checked the log",
            "through the codebase",
            "rough estimate",
            "use #include <vector>",
        ] {
            let picked = reg.select_for_message_by_intent(false_positive);
            assert!(
                picked.iter().all(|s| s.name != "gh-cli"),
                "'{false_positive}' must not trigger gh-cli"
            );
        }

        // Standalone `gh` still routes.
        let picked = reg.select_for_message_by_intent("gh pr list");
        assert!(picked.iter().any(|s| s.name == "gh-cli"));
    }

    #[test]
    fn hash_bonus_only_counts_issue_references() {
        // `#` bonus must not fire for `#include` / `#[cfg]` / `#!`.
        let reg = SkillRegistry::from_skills(vec![SkillSpec {
            name: "gh-cli".into(),
            description: "gh cli".into(),
            body: String::new(),
            argument_hint: String::new(),
            skill_refs: vec![],
            tool_refs: vec![],
            always_load: false,
            intent_keywords: vec![],
            intent_phrases: vec![],
            intent_bonus_keywords: vec!["pr".into(), "#".into()],
            intent_penalty_keywords: vec![],
            intent_penalty_phrases: vec![],
            intent_penalty: 0,
        }]);
        for not_an_issue in [
            "fix the #include",
            "why the #[cfg(test)]",
            "shebang #!/bin/sh",
        ] {
            let picked = reg.select_for_message_by_intent(not_an_issue);
            assert!(
                picked.iter().all(|s| s.name != "gh-cli"),
                "'{not_an_issue}' must not trigger gh-cli via #"
            );
        }
        let picked = reg.select_for_message_by_intent("check PR #1234");
        assert!(picked.iter().any(|s| s.name == "gh-cli"));
    }

    #[test]
    fn multiword_phrase_matches_mid_string() {
        let reg = SkillRegistry::from_skills(vec![SkillSpec {
            name: "atlassian-cli".into(),
            description: "atlassian".into(),
            body: String::new(),
            argument_hint: String::new(),
            skill_refs: vec![],
            tool_refs: vec![],
            always_load: false,
            intent_keywords: vec![],
            intent_phrases: vec!["work item".into()],
            intent_bonus_keywords: vec![],
            intent_penalty_keywords: vec![],
            intent_penalty_phrases: vec![],
            intent_penalty: 0,
        }]);
        let picked = reg.select_for_message_by_intent("show the work item board");
        assert!(picked.iter().any(|s| s.name == "atlassian-cli"));
    }

    #[test]
    fn intent_branch_health_penalizes_pr_questions() {
        let reg = SkillRegistry::from_skills(vec![SkillSpec {
            name: "branch-health".into(),
            description: "Branch CI health rollup".into(),
            body: String::new(),
            argument_hint: String::new(),
            skill_refs: vec![],
            tool_refs: vec!["bash_run".into()],
            always_load: false,
            intent_keywords: vec!["ci".into(), "branch".into(), "health".into(), "main".into()],
            intent_phrases: vec!["branch ci health".into()],
            intent_bonus_keywords: vec![],
            intent_penalty_keywords: vec!["pr".into(), "#".into()],
            intent_penalty_phrases: vec![],
            intent_penalty: 4,
        }]);
        let picked = reg.select_for_message_by_intent("Why is CI failing on PR #42?");
        assert!(!picked.iter().any(|s| s.name == "branch-health"));
        let branch = reg.select_for_message_by_intent("How is main branch CI health?");
        assert!(branch.iter().any(|s| s.name == "branch-health"));
    }

    #[test]
    fn merge_skills_adds_unlisted_skills_without_duplicates() {
        // The chat prompt lists general-agent-tone + gh-cli; a directory scan
        // finds those PLUS code-edit (which the prompt doesn't list). The merge
        // should include code-edit without duplicating the two already present.
        let prompt_skills = vec![
            SkillSpec {
                name: "general-agent-tone".into(),
                description: "tone".into(),
                ..Default::default()
            },
            SkillSpec {
                name: "gh-cli".into(),
                description: "gh".into(),
                ..Default::default()
            },
        ];
        let scanned = vec![
            SkillSpec {
                name: "general-agent-tone".into(),
                description: "tone".into(),
                ..Default::default()
            },
            SkillSpec {
                name: "code-edit".into(),
                description: "edit".into(),
                ..Default::default()
            },
        ];
        let mut merged = prompt_skills;
        merge_skills(&mut merged, scanned);
        let names: Vec<_> = merged.iter().map(|s| s.name.clone()).collect();
        assert!(names.contains(&"general-agent-tone".to_string()));
        assert!(names.contains(&"gh-cli".to_string()));
        assert!(
            names.contains(&"code-edit".to_string()),
            "code-edit must be merged in"
        );
        // No duplicates.
        assert_eq!(
            merged
                .iter()
                .filter(|s| s.name == "general-agent-tone")
                .count(),
            1
        );
    }

    #[test]
    fn bash_command_uses_acli_detects_common_forms() {
        assert!(bash_command_uses_acli(
            "acli jira workitem search --jql 'project = TEAM'"
        ));
        assert!(bash_command_uses_acli("echo hi && acli jira auth status"));
        assert!(bash_command_uses_acli("acli jira project list | head"));
        assert!(bash_command_uses_acli("acli\tjira auth status"));
        assert!(!bash_command_uses_acli("# acli jira auth status"));
        assert!(!bash_command_uses_acli("echo 'no-cli-here'"));
        assert!(!bash_command_uses_acli("gh pr list"));
        assert!(!bash_command_uses_acli(""));
    }

    #[test]
    fn nudge_acli_requires_atlassian_cli_skill() {
        let empty = HashSet::new();
        let nudge = nudge_if_acli_bash_without_atlassian_cli_skill(
            ["acli jira workitem view --key TEAM-1"],
            &empty,
        );
        assert!(nudge.is_some());
        assert!(nudge.unwrap().contains("atlassian-cli"));

        let mut loaded = HashSet::new();
        loaded.insert("atlassian-cli".into());
        assert!(
            nudge_if_acli_bash_without_atlassian_cli_skill(["acli jira auth status"], &loaded,)
                .is_none()
        );

        assert!(nudge_if_acli_bash_without_atlassian_cli_skill(["ls -la"], &empty).is_none());
    }

    #[test]
    fn nudge_gh_still_requires_gh_cli_skill() {
        let empty = HashSet::new();
        let nudge = nudge_if_gh_bash_without_gh_cli_skill(["gh pr list"], &empty);
        assert!(nudge.is_some());
        assert!(nudge.unwrap().contains("gh-cli"));

        let mut loaded = HashSet::new();
        loaded.insert("gh-cli".into());
        assert!(nudge_if_gh_bash_without_gh_cli_skill(["gh auth status"], &loaded).is_none());
    }

    #[test]
    fn bash_command_uses_slack_detects_common_forms() {
        assert!(bash_command_uses_slack("slack api auth.test"));
        assert!(bash_command_uses_slack("echo hi && slack auth list"));
        assert!(bash_command_uses_slack(
            "slack --no-color api conversations.list | head"
        ));
        assert!(bash_command_uses_slack("slack\tauth list"));
        assert!(!bash_command_uses_slack("# slack api auth.test"));
        assert!(!bash_command_uses_slack("echo 'no-cli-here'"));
        assert!(!bash_command_uses_slack("gh pr list"));
        assert!(!bash_command_uses_slack(""));
    }

    #[test]
    fn nudge_slack_requires_slack_cli_skill() {
        let empty = HashSet::new();
        let nudge = nudge_if_slack_bash_without_slack_cli_skill(
            ["slack api chat.postMessage channel=C1 text=hi"],
            &empty,
        );
        assert!(nudge.is_some());
        assert!(nudge.unwrap().contains("slack-cli"));

        let mut loaded = HashSet::new();
        loaded.insert("slack-cli".into());
        assert!(
            nudge_if_slack_bash_without_slack_cli_skill(["slack auth list"], &loaded).is_none()
        );

        assert!(nudge_if_slack_bash_without_slack_cli_skill(["ls -la"], &empty).is_none());
    }
}
