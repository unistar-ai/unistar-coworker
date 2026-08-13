use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{CoworkerError, Result};

#[derive(Debug, Clone, Default)]
pub struct MarkdownSpec {
    pub name: String,
    pub description: String,
    pub body: String,
    /// Frontmatter `argument-hint` — shown in the skill preview as a usage cue.
    pub argument_hint: String,
    /// Technique skill names from frontmatter `skills:` (prompt files only).
    pub skill_refs: Vec<String>,
    /// Native/MCP tool names from frontmatter `tools:` (skills only).
    pub tool_refs: Vec<String>,
    /// When `always: true` in SKILL.md frontmatter (used by intent routing tests).
    #[allow(dead_code)]
    pub always_load: bool,
    /// Lazy routing: substring triggers in the user message (skills only; used in tests).
    #[allow(dead_code)]
    pub intent_keywords: Vec<String>,
    /// Lazy routing: multi-word phrase triggers (skills only).
    pub intent_phrases: Vec<String>,
    /// Extra score when these substrings appear.
    pub intent_bonus_keywords: Vec<String>,
    /// Subtract `intent_penalty` when any of these appear.
    #[allow(dead_code)]
    pub intent_penalty_keywords: Vec<String>,
    /// Subtract `intent_penalty` when any phrase appears.
    #[allow(dead_code)]
    pub intent_penalty_phrases: Vec<String>,
    /// Points subtracted on penalty keyword/phrase hit (default 6 in routing).
    #[allow(dead_code)]
    pub intent_penalty: i32,
}

pub type PromptSpec = MarkdownSpec;
pub type SkillSpec = MarkdownSpec;

#[derive(Debug, Default, Deserialize)]
struct SpecFrontmatter {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default, rename = "argument-hint")]
    argument_hint: String,
    #[serde(default)]
    skills: Vec<String>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    always: bool,
    #[serde(default)]
    intent_keywords: Vec<String>,
    #[serde(default)]
    intent_phrases: Vec<String>,
    #[serde(default)]
    intent_bonus_keywords: Vec<String>,
    #[serde(default)]
    intent_penalty_keywords: Vec<String>,
    #[serde(default)]
    intent_penalty_phrases: Vec<String>,
    #[serde(default)]
    intent_penalty: i32,
}

/// Skill body for prompts and skill_load — omit tool-chain playbooks.
pub fn skill_body_for_prompt(body: &str) -> String {
    let marker = "## Tool chains";
    let Some(start) = body.find(marker) else {
        return body.trim().to_string();
    };
    let rest = &body[start + marker.len()..];
    let end = rest
        .find("\n## ")
        .map(|i| start + marker.len() + i)
        .unwrap_or(body.len());
    format!("{}{}", &body[..start], &body[end..])
        .trim()
        .to_string()
}

pub fn load_skill(path: impl AsRef<Path>) -> Result<SkillSpec> {
    load_markdown_spec(path)
}

pub fn load_prompt(path: impl AsRef<Path>) -> Result<PromptSpec> {
    let path = path.as_ref();
    if super::embedded_prompts::is_bundled_chat_prompt(path) {
        // Prefer the on-disk prompt so edits take effect without recompiling
        // (enables hot reload via SIGHUP / POST /api/reload); fall back to the
        // embedded copy when the file is missing.
        if let Ok(raw) = std::fs::read_to_string(crate::repo::resolve_repo_path(path)) {
            return parse_markdown_spec(&raw);
        }
        return parse_markdown_spec(super::embedded_prompts::CHAT_MD);
    }
    load_markdown_spec(path)
}

pub fn load_markdown_spec(path: impl AsRef<Path>) -> Result<MarkdownSpec> {
    let path = path.as_ref();
    let resolved = crate::repo::resolve_repo_path(path);
    let raw = std::fs::read_to_string(&resolved)
        .map_err(|e| CoworkerError::Workflow(format!("read spec {}: {e}", path.display())))?;
    parse_markdown_spec(&raw)
}

pub fn parse_markdown_spec(raw: &str) -> Result<MarkdownSpec> {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with("---") {
        return Ok(empty_markdown_spec(raw.to_string()));
    }

    let rest = trimmed.strip_prefix("---").unwrap_or(trimmed).trim_start();
    let Some((front, body)) = rest.split_once("\n---") else {
        return Ok(empty_markdown_spec(raw.to_string()));
    };

    let meta: SpecFrontmatter = match serde_yaml::from_str(front.trim()) {
        Ok(meta) => meta,
        Err(e) => {
            // A malformed frontmatter silently degrading to an unnamed skill
            // destroys intent routing and the catalog; surface it instead.
            tracing::warn!(
                error = %e,
                front_start = ?front.trim().chars().take(80).collect::<String>(),
                "skill frontmatter failed to parse; skill metadata will be empty"
            );
            SpecFrontmatter::default()
        }
    };

    Ok(MarkdownSpec {
        name: meta.name,
        description: meta.description,
        argument_hint: meta.argument_hint,
        body: body.trim_start_matches('\n').trim().to_string(),
        skill_refs: meta.skills,
        tool_refs: meta.tools,
        always_load: meta.always,
        intent_keywords: meta.intent_keywords,
        intent_phrases: meta.intent_phrases,
        intent_bonus_keywords: meta.intent_bonus_keywords,
        intent_penalty_keywords: meta.intent_penalty_keywords,
        intent_penalty_phrases: meta.intent_penalty_phrases,
        intent_penalty: meta.intent_penalty,
    })
}

fn empty_markdown_spec(body: String) -> MarkdownSpec {
    MarkdownSpec {
        name: String::new(),
        description: String::new(),
        argument_hint: String::new(),
        body,
        skill_refs: Vec::new(),
        tool_refs: Vec::new(),
        always_load: false,
        intent_keywords: Vec::new(),
        intent_phrases: Vec::new(),
        intent_bonus_keywords: Vec::new(),
        intent_penalty_keywords: Vec::new(),
        intent_penalty_phrases: Vec::new(),
        intent_penalty: 0,
    }
}

pub fn resolve_skill_ref(name: &str) -> PathBuf {
    let trimmed = name.trim().trim_end_matches(".md");
    if trimmed.contains('/') {
        if trimmed.ends_with("SKILL.md") {
            PathBuf::from(trimmed)
        } else {
            PathBuf::from(format!("{trimmed}/SKILL.md"))
        }
    } else {
        PathBuf::from(format!("skills/{trimmed}/SKILL.md"))
    }
}

pub fn load_skills(paths: &[PathBuf]) -> Result<Vec<SkillSpec>> {
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        match load_skill(p.as_path()) {
            Ok(spec) => out.push(spec),
            Err(e) => {
                // Tolerant: a missing/unreadable skill (e.g. packaged deploy
                // without the repo skills/ tree) must not take the whole chat
                // session down — skip with a warning instead.
                tracing::warn!(
                    error = %e,
                    path = %p.display(),
                    "skipping unreadable skill"
                );
            }
        }
    }
    Ok(out)
}

pub fn load_skills_from_refs(refs: &[String]) -> Result<Vec<SkillSpec>> {
    refs.iter()
        .map(|r| load_skill(resolve_skill_ref(r)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter() {
        let raw = "---\nname: daily-work\ndescription: triage\n---\n\n# Body\n";
        let s = parse_markdown_spec(raw).unwrap();
        assert_eq!(s.name, "daily-work");
        assert_eq!(s.description, "triage");
        assert!(s.body.contains("# Body"));
    }

    #[test]
    fn parses_skills_array_in_frontmatter() {
        let raw = "---\nname: daily-work\nskills: [gh-cli, code-edit]\n---\n\nBody\n";
        let s = parse_markdown_spec(raw).unwrap();
        assert_eq!(s.skill_refs, vec!["gh-cli", "code-edit"]);
    }

    #[test]
    fn parses_tools_and_always_in_frontmatter() {
        let raw =
            "---\nname: code-edit\nalways: false\ntools: [read_file, edit_file]\n---\n\nBody\n";
        let s = parse_markdown_spec(raw).unwrap();
        assert_eq!(s.tool_refs, vec!["read_file", "edit_file"]);
        assert!(!s.always_load);
    }

    #[test]
    fn parses_always_load_skill() {
        let raw = "---\nname: general-agent-tone\nalways: true\n---\n\nBody\n";
        let s = parse_markdown_spec(raw).unwrap();
        assert!(s.always_load);
    }

    #[test]
    fn parses_intent_metadata_in_frontmatter() {
        let raw = "---\nname: ci-triage\nintent_keywords: [ci, fail]\nintent_phrases: [why is ci]\nintent_bonus_keywords: [pr]\nintent_penalty_keywords: [draft]\nintent_penalty: 4\n---\n\nBody\n";
        let s = parse_markdown_spec(raw).unwrap();
        assert_eq!(s.intent_keywords, vec!["ci", "fail"]);
        assert_eq!(s.intent_phrases, vec!["why is ci"]);
        assert_eq!(s.intent_bonus_keywords, vec!["pr"]);
        assert_eq!(s.intent_penalty_keywords, vec!["draft"]);
        assert_eq!(s.intent_penalty, 4);
    }

    #[test]
    fn parses_my_prs_frontmatter_with_multiword_intent_phrases() {
        // Reproduces the my-prs SKILL.md frontmatter: intent_phrases with
        // multiple comma-separated multi-word phrases in a YAML flow sequence.
        let raw = "---\n\
name: my-prs\n\
description: \"Author-focused open PR status\"\n\
argument-hint: \"Author filter or repo\"\n\
intent_phrases: [my pr, my open, my pull, assigned to me, what do i need]\n\
intent_bonus_keywords: [\"@me\"]\n\
tools:\n\
  - pr_list_open\n\
  - pr_get_status_batch\n\
---\n\n\
# My PRs\n";
        let s = parse_markdown_spec(raw).unwrap();
        assert_eq!(s.name, "my-prs");
        assert_eq!(s.argument_hint, "Author filter or repo");
        assert_eq!(
            s.intent_phrases,
            vec![
                "my pr",
                "my open",
                "my pull",
                "assigned to me",
                "what do i need"
            ]
        );
        assert_eq!(s.intent_bonus_keywords, vec!["@me"]);
        assert_eq!(s.tool_refs, vec!["pr_list_open", "pr_get_status_batch"]);
    }

    #[test]
    fn resolve_skill_ref_short_name() {
        assert_eq!(
            resolve_skill_ref("gh-cli"),
            PathBuf::from("skills/gh-cli/SKILL.md")
        );
    }

    #[test]
    fn load_bundled_chat_prompt_without_file_on_disk() {
        let spec = load_prompt("prompts/chat.md").unwrap();
        assert_eq!(spec.name, "chat");
        assert!(spec.body.contains("Chat system prompt"));
    }

    #[test]
    fn skill_body_for_prompt_strips_tool_chains() {
        let body = "## Tool chains\n| a | b |\n\n## Verdicts\n- flaky";
        let out = skill_body_for_prompt(body);
        assert!(!out.contains("Tool chains"));
        assert!(out.contains("Verdicts"));
    }
}
