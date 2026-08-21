//! LLM-reviewed local shell commands for chat (`bash_run`).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time;

use crate::agent::context::truncate_chars;
use crate::agent::harness_errors::{
    bash_preflight_envelope, bash_validation_envelope, review_gate_parse_envelope,
};
use crate::agent::review_gate::ReviewGateOutcome;
use crate::config::BashToolConfig;
use crate::error::{CoworkerError, Result};
use crate::llm::LlmClient;

pub const BASH_RUN_TOOL: &str = "bash_run";

const BASH_REVIEW_PROMPT: &str = include_str!("../../../../prompts/bash-review.md");
const BASH_REVIEW_MAX_TOKENS: u32 = 1024;
pub(crate) const REVIEW_JSON_RETRY_SUFFIX: &str = "\n\nCRITICAL: Your previous reply was not parseable. Output ONLY one JSON object matching the schema. No markdown fences, no commentary before or after.";
const MAX_COMMAND_LINES: usize = 200;
const MAX_COMMAND_CHARS: usize = 32_768;
/// Hard ceiling for `chat.bash.timeout_secs` and per-call `timeout_secs` (30 minutes).
const MAX_BASH_TIMEOUT_SECS: u64 = 1_800;

pub fn is_bash_tool(name: &str) -> bool {
    name == BASH_RUN_TOOL
}

/// Non-zero exit code in formatted `bash_run` output counts as tool failure.
pub fn output_indicates_failure(output: &str) -> bool {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("exit: ") {
            let code = rest.split_whitespace().next().unwrap_or("?");
            return code != "0";
        }
    }
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct BashCriticalIssue {
    #[serde(default)]
    pub line_number: u32,
    #[serde(default)]
    pub code_snippet: String,
    #[serde(default)]
    pub risk_type: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct BashCommandReview {
    pub verdict: String,
    #[serde(default)]
    pub reason_code: String,
    #[serde(default)]
    pub critical_issues: Vec<BashCriticalIssue>,
    #[serde(default)]
    pub suggestions: Vec<String>,
    /// Raw LLM review response when JSON was incomplete/unparseable (not from model schema).
    #[serde(default, skip)]
    pub raw_output: Option<String>,
}

/// Cap for persisted/debug review raw bodies (approval description + `_review_raw` arg).
pub const REVIEW_RAW_OUTPUT_CHARS: usize = 12_000;

/// Marker separating the human-readable rejection summary from the raw review body.
pub const SAFETY_REVIEW_RAW_MARKER: &str = "--- safety_review_raw ---";

impl BashCommandReview {
    pub fn is_approved(&self) -> bool {
        self.verdict.eq_ignore_ascii_case("APPROVE")
    }

    pub fn with_raw_output(mut self, raw: impl Into<String>) -> Self {
        let raw = truncate_chars(raw.into().trim(), REVIEW_RAW_OUTPUT_CHARS);
        if !raw.is_empty() {
            self.raw_output = Some(raw);
        }
        self
    }
}

pub fn bash_review_response_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "verdict": {
                "type": "string",
                "enum": ["APPROVE", "REJECT"]
            },
            "reason_code": {
                "type": "string",
                "enum": ["SUCCESS", "RISK_FOUND"]
            },
            "critical_issues": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "line_number": { "type": "integer" },
                        "code_snippet": { "type": "string" },
                        "risk_type": {
                            "type": "string",
                            "enum": [
                                "HIGH_RISK_COMMAND",
                                "AI_HALLUCINATION",
                                "MISSING_ERROR_HANDLING",
                                "SECURITY_VULNERABILITY"
                            ]
                        },
                        "description": { "type": "string" }
                    },
                    "required": ["line_number", "code_snippet", "risk_type", "description"],
                    "additionalProperties": false
                }
            },
            "suggestions": {
                "type": "array",
                "items": { "type": "string" }
            }
        },
        "required": ["verdict", "reason_code", "critical_issues", "suggestions"],
        "additionalProperties": false
    })
}

/// Run `command` after built-in LLM safety review (reject → caller may queue human approval).
pub async fn execute_bash_tool(
    config: &BashToolConfig,
    llm: &LlmClient,
    workspace: &Path,
    args: &Value,
) -> Result<ReviewGateOutcome> {
    let command = extract_command(args)?;
    let cwd = args.get("cwd").and_then(|v| v.as_str());
    let timeout_secs = resolve_bash_timeout_secs(config, args);

    validate_command(command).map_err(|e| validation_err(e, Some(command)))?;
    if let Some(env) = bash_preflight_envelope(command) {
        return Err(CoworkerError::Workflow(env.format_tool_error_body()));
    }
    let review = review_command(llm, command).await?;
    if !review.is_approved() {
        return Ok(ReviewGateOutcome::LlmRejected(review));
    }

    Ok(ReviewGateOutcome::Executed(
        run_bash_command(
            config,
            workspace,
            command,
            cwd,
            timeout_secs,
            &review.reason_code,
        )
        .await?,
    ))
}

/// Run after human approval — skips LLM review (preflight already passed before queueing).
pub async fn execute_bash_approved(
    config: &BashToolConfig,
    workspace: &Path,
    args: &Value,
) -> Result<String> {
    let command = extract_command(args)?;
    let cwd = args.get("cwd").and_then(|v| v.as_str());
    let timeout_secs = resolve_bash_timeout_secs(config, args);
    validate_command(command).map_err(|e| validation_err(e, Some(command)))?;
    let mut out = run_bash_command(
        config,
        workspace,
        command,
        cwd,
        timeout_secs,
        "HUMAN_APPROVE",
    )
    .await?;
    if !out.starts_with("review:") {
        out = format!("review: HUMAN_APPROVE\n{out}");
    }
    Ok(out)
}

fn extract_command(args: &Value) -> Result<&str> {
    args.get("command")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CoworkerError::Workflow("bash_run needs non-empty command".into()))
}

/// Prefer per-call `timeout_secs`, else `chat.bash.timeout_secs`; clamp to 1..=1800.
fn resolve_bash_timeout_secs(config: &BashToolConfig, args: &Value) -> u64 {
    let requested = args
        .get("timeout_secs")
        .and_then(parse_positive_secs)
        .unwrap_or(config.timeout_secs);
    requested.clamp(1, MAX_BASH_TIMEOUT_SECS)
}

fn parse_positive_secs(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn validation_err(e: CoworkerError, command: Option<&str>) -> CoworkerError {
    match e {
        CoworkerError::Workflow(msg) => CoworkerError::Workflow(
            bash_validation_envelope(&msg, command).format_tool_error_body(),
        ),
        other => other,
    }
}

async fn run_bash_command(
    config: &BashToolConfig,
    workspace: &Path,
    command: &str,
    cwd: Option<&str>,
    timeout_secs: u64,
    review_reason: &str,
) -> Result<String> {
    let workdir =
        resolve_cwd_in_workspace(workspace, cwd).map_err(|e| validation_err(e, Some(command)))?;
    let script_body = normalize_command_text(command);

    let started = std::time::Instant::now();
    let output = run_command_with_timeout(&script_body, &workdir, timeout_secs, command).await?;
    let elapsed_ms = started.elapsed().as_millis();
    let review = BashCommandReview {
        verdict: "APPROVE".into(),
        reason_code: review_reason.into(),
        critical_issues: vec![],
        suggestions: vec![],
        raw_output: None,
    };
    Ok(format_output(
        command,
        &review,
        &workdir,
        output,
        elapsed_ms,
        config.max_output_chars,
    ))
}

async fn review_command(llm: &LlmClient, command: &str) -> Result<BashCommandReview> {
    let schema = bash_review_response_schema();
    run_gated_llm_review(BASH_RUN_TOOL, BASH_REVIEW_PROMPT, |prompt| {
        let schema = schema.clone();
        async move {
            llm.review_bash_command_json(&prompt, command, &schema, BASH_REVIEW_MAX_TOKENS)
                .await
        }
    })
    .await
}

/// True when the review is a harness meta-reject (parse salvage / incomplete), not a
/// real model risk verdict — these should be retried once before human approval.
pub(crate) fn review_is_unparseable_meta(review: &BashCommandReview) -> bool {
    review.critical_issues.iter().any(|i| {
        let rt = i.risk_type.trim();
        rt.eq_ignore_ascii_case("REVIEW_UNPARSEABLE")
            || rt.eq_ignore_ascii_case("REVIEW_INCOMPLETE")
    })
}

/// Run the safety-review LLM once; on unparseable / incomplete output, retry **once**
/// with a JSON-only nudge; only then escalate to human approval.
pub(crate) async fn run_gated_llm_review<F, Fut>(
    tool_name: &str,
    prompt: &str,
    mut fetch: F,
) -> Result<BashCommandReview>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let mut last_raw = fetch(prompt.to_string()).await?;
    match parse_bash_review_response_for_tool(&last_raw, tool_name) {
        Ok(review) if !review_is_unparseable_meta(&review) => return Ok(review),
        Ok(_) => {
            tracing::warn!(
                tool = tool_name,
                "safety review incomplete/unparseable; retrying once"
            );
        }
        Err(e) => {
            tracing::warn!(
                tool = tool_name,
                error = %e,
                "safety review JSON parse failed; retrying once"
            );
        }
    }

    let retry_prompt = format!("{prompt}{REVIEW_JSON_RETRY_SUFFIX}");
    last_raw = fetch(retry_prompt).await?;
    match parse_bash_review_response_for_tool(&last_raw, tool_name) {
        Ok(review) if !review_is_unparseable_meta(&review) => Ok(review),
        Ok(_) | Err(_) => {
            tracing::warn!(
                tool = tool_name,
                "safety review still incomplete after retry; escalating for human approval"
            );
            Ok(review_gate_unparseable_as_reject(&last_raw))
        }
    }
}

pub fn parse_bash_review_response_for_tool(
    content: &str,
    tool_name: &str,
) -> Result<BashCommandReview> {
    let mut candidates = review_json_candidates(content);
    for derived in derive_review_candidates_from_arrays(content) {
        if !candidates.contains(&derived) {
            candidates.push(derived);
        }
    }
    for candidate in &candidates {
        if let Ok(review) = serde_json::from_str::<BashCommandReview>(candidate) {
            return Ok(review);
        }
    }
    // Salvage truncated / quote-broken JSON when verdict is still visible.
    if let Some(review) = salvage_partial_review_json(content) {
        return Ok(review);
    }
    let trimmed = content.trim();
    Err(CoworkerError::Workflow(
        review_gate_parse_envelope(tool_name, &truncate_chars(trimmed, 400))
            .format_tool_error_body(),
    ))
}

/// When review JSON cannot be parsed, treat as REJECT so chat queues human approval.
///
/// Never put raw JSON fragments into user-facing `description` — the approval UI
/// joins issues with separators and would otherwise dump garbage into Suggestions.
pub fn review_gate_unparseable_as_reject(raw: &str) -> BashCommandReview {
    if let Some(review) = salvage_partial_review_json(raw) {
        if !review.is_approved() {
            return review.with_raw_output(raw);
        }
    }
    // Even without a clear verdict, prefer salvaged issue/suggestion text over a
    // "Fragment: {…}" dump that breaks the approval Reason UI.
    let mut issues = salvage_critical_issues(raw);
    let mut suggestions = salvage_string_array_field(raw, "suggestions");
    if issues.is_empty() {
        let saw_reject = raw.to_ascii_lowercase().contains("\"verdict\"")
            && raw.to_ascii_lowercase().contains("reject");
        issues.push(BashCriticalIssue {
            line_number: 1,
            code_snippet: String::new(),
            // Meta label — harness must not attach curl/sudo SECURITY tips.
            risk_type: "REVIEW_UNPARSEABLE".into(),
            description: if saw_reject {
                "Safety review returned REJECT but the response was incomplete — confirm carefully before approving."
                    .into()
            } else {
                "Safety review output was incomplete; escalated for human approval — confirm carefully before approving."
                    .into()
            },
        });
    }
    if suggestions.is_empty() {
        suggestions = vec![
            "Confirm the command/payload carefully before approving.".into(),
            "If unsafe, deny and ask for a simpler command.".into(),
        ];
    }
    tracing::warn!(
        fragment = %truncate_chars(raw.trim(), 500),
        "review gate unparseable; escalating as REJECT (raw retained for approval UI)"
    );
    let review = BashCommandReview {
        verdict: "REJECT".into(),
        reason_code: "RISK_FOUND".into(),
        critical_issues: issues,
        suggestions,
        raw_output: None,
    };
    if review_raw_is_diagnostic(raw) {
        review.with_raw_output(raw)
    } else {
        review
    }
}

/// Raw dumps only help the approval UI when they carry diagnostic signal.
/// Degenerate model output — bare numbers (`[1]`, `[1.0, 0.0, …]`), empty arrays,
/// scalars — and echoes of our own review request (`[{"role":"user",…}]`) are
/// noise: showing them as "Safety review raw" tells the reviewer nothing (and the
/// echo leaks our internal prompt back into the UI).
fn review_raw_is_diagnostic(raw: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
        return true; // prose / broken JSON — exactly what the raw view is for
    };
    match v {
        serde_json::Value::Array(items) => {
            if items.is_empty() || items.iter().all(|i| i.is_number()) {
                return false;
            }
            let echoed_request = items.iter().all(|i| {
                i.as_object()
                    .map(|o| !o.is_empty() && o.keys().all(|k| k == "role" || k == "content"))
                    .unwrap_or(false)
            });
            !echoed_request
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            false
        }
        _ => true,
    }
}

/// Best-effort recovery when the model embeds unescaped quotes/`{` inside code_snippet.
fn salvage_partial_review_json(content: &str) -> Option<BashCommandReview> {
    let lower = content.to_ascii_lowercase();
    let verdict = if lower.contains("\"verdict\"") && regex_field_is(&lower, "verdict", "reject") {
        "REJECT"
    } else if lower.contains("\"verdict\"") && regex_field_is(&lower, "verdict", "approve") {
        "APPROVE"
    } else {
        return None;
    };
    // Never salvage APPROVE from broken JSON — only REJECT (fail closed).
    if verdict == "APPROVE" {
        return None;
    }
    let reason_code = if regex_field_is(&lower, "reason_code", "success") {
        "SUCCESS"
    } else {
        "RISK_FOUND"
    };
    let mut issues = salvage_critical_issues(content);
    if issues.is_empty() {
        let description = extract_json_string_field(content, "description")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                "Safety review rejected this action (JSON body was truncated or invalid)."
                    .to_string()
            });
        let risk_type = extract_json_string_field(content, "risk_type")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "REVIEW_UNPARSEABLE".into());
        issues.push(BashCriticalIssue {
            line_number: 1,
            code_snippet: String::new(),
            risk_type,
            description,
        });
    }
    let mut suggestions = salvage_string_array_field(content, "suggestions");
    if suggestions.is_empty() {
        suggestions.push("Confirm carefully before approving — review JSON was incomplete.".into());
    }
    Some(BashCommandReview {
        verdict: verdict.into(),
        reason_code: reason_code.into(),
        critical_issues: issues,
        suggestions,
        raw_output: None,
    })
}

/// Pull `critical_issues` entries from truncated/broken review JSON.
fn salvage_critical_issues(content: &str) -> Vec<BashCriticalIssue> {
    let mut issues = Vec::new();
    let mut search_from = 0usize;
    while search_from < content.len() {
        let Some(rel) = content[search_from..].find('{') else {
            break;
        };
        let brace = search_from + rel;
        let Some(obj) = extract_balanced_json_object(&content[brace..]) else {
            // Unbalanced — try field extraction from the remaining tail once.
            if let Some(issue) = salvage_issue_fields(&content[brace..]) {
                if !issue.description.trim().is_empty() {
                    issues.push(issue);
                }
            }
            break;
        };
        let lower = obj.to_ascii_lowercase();
        let looks_like_issue = lower.contains("\"risk_type\"")
            || (lower.contains("\"description\"") && lower.contains("\"code_snippet\""));
        let looks_like_review = lower.contains("\"verdict\"");
        if looks_like_review && obj.len() >= 2 {
            // Nested critical_issues live inside the top-level review object.
            issues.extend(salvage_critical_issues(&obj[1..obj.len() - 1]));
        } else if looks_like_issue {
            if let Some(issue) = salvage_issue_fields(&obj) {
                if !issue.description.trim().is_empty() {
                    issues.push(issue);
                }
            }
        }
        search_from = brace + obj.len();
    }
    issues
}

fn salvage_issue_fields(obj: &str) -> Option<BashCriticalIssue> {
    let risk_type = extract_json_string_field(obj, "risk_type").unwrap_or_default();
    let description = extract_json_string_field(obj, "description").unwrap_or_default();
    let code_snippet = extract_json_string_field(obj, "code_snippet").unwrap_or_default();
    if risk_type.is_empty() && description.is_empty() && code_snippet.is_empty() {
        return None;
    }
    Some(BashCriticalIssue {
        line_number: 1,
        code_snippet,
        risk_type: if risk_type.is_empty() {
            "REVIEW_UNPARSEABLE".into()
        } else {
            risk_type
        },
        description: if description.is_empty() {
            "Review flagged a risk — see COMMAND above.".into()
        } else {
            description
        },
    })
}

fn salvage_string_array_field(content: &str, field: &str) -> Vec<String> {
    let key = format!("\"{field}\"");
    let Some(idx) = content.find(&key) else {
        return Vec::new();
    };
    let after = content[idx + key.len()..].trim_start();
    let after = after.strip_prefix(':').unwrap_or(after).trim_start();
    let Some(rest) = after.strip_prefix('[') else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut chars = rest.chars().peekable();
    loop {
        while matches!(chars.peek(), Some(c) if c.is_whitespace() || *c == ',') {
            chars.next();
        }
        match chars.peek() {
            Some(']') | None => break,
            Some('"') => {
                chars.next();
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => match chars.next() {
                            Some('n') => s.push('\n'),
                            Some('t') => s.push('\t'),
                            Some('r') => s.push('\r'),
                            Some('"') => s.push('"'),
                            Some('\\') => s.push('\\'),
                            Some('u') => {
                                let hex: String = (0..4).filter_map(|_| chars.next()).collect();
                                if let Ok(code) = u32::from_str_radix(&hex, 16) {
                                    if let Some(ch) = char::from_u32(code) {
                                        s.push(ch);
                                        continue;
                                    }
                                }
                                s.push('u');
                                s.push_str(&hex);
                            }
                            Some(other) => s.push(other),
                            None => break,
                        },
                        '"' => break,
                        other => s.push(other),
                    }
                }
                let t = s.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
            Some(_) => {
                // Non-string element or truncated — stop.
                break;
            }
        }
    }
    out
}

fn regex_field_is(lower: &str, field: &str, value: &str) -> bool {
    let a = format!("\"{field}\"\\s*:\\s*\"{value}\"");
    let b = format!("\"{field}\":\"{value}\"");
    // lower is already ascii-lowercased; values we check are lowercase.
    lower.contains(&format!("\"{field}\": \"{value}\""))
        || lower.contains(&format!("\"{field}\":\"{value}\""))
        || {
            // Allow optional whitespace variants without pulling in the regex crate.
            let _ = (a, b);
            let needle = format!("\"{field}\"");
            let Some(idx) = lower.find(&needle) else {
                return false;
            };
            let after = &lower[idx + needle.len()..];
            let after = after.trim_start_matches(|c: char| c.is_whitespace() || c == ':');
            after.starts_with(&format!("\"{value}\""))
        }
}

fn extract_json_string_field(text: &str, field: &str) -> Option<String> {
    let key = format!("\"{field}\"");
    let mut search = text;
    while let Some(idx) = search.find(&key) {
        let after_key = &search[idx + key.len()..];
        let after_colon = after_key.trim_start();
        let after_colon = after_colon.strip_prefix(':')?.trim_start();
        if !after_colon.starts_with('"') {
            search = &search[idx + key.len()..];
            continue;
        }
        let body = &after_colon[1..];
        let mut out = String::new();
        let mut chars = body.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('u') => {
                        let hex: String = (0..4).filter_map(|_| chars.next()).collect();
                        if let Ok(code) = u32::from_str_radix(&hex, 16) {
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                                continue;
                            }
                        }
                        out.push('u');
                        out.push_str(&hex);
                    }
                    Some(other) => out.push(other),
                    None => break,
                },
                '"' => return Some(out),
                other => out.push(other),
            }
        }
        // Unclosed string — still return what we have (common when snippet truncates).
        if !out.is_empty() {
            return Some(out);
        }
        search = &search[idx + key.len()..];
    }
    None
}

/// Collect likely review JSON blobs from noisy LLM output (fences, reasoning, echoed code).
fn review_json_candidates(content: &str) -> Vec<String> {
    let trimmed = content.trim();
    let mut out = Vec::new();
    let mut push = |s: &str| {
        let s = s.trim();
        if !s.is_empty() && !out.iter().any(|existing| existing == s) {
            out.push(s.to_string());
        }
    };

    for block in extract_fenced_json_blocks(trimmed) {
        push(&block);
    }

    let mut verdict_first = Vec::new();
    let mut other = Vec::new();
    for (byte_idx, _) in trimmed.char_indices().filter(|(_, c)| *c == '{') {
        let Some(obj) = extract_balanced_json_object(&trimmed[byte_idx..]) else {
            continue;
        };
        if json_object_looks_like_review(&obj) {
            verdict_first.push(obj);
        } else {
            other.push(obj);
        }
    }
    for obj in verdict_first {
        push(&obj);
    }

    push(trimmed);
    push(&strip_json_fence(trimmed));

    for obj in other {
        push(&obj);
    }
    out
}

fn json_object_looks_like_review(obj: &str) -> bool {
    obj.to_ascii_lowercase().contains("\"verdict\"")
}

/// Small local models sometimes answer with a JSON **array** instead of the
/// schema's object. Recover well-formed envelopes (exact JSON → exact transform,
/// no regex guessing, so salvaged APPROVEs stay trustworthy):
///
/// - kv-pair envelope: `[{"key":"verdict","value":"APPROVE"}, ...]` → object
/// - Anthropic-style parts: `[{"type":"text","text":"…"}, …]` → concatenated text
///   (which may itself contain a clean review object)
fn derive_review_candidates_from_arrays(content: &str) -> Vec<String> {
    let trimmed = content.trim();
    if !trimmed.starts_with('[') {
        return Vec::new();
    }
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(trimmed)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();

    let kv_envelope = !items.is_empty()
        && items.iter().all(|i| {
            i.get("key").and_then(|k| k.as_str()).is_some() && i.get("value").is_some()
        });
    if kv_envelope {
        let mut map = serde_json::Map::new();
        for item in &items {
            if let (Some(k), Some(v)) = (item.get("key").and_then(|k| k.as_str()), item.get("value"))
            {
                map.insert(k.to_string(), v.clone());
            }
        }
        if map.contains_key("verdict") {
            out.push(serde_json::Value::Object(map).to_string());
        }
    }

    let joined_text: String = items
        .iter()
        .filter(|i| i.get("type").and_then(|t| t.as_str()) == Some("text"))
        .filter_map(|i| i.get("text").and_then(|t| t.as_str()))
        .collect();
    if !joined_text.trim().is_empty() {
        out.extend(review_json_candidates(&joined_text));
    }

    out
}

/// All ` ```json ` / ` ``` ` fenced blocks in the text (not only when the reply starts with a fence).
fn extract_fenced_json_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let lower = text.to_ascii_lowercase();
    let mut search_from = 0usize;
    while search_from < text.len() {
        let hay = &lower[search_from..];
        let rel = hay
            .find("```json")
            .map(|i| (i, 7usize))
            .or_else(|| hay.find("```").map(|i| (i, 3usize)));
        let Some((rel, marker_len)) = rel else {
            break;
        };
        let content_start = search_from + rel + marker_len;
        let tail = text
            .get(content_start..)
            .unwrap_or("")
            .trim_start_matches('\n');
        let skip = text[content_start..].len().saturating_sub(tail.len());
        let body_start = content_start + skip;
        let Some(close_rel) = tail.find("```") else {
            break;
        };
        let body = tail[..close_rel].trim();
        if !body.is_empty() {
            blocks.push(body.to_string());
        }
        search_from = body_start + close_rel + 3;
    }
    blocks
}

/// First top-level `{…}` object using brace matching (respects JSON strings).
fn extract_balanced_json_object(s: &str) -> Option<String> {
    let start = s.find('{')?;
    let bytes = s.as_bytes();
    let mut depth = 0u32;
    let mut in_string = false;
    let mut escape = false;
    for (offset, &byte) in bytes[start..].iter().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if byte == b'\\' {
                escape = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(s[start..start + offset + 1].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_json_fence(text: &str) -> String {
    let trimmed = text.trim();
    let rest = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```JSON"))
        .or_else(|| trimmed.strip_prefix("```"));
    let Some(rest) = rest else {
        return trimmed.to_string();
    };
    let rest = rest.trim_start_matches('\n');
    if let Some(end) = rest.find("\n```") {
        return rest[..end].trim().to_string();
    }
    if let Some(end) = rest.rfind("```") {
        return rest[..end].trim().to_string();
    }
    rest.trim().to_string()
}

fn validate_command(command: &str) -> Result<()> {
    if command.is_empty() {
        return Err(CoworkerError::Workflow("bash_run command is empty".into()));
    }
    if command.contains('\0') {
        return Err(CoworkerError::Workflow(
            "bash_run command must not contain null bytes".into(),
        ));
    }
    if command.len() > MAX_COMMAND_CHARS {
        return Err(CoworkerError::Workflow(format!(
            "bash_run command exceeds {MAX_COMMAND_CHARS} characters"
        )));
    }
    let line_count = command.lines().count();
    if line_count > MAX_COMMAND_LINES {
        return Err(CoworkerError::Workflow(format!(
            "bash_run command exceeds {MAX_COMMAND_LINES} lines"
        )));
    }
    Ok(())
}

fn normalize_command_text(command: &str) -> String {
    command.replace("\r\n", "\n").replace('\r', "\n")
}

fn resolve_cwd_in_workspace(workspace: &Path, cwd: Option<&str>) -> Result<PathBuf> {
    let base = workspace.canonicalize().map_err(|e| {
        CoworkerError::Workflow(format!(
            "bash_run workspace {:?} is not a directory: {e}",
            workspace.display()
        ))
    })?;
    if !base.is_dir() {
        return Err(CoworkerError::Workflow(format!(
            "bash_run workspace {:?} is not a directory",
            workspace.display()
        )));
    }
    let path = match cwd {
        None | Some("") => base,
        Some(raw) => {
            if raw.contains("..") {
                return Err(CoworkerError::Workflow(
                    "bash_run cwd must not contain '..'".into(),
                ));
            }
            let path = PathBuf::from(raw);
            if path.is_absolute() {
                path
            } else {
                base.join(path)
            }
        }
    };
    let canonical = path.canonicalize().map_err(|e| {
        CoworkerError::Workflow(format!(
            "bash_run cwd {:?} is not a directory: {e}",
            cwd.unwrap_or(".")
        ))
    })?;
    if !canonical.is_dir() {
        return Err(CoworkerError::Workflow(format!(
            "bash_run cwd {:?} is not a directory",
            cwd.unwrap_or(".")
        )));
    }
    Ok(canonical)
}

struct CommandOutput {
    status_code: Option<i32>,
    stdout: String,
    stderr: String,
}

async fn run_command_with_timeout(
    command: &str,
    cwd: &Path,
    timeout_secs: u64,
    command_for_errors: &str,
) -> Result<CommandOutput> {
    let timeout_secs = timeout_secs.clamp(1, MAX_BASH_TIMEOUT_SECS);
    let timeout = Duration::from_secs(timeout_secs);
    let is_multiline = command.contains('\n');
    let command = command.to_string();
    let cwd = cwd.to_path_buf();
    let command_for_errors = command_for_errors.to_string();
    let fut = async move {
        let mut child = if is_multiline {
            Command::new("sh")
                .arg("-s")
                .current_dir(&cwd)
                .env("CURL_PROGRESS_BAR", "off")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| CoworkerError::Workflow(format!("bash_run spawn failed: {e}")))?
        } else {
            Command::new("sh")
                .arg("-c")
                .arg(&command)
                .current_dir(&cwd)
                .env("CURL_PROGRESS_BAR", "off")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| CoworkerError::Workflow(format!("bash_run spawn failed: {e}")))?
        };

        if is_multiline {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(command.as_bytes()).await.map_err(|e| {
                    CoworkerError::Workflow(format!("bash_run stdin write failed: {e}"))
                })?;
            }
        }

        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let stdout_task = async {
            let mut buf = String::new();
            if let Some(mut pipe) = stdout.take() {
                pipe.read_to_string(&mut buf).await.ok();
            }
            buf
        };
        let stderr_task = async {
            let mut buf = String::new();
            if let Some(mut pipe) = stderr.take() {
                pipe.read_to_string(&mut buf).await.ok();
            }
            buf
        };
        let (out, err) = tokio::join!(stdout_task, stderr_task);
        let status = child
            .wait()
            .await
            .map_err(|e| CoworkerError::Workflow(format!("bash_run wait failed: {e}")))?;
        Ok(CommandOutput {
            status_code: status.code(),
            stdout: out,
            stderr: err,
        })
    };
    time::timeout(timeout, fut).await.map_err(|_| {
        CoworkerError::Workflow(
            bash_validation_envelope(
                &format!("bash_run timed out after {timeout_secs}s"),
                Some(&command_for_errors),
            )
            .format_tool_error_body(),
        )
    })?
}

fn format_command_header(command: &str) -> String {
    if command.contains('\n') {
        let lines = command.lines().count();
        let preview = command
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        let preview = truncate_chars(preview, 80);
        format!("bash_run ({lines} lines): `{preview}`")
    } else {
        format!("bash_run: `{command}`")
    }
}

fn format_output(
    command: &str,
    review: &BashCommandReview,
    cwd: &Path,
    output: CommandOutput,
    elapsed_ms: u128,
    max_chars: usize,
) -> String {
    let code = output
        .status_code
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".into());
    let mut body = format!(
        "{}\nreview: APPROVE ({reason})\ncwd: {}\nexit: {code} ({elapsed_ms}ms)\n",
        format_command_header(command),
        cwd.display(),
        reason = review.reason_code
    );
    let stdout = crate::terminal::sanitize_terminal_output(&output.stdout);
    let stderr = crate::terminal::sanitize_terminal_output(&output.stderr);
    if !stdout.trim().is_empty() {
        body.push_str("\nstdout:\n");
        body.push_str(&crate::agent::context::truncate_chars_head_tail(
            stdout.trim_end(),
            max_chars,
        ));
    }
    if !stderr.trim().is_empty() {
        body.push_str("\n\nstderr:\n");
        body.push_str(&crate::agent::context::truncate_chars_head_tail(
            stderr.trim_end(),
            max_chars,
        ));
    }
    if stdout.trim().is_empty() && stderr.trim().is_empty() {
        body.push_str("\n(no output)");
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::harness_errors::bash_safety_reject_envelope;

    #[test]
    fn output_indicates_failure_reads_exit_code() {
        assert!(!output_indicates_failure(
            "bash_run: `echo hi`\nexit: 0 (1ms)\n"
        ));
        assert!(output_indicates_failure(
            "bash_run: `false`\nexit: 1 (1ms)\n"
        ));
    }

    #[test]
    fn resolve_bash_timeout_prefers_arg_and_clamps() {
        let config = BashToolConfig {
            timeout_secs: 120,
            max_output_chars: 512_000,
        };
        assert_eq!(resolve_bash_timeout_secs(&config, &json!({})), 120);
        assert_eq!(
            resolve_bash_timeout_secs(&config, &json!({ "timeout_secs": 900 })),
            900
        );
        assert_eq!(
            resolve_bash_timeout_secs(&config, &json!({ "timeout_secs": "600" })),
            600
        );
        assert_eq!(
            resolve_bash_timeout_secs(&config, &json!({ "timeout_secs": 0 })),
            1
        );
        assert_eq!(
            resolve_bash_timeout_secs(&config, &json!({ "timeout_secs": 99999 })),
            MAX_BASH_TIMEOUT_SECS
        );
    }

    #[test]
    fn parse_bash_review_accepts_plain_json() {
        let raw = r#"{"verdict":"APPROVE","reason_code":"SUCCESS","critical_issues":[],"suggestions":[]}"#;
        let review = parse_bash_review_response_for_tool(raw, BASH_RUN_TOOL).unwrap();
        assert!(review.is_approved());
    }

    #[test]
    fn parse_bash_review_accepts_markdown_fence() {
        let raw = "```json\n{\"verdict\":\"REJECT\",\"reason_code\":\"RISK_FOUND\",\"critical_issues\":[{\"line_number\":1,\"code_snippet\":\"rm -rf /\",\"risk_type\":\"HIGH_RISK_COMMAND\",\"description\":\"危险删除\"}],\"suggestions\":[\"不要删除根目录\"]}\n```";
        let review = parse_bash_review_response_for_tool(raw, BASH_RUN_TOOL).unwrap();
        assert!(!review.is_approved());
        assert_eq!(review.critical_issues.len(), 1);
    }

    #[test]
    fn parse_bash_review_accepts_json_with_trailing_fence_and_prose() {
        let raw = r#"{
  "verdict": "APPROVE",
  "reason_code": "SUCCESS",
  "critical_issues": [],
  "suggestions": []
}
```

Wait, should I add a suggestion?"#;
        let review = parse_bash_review_response_for_tool(raw, BASH_RUN_TOOL).unwrap();
        assert!(review.is_approved());
    }

    #[test]
    fn parse_bash_review_prefers_verdict_object_over_echoed_code() {
        let raw = r#"The command uses jq '.[:5] | .[] | {sha: .sha[0:7], message: .commit.message}'.

{
  "verdict": "APPROVE",
  "reason_code": "SUCCESS",
  "critical_issues": [],
  "suggestions": []
}"#;
        let review = parse_bash_review_response_for_tool(raw, BASH_RUN_TOOL).unwrap();
        assert!(review.is_approved());
    }

    #[test]
    fn parse_bash_review_prefers_verdict_over_python_dict_in_code_echo() {
        let raw = r#"Reviewing code:
params = {"per_page": 5}

{
  "verdict": "APPROVE",
  "reason_code": "SUCCESS",
  "critical_issues": [],
  "suggestions": []
}"#;
        let review = parse_bash_review_response_for_tool(raw, BASH_RUN_TOOL).unwrap();
        assert!(review.is_approved());
    }

    #[test]
    fn parse_bash_review_extracts_json_from_mid_response_fence() {
        let raw = r#"Let me analyze the command.

```json
{"verdict":"APPROVE","reason_code":"SUCCESS","critical_issues":[],"suggestions":[]}
```

Looks safe."#;
        let review = parse_bash_review_response_for_tool(raw, BASH_RUN_TOOL).unwrap();
        assert!(review.is_approved());
    }

    #[test]
    fn salvage_truncated_reject_json_with_embedded_jq_braces() {
        // Real failure mode: model puts the command (with quotes/`{`) into code_snippet
        // and truncates the JSON — previously became hard BASH_REVIEW_GATE.
        let raw = r#"{"verdict": "REJECT", "reason_code": "RISK_FOUND", "critical_issues": [{"line_number": 1, "code_snippet": "gh api repos/acme/widget/commits/abcdef1 --jq '.files[] | {filename: .filename, additions: .additions, deletions: .deletions, status: .status}' 2>&1"#;
        let review = parse_bash_review_response_for_tool(raw, BASH_RUN_TOOL).unwrap();
        assert!(!review.is_approved());
        assert_eq!(review.reason_code, "RISK_FOUND");
    }

    #[test]
    fn unparseable_noise_escalates_as_reject_not_approve() {
        let review = review_gate_unparseable_as_reject("not json at all");
        assert!(!review.is_approved());
        assert!(review_is_unparseable_meta(&review));
        assert_eq!(review.raw_output.as_deref(), Some("not json at all"));
        assert!(!review.critical_issues.is_empty());
        let desc = &review.critical_issues[0].description;
        assert!(!desc.contains("Fragment:"));
        assert!(!desc.contains('{'));
    }

    #[test]
    fn kv_pair_array_envelope_recovers_verdict() {
        // Observed from small local models in JSON mode: key/value pair array
        // instead of the schema object.
        let raw = r#"[{"key": "verdict", "value": "APPROVE"}, {"key": "reason_code", "value": "SUCCESS"}, {"key": "critical_issues", "value": []}, {"key": "suggestions", "value": []}]"#;
        let review = parse_bash_review_response_for_tool(raw, BASH_RUN_TOOL).unwrap();
        assert!(review.is_approved());
    }

    #[test]
    fn kv_pair_array_without_verdict_is_not_recovered() {
        let raw = r#"[{"key": "KAG-9421", "value": "Story"}]"#;
        assert!(parse_bash_review_response_for_tool(raw, BASH_RUN_TOOL).is_err());
    }

    #[test]
    fn text_parts_array_recovers_embedded_json() {
        // Anthropic-style content parts emitted as text by the server.
        let raw = r#"[{"type": "text", "text": "Analysis done.\n{\"verdict\":\"REJECT\",\"reason_code\":\"RISK_FOUND\",\"critical_issues\":[{\"line_number\":1,\"code_snippet\":\"rm -rf /\",\"risk_type\":\"HIGH_RISK_COMMAND\",\"description\":\"root delete\"}],\"suggestions\":[]}"}]"#;
        let review = parse_bash_review_response_for_tool(raw, BASH_RUN_TOOL).unwrap();
        assert!(!review.is_approved());
        assert_eq!(review.critical_issues[0].risk_type, "HIGH_RISK_COMMAND");
    }

    #[test]
    fn degenerate_junk_raw_is_not_retained() {
        for junk in ["[1]", "[]", "[1.0]", "[2025.09]", "[ 1.0, 0.0, 0.0 ]", "42"] {
            let review = review_gate_unparseable_as_reject(junk);
            assert!(!review.is_approved());
            assert!(review_is_unparseable_meta(&review));
            assert_eq!(review.raw_output, None, "junk raw must not reach UI: {junk}");
        }
    }

    #[test]
    fn request_echo_raw_is_not_retained() {
        // Model echoed our request messages back instead of answering.
        let echo = r##"[ { "role": "user", "content": "# Role\n\n你是 bash_run 安全审查器…" } ]"##;
        let review = review_gate_unparseable_as_reject(echo);
        assert!(!review.is_approved());
        assert_eq!(review.raw_output, None);

        let echo_no_role = r##"[{"content": "# Role\n\n你是 bash_run 安全审查器…"}]"##;
        let review = review_gate_unparseable_as_reject(echo_no_role);
        assert_eq!(review.raw_output, None);
    }

    #[test]
    fn diagnostic_raw_is_still_retained() {
        // Issue-array raw keeps helping the approval UI.
        let raw = r#"[{"line_number": 1, "code_snippet": "gh pr diff 1 | sed -n '1,9p'", "risk_type": "SECURITY_VULNERABILITY", "description": "x"}]"#;
        let review = review_gate_unparseable_as_reject(raw);
        assert!(review.raw_output.is_some());
    }

    #[test]
    fn review_is_unparseable_meta_detects_harness_labels() {
        let review = BashCommandReview {
            verdict: "REJECT".into(),
            reason_code: "RISK_FOUND".into(),
            critical_issues: vec![BashCriticalIssue {
                line_number: 1,
                code_snippet: String::new(),
                risk_type: "REVIEW_UNPARSEABLE".into(),
                description: "Safety review output was incomplete".into(),
            }],
            suggestions: vec![],
            raw_output: None,
        };
        assert!(review_is_unparseable_meta(&review));

        let real = BashCommandReview {
            verdict: "REJECT".into(),
            reason_code: "RISK_FOUND".into(),
            critical_issues: vec![BashCriticalIssue {
                line_number: 1,
                code_snippet: "rm -rf /".into(),
                risk_type: "HIGH_RISK_COMMAND".into(),
                description: "root delete".into(),
            }],
            suggestions: vec![],
            raw_output: None,
        };
        assert!(!review_is_unparseable_meta(&real));
    }

    #[tokio::test]
    async fn gated_review_retries_once_on_garbage_then_escalates() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let review = run_gated_llm_review("bash_run", "prompt", |_prompt| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                Ok(if n == 0 {
                    "not json".to_string()
                } else {
                    "still not json".to_string()
                })
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!review.is_approved());
        assert!(review_is_unparseable_meta(&review));
    }

    #[tokio::test]
    async fn gated_review_retries_once_then_accepts_approve() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let review = run_gated_llm_review("bash_run", "prompt", |_prompt| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                Ok(if n == 0 {
                    "garbage {".to_string()
                } else {
                    r#"{"verdict":"APPROVE","reason_code":"SUCCESS","critical_issues":[],"suggestions":[]}"#
                        .to_string()
                })
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(review.is_approved());
    }

    #[test]
    fn unparseable_reject_salvages_issue_text_without_fragment_dump() {
        // Real UI bug: raw critical_issues blob was pasted after "Fragment:" and
        // then split on `;` into Suggestions.
        let raw = r#"[{"line_number": 1, "code_snippet": "file /tmp/x", "risk_type": "HIGH_RISK_COMMAND", "description": "\u547d\u4ee4\u7528\u4e86\u7528\u8def\u5f84"}]"#;
        let review = review_gate_unparseable_as_reject(raw);
        assert!(!review.is_approved());
        assert_eq!(review.critical_issues[0].risk_type, "HIGH_RISK_COMMAND");
        assert!(review.critical_issues[0].description.contains("命令"));
        assert!(!review.critical_issues[0].description.contains("Fragment:"));
        assert!(!review.critical_issues[0].description.contains("\\u547d"));
    }

    #[test]
    fn extract_json_string_decodes_unicode_escapes() {
        let raw = r#"{"description":"\u547d\u4ee4\u98ce\u9669"}"#;
        assert_eq!(
            extract_json_string_field(raw, "description").as_deref(),
            Some("命令风险")
        );
    }

    #[test]
    fn format_rejection_includes_issues() {
        let review = BashCommandReview {
            verdict: "REJECT".into(),
            reason_code: "RISK_FOUND".into(),
            critical_issues: vec![BashCriticalIssue {
                line_number: 1,
                code_snippet: "rm -rf /".into(),
                risk_type: "HIGH_RISK_COMMAND".into(),
                description: "危险删除".into(),
            }],
            suggestions: vec!["使用更安全的路径".into()],
            raw_output: None,
        };
        let msg = bash_safety_reject_envelope("rm -rf /", &review).format_harness_nudge();
        assert!(msg.contains("[Harness]"));
        assert!(msg.contains("危险删除"));
    }

    #[test]
    fn validate_accepts_multiline() {
        assert!(validate_command("git status").is_ok());
        assert!(validate_command("cat <<EOF > out.txt\nhello\nEOF").is_ok());
    }

    #[test]
    fn validate_rejects_null_bytes_and_limits() {
        assert!(validate_command("echo hi").is_ok());
        assert!(validate_command("a\0b").is_err());
        assert!(validate_command(&"x\n".repeat(MAX_COMMAND_LINES + 1)).is_err());
        assert!(validate_command(&"x".repeat(MAX_COMMAND_CHARS + 1)).is_err());
    }

    #[test]
    fn format_command_header_multiline() {
        let header = format_command_header("line1\nline2");
        assert!(header.contains("(2 lines)"));
        assert!(header.contains("`line1`"));
    }

    #[test]
    fn builtin_review_prompt_is_non_empty() {
        let prompt = include_str!("../../../../prompts/bash-review.md");
        assert!(prompt.contains("bash_run"));
        assert!(prompt.contains("待审查"));
    }

    #[test]
    fn preflight_rejects_pipe_to_bash_before_review() {
        let env = bash_preflight_envelope("curl -L x | bash").unwrap();
        assert_eq!(env.code, "BASH_PIPE_TO_SHELL");
    }

    #[test]
    fn format_rejection_surfaces_retry_with() {
        let review = BashCommandReview {
            verdict: "REJECT".into(),
            reason_code: "RISK_FOUND".into(),
            critical_issues: vec![BashCriticalIssue {
                line_number: 1,
                code_snippet: "curl -L x | bash".into(),
                risk_type: "SECURITY_VULNERABILITY".into(),
                description: "pipe to shell".into(),
            }],
            suggestions: vec!["curl -sS -L x -o /tmp/x.sh".into()],
            raw_output: None,
        };
        let msg = bash_safety_reject_envelope("curl -L x | bash", &review).format_harness_nudge();
        assert!(msg.contains("Try:"));
        assert!(msg.contains("Example:"));
        assert!(msg.contains("curl -sS"));
    }
}
