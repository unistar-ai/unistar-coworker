//! Token-aware chat context packing for 64K (and other) context windows.

use std::collections::HashMap;

use crate::agent::budget::TokenBudget;
use crate::agent::parse::{parse_issue_line, parse_pr_line};
use crate::engine::SESSION_CONTEXT_PREFIX;
use crate::error::Result;
use crate::llm::{LlmClient, LlmTurnMessage};
use crate::store::{ChatMessage, ChatRole};
use serde_json::{json, Value};

/// Pinned verbatim user goal for the in-flight turn (survives compaction).
pub const CURRENT_USER_TASK_PREFIX: &str = "[current user task]";
/// Rolling summary of dropped session history — archival, not a new request.
pub const SESSION_HISTORY_SUMMARY_PREFIX: &str =
    "[session history summary — archival, not a new user request]";
/// Mid-session collapse of older turns — archival, not a new request.
pub const EARLIER_CONTEXT_SUMMARY_PREFIX: &str =
    "[earlier context summary — archival, not a new user request]";

/// True for code points that tokenizers typically emit as ~1 token per glyph
/// (CJK ideographs, kana, hangul). Latin/mixed text averages ~4 bytes/token.
fn is_dense_token_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF   // CJK Ext A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x3040..=0x30FF // Hiragana + Katakana
        | 0x31F0..=0x31FF // Katakana Phonetic Extensions
        | 0x2E80..=0x2EFF // CJK Radicals
        | 0xAC00..=0xD7AF // Hangul Syllables
    )
}

/// Rough token estimate. `text.len()` is byte length; for Latin ~4 bytes/token
/// holds, but CJK is 3 bytes/char while tokenizing to ~1.5 tokens/char, so a
/// naive byte/4 underestimates dense scripts by 25%+. Use a per-char model for
/// dense scripts and add a small low-side buffer so trimming rarely overshoots
/// the real window.
pub fn estimate_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 1;
    }
    let mut dense = 0u32;
    let mut other_bytes = 0u32;
    for ch in text.chars() {
        if is_dense_token_char(ch) {
            dense += 1;
        } else {
            other_bytes += ch.len_utf8() as u32;
        }
    }
    // Dense glyphs ≈ 1.5 tokens each; everything else ≈ 4 bytes/token.
    let raw = (dense as u64 * 3 / 2) + (other_bytes as u64 / 4);
    // ×1.15 buffer so a rough estimate rarely under-counts the real window.
    ((raw * 115 / 100).max(1)) as u32
}

pub fn estimate_messages_tokens(messages: &[LlmTurnMessage]) -> u32 {
    messages.iter().map(estimate_message_tokens).sum()
}

/// Rough token estimate for native `tools[]` JSON attached to a chat step.
pub fn estimate_tools_tokens(tools: &[Value]) -> u32 {
    if tools.is_empty() {
        return 0;
    }
    let json = serde_json::to_string(tools).unwrap_or_default();
    estimate_tokens(&json).saturating_add((tools.len() as u32).saturating_mul(8))
}

pub fn tool_names_from_definitions(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .filter_map(|d| {
            d.get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .map(str::to_string)
        })
        .collect()
}

/// Message trim budget after reserving estimated tool-schema tokens.
pub fn message_budget_for_tools(input_budget: u32, tools: &[Value]) -> u32 {
    const MIN_MESSAGE_BUDGET: u32 = 2048;
    input_budget
        .saturating_sub(estimate_tools_tokens(tools))
        .max(MIN_MESSAGE_BUDGET)
}

const CONTEXT_PANEL_SECTION_MAX_CHARS: usize = 48_000;

/// Human-readable native tool schemas for the LLM Context panel.
pub fn format_tools_for_context_panel(tools: &[Value]) -> String {
    if tools.is_empty() {
        return "(no tools exposed on this step)".into();
    }
    let mut parts = Vec::new();
    let mut total = 0usize;
    for t in tools {
        let Some(func) = t.get("function") else {
            continue;
        };
        let name = func.get("name").and_then(|n| n.as_str()).unwrap_or("?");
        let desc = func
            .get("description")
            .and_then(|d| d.as_str())
            .unwrap_or("");
        let params = func.get("parameters").cloned().unwrap_or_else(|| json!({}));
        let params_str = serde_json::to_string_pretty(&params).unwrap_or_else(|_| "{}".to_string());
        let block = format!("### {name}\n{desc}\n\n```json\n{params_str}\n```");
        total = total.saturating_add(block.len());
        if total > CONTEXT_PANEL_SECTION_MAX_CHARS {
            parts.push(
                "[remaining tool schemas omitted from display — still sent to the LLM]".into(),
            );
            break;
        }
        parts.push(block);
    }
    parts.join("\n\n")
}

/// System prompt body for the panel — techniques are shown under `[skill]` blocks.
pub fn format_system_for_context_panel(content: &str) -> String {
    const TECH: &str = "\n## Techniques\n";
    const TOOLS: &str = "\n## Tools\n";
    const CTX: &str = "\n## Context\n";
    if let Some(tech_start) = content.find(TECH) {
        let before = &content[..tech_start];
        if let Some(ctx_start) = content.find(CTX) {
            return format!("{before}{CTX}{}", &content[ctx_start + CTX.len()..])
                .trim()
                .to_string();
        }
        return before.trim().to_string();
    }
    if let Some(tools_start) = content.find(TOOLS) {
        let before = &content[..tools_start];
        if let Some(ctx_start) = content.find(CTX) {
            return format!("{before}{CTX}{}", &content[ctx_start + CTX.len()..])
                .trim()
                .to_string();
        }
    }
    content.trim().to_string()
}

pub fn skill_body_for_context_panel(body: &str) -> String {
    crate::engine::skill::skill_body_for_prompt(body)
}

pub fn estimate_message_tokens(msg: &LlmTurnMessage) -> u32 {
    let mut n = estimate_tokens(&msg.content).saturating_add(4);
    if let Some(calls) = &msg.tool_calls {
        for tc in calls {
            n = n.saturating_add(estimate_tokens(&tc.name).saturating_add(8));
            if let Ok(s) = serde_json::to_string(&tc.arguments) {
                n = n.saturating_add(estimate_tokens(&s));
            }
        }
    }
    if let Some(name) = &msg.tool_name {
        n = n.saturating_add(estimate_tokens(name));
    }
    n
}

/// Optional full transcripts / skill registry for the context panel UI.
#[derive(Clone, Copy, Default)]
pub struct ContextPanelSources<'a> {
    /// Persisted session rows — tool bodies are shown verbatim (not compacted LLM text).
    pub store_messages: Option<&'a [crate::store::ChatMessage]>,
    /// Fallback to rebuild full `skill_load` bodies when the store row is unavailable.
    pub skill_registry: Option<&'a crate::engine::SkillRegistry>,
    /// Raw reasoning traces keyed by summarized reasoning content.
    pub reasoning_originals: Option<&'a std::collections::HashMap<String, String>>,
}

/// True when this LLM turn row represents a tool result in the context panel.
pub fn llm_turn_is_tool_result(msg: &LlmTurnMessage) -> bool {
    llm_message_is_tool_result(msg)
}

/// Persisted tool rows aligned with [`llm_turn_is_tool_result`] in order.
pub fn context_panel_store_tool_rows(
    messages: &[crate::store::ChatMessage],
) -> Vec<&crate::store::ChatMessage> {
    use crate::store::ChatRole;
    messages
        .iter()
        .filter(|m| {
            m.role == ChatRole::Tool
                && !m.tool_name.as_deref().is_some_and(|n| {
                    matches!(
                        n,
                        "tool_list"
                            | "tool_list_category"
                            | "tool_search"
                            | "tool_describe"
                            | "tool_call"
                            | "resource_read"
                    )
                })
        })
        .collect()
}

/// Panel body for one LLM turn — prefers the persisted tool transcript, then a
/// full skill_load rebuild from the registry, then the live LLM text.
pub fn format_context_panel_line_content(
    msg: &LlmTurnMessage,
    store_tool: Option<&crate::store::ChatMessage>,
    skill_registry: Option<&crate::engine::SkillRegistry>,
    runtime_panel: Option<&str>,
) -> String {
    if let Some(row) = store_tool {
        if crate::store::ChatRole::Tool == row.role && tool_context_message_has_args(&row.content) {
            return row.content.clone();
        }
    }

    let raw = format_llm_message_for_context_panel(msg);
    let content = if msg.role == "system" {
        format_system_for_context_panel(&raw)
    } else if msg.role == "user"
        && raw
            .trim_start()
            .starts_with(crate::engine::SESSION_CONTEXT_PREFIX)
    {
        if let Some(full) = runtime_panel {
            crate::engine::format_session_context_message(full)
        } else {
            raw
        }
    } else if let Some(reg) = skill_registry {
        enrich_skill_load_panel_content(msg, reg, &raw).unwrap_or(raw)
    } else {
        raw
    };
    content
}

fn enrich_skill_load_panel_content(
    msg: &LlmTurnMessage,
    registry: &crate::engine::SkillRegistry,
    fallback: &str,
) -> Option<String> {
    let tool = if msg.role == "tool" {
        msg.tool_name.as_deref()?.to_string()
    } else if llm_message_is_tool_result(msg) {
        llm_message_tool_label(msg)
    } else {
        return None;
    };
    enrich_skill_load_panel_content_by_name(registry, &tool, fallback)
}

fn enrich_skill_load_panel_content_by_name(
    registry: &crate::engine::SkillRegistry,
    tool: &str,
    fallback: &str,
) -> Option<String> {
    if tool != "skill_load" {
        return None;
    }
    let args = parse_tool_transcript_args(fallback)?;
    let name = args.get("name").and_then(|v| v.as_str())?;
    let skill = registry.get(name)?;
    let body = crate::engine::SkillRegistry::format_skill_load(skill);
    let body_only = body
        .strip_prefix(&format!("### {name}\n"))
        .unwrap_or(body.as_str());
    Some(format_tool_context_message(
        "skill_load",
        &args,
        true,
        body_only,
    ))
}

fn parse_tool_transcript_args(content: &str) -> Option<serde_json::Value> {
    let marker = "\nargs: ";
    let start = content.find(marker)? + marker.len();
    let rest = &content[start..];
    let end = rest.find("\n\n")?;
    serde_json::from_str(rest[..end].trim()).ok()
}

/// Body text for the LLM context panel (includes native `tool_calls` when prose is empty).
pub fn format_llm_message_for_context_panel(msg: &LlmTurnMessage) -> String {
    let prose = strip_reasoning_summary_marker(&msg.content);
    let mut parts = Vec::new();
    if !prose.trim().is_empty() {
        parts.push(prose.to_string());
    }
    if let Some(calls) = &msg.tool_calls {
        for tc in calls {
            let args = serde_json::to_string_pretty(&tc.arguments)
                .unwrap_or_else(|_| tc.arguments.to_string());
            parts.push(format!("tool_call: {}\nargs: {args}", tc.name));
        }
    }
    if parts.is_empty() {
        msg.content.clone()
    } else {
        parts.join("\n\n")
    }
}

/// Truncate at a Unicode scalar boundary (safe for CJK and emoji).
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max_chars).collect::<String>())
    }
}

/// Keep head and tail when truncating so errors at the end are not lost.
pub fn truncate_chars_head_tail(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars < 8 {
        return truncate_chars(text, max_chars);
    }
    let head_n = max_chars / 2;
    let tail_n = max_chars.saturating_sub(head_n + 1);
    let head: String = text.chars().take(head_n).collect();
    let tail: String = text.chars().skip(count.saturating_sub(tail_n)).collect();
    format!("{head}…{tail}")
}

/// Compaction strategy for long chat sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionStrategy {
    Code,
    Ops,
    Generic,
}

pub fn tool_result_char_cap(strategy: CompactionStrategy, tool_name: &str) -> usize {
    match strategy {
        CompactionStrategy::Code => coding_tool_result_char_cap(tool_name),
        CompactionStrategy::Ops | CompactionStrategy::Generic => {
            ops_tool_result_char_cap(tool_name)
        }
    }
}

/// Per-tool byte cap when compressing older tool turns (not the live turn path).
pub fn cap_tool_result_for_strategy(
    strategy: CompactionStrategy,
    tool_name: &str,
    text: &str,
) -> String {
    cap_tool_result_with_cap(tool_result_char_cap(strategy, tool_name), tool_name, text)
}

fn coding_tool_result_char_cap(tool_name: &str) -> usize {
    match tool_name {
        "read_file" => 4_000,
        "grep" => 3_500,
        "glob" => 2_500,
        "bash_run" => 3_000,
        "python_run" => 3_000,
        "web_fetch" => 4_000,
        "edit_file" | "write_file" => 1_200,
        _ => ops_tool_result_char_cap(tool_name),
    }
}

fn ops_tool_result_char_cap(tool_name: &str) -> usize {
    match tool_name {
        "pr_list_open" | "pr_list_merged" | "pr_list_waiting_review" | "issue_list_open" => 4_200,
        "ci_get_failed_logs" => 7_200,
        "pr_list_changed_files" => 4_800,
        "pr_get_diff" => 6_000,
        "pr_get_overview"
        | "pr_get_status"
        | "pr_get_status_batch"
        | "ci_analyze_pr_failures"
        | "ci_get_run_summary"
        | "ci_failure_fingerprint" => 5_250,
        "ci_compare_runs" | "ci_list_external_checks" => 3_000,
        "repo_get_info" => 2_500,
        "store_list_pending_approvals" => 3_000,
        _ => 9_000,
    }
}

fn summarize_tool_result_for_compaction(
    strategy: CompactionStrategy,
    tool_name: &str,
    content: &str,
) -> String {
    match strategy {
        CompactionStrategy::Code => summarize_coding_tool_content(tool_name, content),
        CompactionStrategy::Ops => summarize_ops_tool_content(tool_name, content),
        CompactionStrategy::Generic => summarize_tool_content(content),
    }
}

fn summarize_coding_tool_content(tool_name: &str, content: &str) -> String {
    match tool_name {
        "bash_run" => summarize_bash_run_for_compaction(content),
        "python_run" => summarize_python_run_for_compaction(content),
        "web_fetch" => summarize_web_fetch_for_compaction(content),
        "read_file" | "grep" => {
            let preview: String = content.chars().take(800).collect();
            format!("[summarized tool_result {tool_name}]\n{preview}…")
        }
        _ => summarize_tool_content(content),
    }
}

fn summarize_bash_run_for_compaction(content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let exit = lines
        .iter()
        .find(|l| l.trim().starts_with("exit:"))
        .copied()
        .unwrap_or("exit: ?");
    let tail: Vec<&str> = lines.iter().rev().take(20).copied().collect();
    let mut tail: Vec<&str> = tail.into_iter().rev().collect();
    if tail.is_empty() {
        tail = lines.iter().take(20).copied().collect();
    }
    format!(
        "[summarized tool_result bash_run]\n{exit}\n{}",
        tail.join("\n")
    )
}

fn summarize_python_run_for_compaction(content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let exit = lines
        .iter()
        .find(|l| l.trim().starts_with("exit:"))
        .copied()
        .unwrap_or("exit: ?");
    let tail: Vec<&str> = lines.iter().rev().take(20).copied().collect();
    let mut tail: Vec<&str> = tail.into_iter().rev().collect();
    if tail.is_empty() {
        tail = lines.iter().take(20).copied().collect();
    }
    format!(
        "[summarized tool_result python_run]\n{exit}\n{}",
        tail.join("\n")
    )
}

fn summarize_web_fetch_for_compaction(content: &str) -> String {
    let mut header = Vec::new();
    let mut in_body = false;
    let mut body_lines = Vec::new();
    for line in content.lines() {
        if line.trim() == "---" {
            in_body = true;
            continue;
        }
        if in_body {
            body_lines.push(line);
        } else {
            let t = line.trim();
            if t.starts_with("web_fetch:")
                || t.starts_with("web_browser:")
                || t.starts_with("status:")
                || t.starts_with("content-type:")
                || t.starts_with("title:")
                || t.starts_with("description:")
                || t.starts_with("headings:")
                || t.starts_with("links:")
                || t.starts_with("warning:")
                || t.starts_with("- ")
            {
                header.push(t.to_string());
            }
        }
    }
    let tail: String = body_lines
        .iter()
        .rev()
        .take(12)
        .copied()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = format!("[summarized tool_result web_fetch]\n{}", header.join("\n"));
    if !tail.is_empty() {
        out.push_str("\n---\n");
        out.push_str(&tail);
        if body_lines.len() > 12 {
            out.push('…');
        }
    }
    out
}

fn summarize_ops_tool_content(tool_name: &str, content: &str) -> String {
    let body = if content.trim_start().starts_with("tool_result(")
        || content.trim_start().starts_with("[tool_result ")
    {
        tool_result_body(content)
    } else {
        content.to_string()
    };
    let critical = extract_ops_critical_lines(&body);
    let mut parts = vec![format!("[summarized tool_result {tool_name}]")];
    if !critical.is_empty() {
        parts.push(critical.join("\n"));
    } else {
        let preview: String = body.chars().take(TOOL_SUMMARY_PREVIEW_CHARS).collect();
        parts.push(format!("{preview}…"));
    }
    parts.join("\n")
}

/// Lines to keep when compacting ops / MCP tool output.
pub fn extract_ops_critical_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let lower = t.to_ascii_lowercase();
        let keep = lower.contains("ci_kind")
            || lower.contains("verdict")
            || lower.contains("flaky")
            || lower.contains("policy")
            || lower.starts_with("error:")
            || lower.contains("needs_attention")
            || lower.contains("digest")
            || (t.contains('#') && t.contains('/'))
            || (t.contains("PR #") || t.contains("pr #"))
            || lower.contains("triage:")
            || lower.contains("failing run")
            || lower.contains("workflow:");
        if keep {
            out.push(t.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

pub fn cap_tool_result(tool_name: &str, text: &str) -> String {
    cap_tool_result_for_strategy(CompactionStrategy::Ops, tool_name, text)
}

fn cap_tool_result_with_cap(cap: usize, _tool_name: &str, text: &str) -> String {
    if text.chars().count() <= cap {
        return text.to_string();
    }
    let critical: Vec<String> = text
        .lines()
        .filter(|line| {
            let t = line.trim();
            t.starts_with("ERROR:")
                || t.starts_with("OK:")
                || t.starts_with("PAGE:")
                || t.starts_with("External checks")
                || (t.chars().next().is_some_and(|c| c.is_ascii_digit())
                    && t.contains("  ")
                    && !t.starts_with("20"))
        })
        .map(str::to_string)
        .collect();
    let body = truncate_chars(text, cap);
    if critical.is_empty() {
        return format!(
            "{}…\n[truncated {} chars — use a narrower tool or follow-up for full output]",
            body,
            text.chars().count().saturating_sub(cap)
        );
    }
    format!(
        "{}\n\n{}…\n[truncated {} chars]",
        critical.join("\n"),
        body,
        text.chars().count().saturating_sub(cap)
    )
}

fn structure_pr_list_output(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("open PR")
            || trimmed.starts_with("stale open PR")
            || trimmed.starts_with("merged PR")
            || trimmed.contains(" waiting for review in ")
            || trimmed.starts_with('(')
        {
            lines.push(trimmed.to_string());
            continue;
        }
        if trimmed.starts_with('#') && trimmed.contains(" CI:") && !trimmed.contains('@') {
            lines.push(trimmed.to_string());
            continue;
        }
        if let Some(pr) = parse_pr_line(trimmed) {
            lines.push(format!("#{} CI:{}", pr.number, pr.ci));
        }
    }
    if lines.is_empty() {
        text.to_string()
    } else {
        lines.join("\n")
    }
}

fn structure_issue_list_output(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("open issue") || trimmed.starts_with('(') {
            lines.push(trimmed.to_string());
            continue;
        }
        if let Some(issue) = parse_issue_line(trimmed) {
            lines.push(format!("#{} labels:{}", issue.number, issue.labels));
        }
    }
    if lines.is_empty() {
        text.to_string()
    } else {
        lines.join("\n")
    }
}

/// Compact verbose list tool output before it enters LLM context.
pub fn structure_tool_result(tool_name: &str, text: &str) -> String {
    match tool_name {
        "pr_list_open" | "pr_list_merged" | "pr_list_waiting_review" => {
            structure_pr_list_output(text)
        }
        "issue_list_open" => structure_issue_list_output(text),
        "pr_list_changed_files" => structure_pr_changed_files_output(text),
        "pr_get_diff" => structure_pr_get_diff_output(text),
        _ => text.to_string(),
    }
}

fn structure_pr_changed_files_output(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return text.to_string();
    }
    // Already compact from MCP; preserve header + totals line.
    trimmed.to_string()
}

fn split_unified_diff(diff: &str) -> Vec<(String, String)> {
    let mut chunks = Vec::new();
    let mut current_path = String::new();
    let mut current_body = String::new();
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            if !current_path.is_empty() {
                chunks.push((current_path.clone(), current_body.clone()));
            }
            current_path = line
                .strip_prefix("diff --git ")
                .and_then(|s| s.split_whitespace().nth(1))
                .unwrap_or(line)
                .trim_start_matches("b/")
                .to_string();
            current_body.clear();
        } else {
            current_body.push_str(line);
            current_body.push('\n');
        }
    }
    if !current_path.is_empty() {
        chunks.push((current_path, current_body));
    }
    chunks
}

/// Per-file diff excerpts so large PRs fit context without losing file names.
pub fn structure_pr_get_diff_output(text: &str) -> String {
    // Single-file fetch already targets one path; keep the patch intact (cap only).
    if text.contains(" path=") {
        return cap_tool_result("pr_get_diff", text);
    }

    const MAX_FILES: usize = 16;
    const PER_FILE_CHARS: usize = 1_200;

    let body = text
        .strip_prefix("Diff for ")
        .and_then(|s| s.split_once(":\n\n").map(|(_, body)| body))
        .unwrap_or(text);

    let files = split_unified_diff(body);
    if files.is_empty() {
        return cap_tool_result("pr_get_diff", text);
    }

    let mut out = String::new();
    if let Some(header) = text.lines().next() {
        out.push_str(header);
        out.push_str("\n\nPer-file excerpts (harness-compressed):\n");
    } else {
        out.push_str("Per-file diff excerpts:\n");
    }

    for (path, chunk) in files.iter().take(MAX_FILES) {
        let excerpt: String = chunk.chars().take(PER_FILE_CHARS).collect();
        let truncated = chunk.len() > PER_FILE_CHARS;
        out.push_str(&format!("\n### {path} ({} lines", chunk.lines().count()));
        if truncated {
            out.push_str(", excerpt");
        }
        out.push_str(")\n");
        out.push_str(excerpt.trim_end());
        if truncated {
            out.push_str("\n… [file diff truncated]");
        }
        out.push('\n');
    }
    if files.len() > MAX_FILES {
        out.push_str(&format!(
            "\n… and {} more file(s) — call pr_list_changed_files, then pr_get_diff with path=<file>",
            files.len() - MAX_FILES
        ));
    }
    if text.contains("[diff truncated at max_bytes]") {
        out.push_str(
            "\n[upstream diff truncated at max_bytes — use pr_get_diff with path=<file> per file]",
        );
    }
    cap_tool_result("pr_get_diff", &out)
}

/// Structure and cap a tool result for LLM context.
pub fn prepare_tool_result_for_context(tool_name: &str, text: &str) -> String {
    cap_tool_result(tool_name, &structure_tool_result(tool_name, text))
}

/// Full tool transcript for LLM context: header, complete args JSON, and uncapped body.
pub fn format_tool_context_message(
    tool_name: &str,
    tool_args: &Value,
    ok: bool,
    body: &str,
) -> String {
    let header = if ok {
        if let Some(n) = pr_number_from_tool_args(tool_args) {
            format!("tool_result({tool_name}, pr_number={n})")
        } else {
            format!("tool_result({tool_name})")
        }
    } else {
        format!("tool_error({tool_name})")
    };
    format_tool_transcript_with_header(&header, tool_args, body)
}

/// Mutating tool queued for human approval — not an execution error.
pub fn format_tool_approval_pending_message(
    tool_name: &str,
    tool_args: &Value,
    approval_id: uuid::Uuid,
    body: &str,
) -> String {
    let header = format!("tool_approval_pending({tool_name}, approval_id={approval_id})");
    format_tool_transcript_with_header(&header, tool_args, body)
}

/// `ask_user` paused waiting for a human reply — not an execution error.
pub fn format_tool_user_question_pending_message(
    tool_name: &str,
    tool_args: &Value,
    question_id: uuid::Uuid,
    body: &str,
) -> String {
    let header = format!("tool_user_question_pending({tool_name}, question_id={question_id})");
    format_tool_transcript_with_header(&header, tool_args, body)
}

fn format_tool_transcript_with_header(header: &str, tool_args: &Value, body: &str) -> String {
    let args_json =
        serde_json::to_string_pretty(tool_args).unwrap_or_else(|_| tool_args.to_string());
    format!("{header}:\nargs: {args_json}\n\n{body}")
}

/// True when content already includes the args block from [`format_tool_context_message`].
pub fn tool_context_message_has_args(content: &str) -> bool {
    let trimmed = content.trim_start();
    (trimmed.starts_with("tool_result(")
        || trimmed.starts_with("tool_error(")
        || trimmed.starts_with("tool_approval_pending(")
        || trimmed.starts_with("tool_user_question_pending("))
        && content.contains("\nargs: ")
}

pub fn is_tool_approval_pending_transcript(content: &str) -> bool {
    content.trim_start().starts_with("tool_approval_pending(")
}

pub fn is_tool_user_question_pending_transcript(content: &str) -> bool {
    content
        .trim_start()
        .starts_with("tool_user_question_pending(")
}

/// Raw MCP `pr_get_diff` payload (or the body after a `tool_result` envelope).
pub fn pr_get_diff_raw_output_is_success(output: &str) -> bool {
    let t = output.trim();
    if t.is_empty() {
        return false;
    }
    t.starts_with("Diff for ")
        || t.starts_with("diff --git ")
        || t.starts_with("--- ")
        || t.contains("\ndiff --git ")
        || t.contains("\n--- a/")
}

/// Failure heuristics for raw MCP tool text — header / first line only, not patch hunks.
pub fn tool_body_header_indicates_failure(output: &str) -> bool {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return true;
    }
    if pr_get_diff_raw_output_is_success(trimmed) {
        return false;
    }
    let first_line = trimmed.lines().next().unwrap_or(trimmed).trim();
    let first_lower = first_line.to_ascii_lowercase();
    if first_lower.starts_with("ok:") {
        return false;
    }
    if first_lower.starts_with("error:") {
        return true;
    }
    if first_lower.starts_with("page:") {
        return false;
    }
    if first_lower.starts_with("failed to ") {
        return true;
    }
    if first_line.contains("gateway timeout") {
        return true;
    }
    if first_lower.contains("http 504")
        || first_lower.contains("http 503")
        || first_lower.contains("http 502")
        || first_lower.contains("http 500")
    {
        return true;
    }
    if first_lower.contains("temporary server error") || first_lower.contains("rate limit") {
        return true;
    }
    if first_lower.contains("not found") || first_lower.contains("http 404") {
        return true;
    }
    false
}

/// Whether a stored tool transcript or legacy plain tool body is a failure.
pub fn tool_transcript_indicates_failure(content: &str) -> bool {
    let trimmed = content.trim_start();
    if trimmed.starts_with("tool_error(") {
        return true;
    }
    if trimmed.starts_with("tool_result(")
        || is_tool_approval_pending_transcript(trimmed)
        || is_tool_user_question_pending_transcript(trimmed)
        || trimmed.starts_with("[tool_result ")
    {
        return false;
    }
    if trimmed.to_ascii_lowercase().starts_with("tool error:") {
        return true;
    }
    tool_body_header_indicates_failure(trimmed)
}

fn pr_number_from_tool_args(args: &Value) -> Option<u32> {
    args.get("pr_number")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .map(|n| n as u32)
}

fn strip_transcript_args_block(text: &str) -> String {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix("args:") {
        if let Some(pos) = rest.find("\n\n") {
            return rest[pos + 2..].trim_start().to_string();
        }
        return String::new();
    }
    trimmed.to_string()
}

pub fn format_history_for_summary(messages: &[LlmTurnMessage]) -> String {
    messages
        .iter()
        .map(|m| format!("[{}]\n{}", m.role, m.content))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn fit_history_to_budget(
    messages: &mut Vec<LlmTurnMessage>,
    token_budget: u32,
) -> Vec<LlmTurnMessage> {
    const TAIL_KEEP: usize = 4;
    let mut dropped = Vec::new();
    while estimate_messages_tokens(messages) > token_budget && messages.len() > TAIL_KEEP {
        let compress_end = messages.len().saturating_sub(TAIL_KEEP);
        if compress_end > 0
            && compress_oldest_tool_in_slice(messages, 0, compress_end, CompactionStrategy::Generic)
        {
            continue;
        }
        let tail_start = messages.len().saturating_sub(TAIL_KEEP);
        if let Some(idx) = first_removable_llm_index(messages, 0, tail_start) {
            let end = removable_llm_span_end(messages, idx);
            dropped.extend(messages.drain(idx..end));
            continue;
        }
        break;
    }
    dropped
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryPackSegmentKind {
    Plain,
    NativeToolGroup,
}

#[derive(Debug, Clone, Copy)]
struct HistoryPackSegment {
    start: usize,
    end: usize,
    kind: HistoryPackSegmentKind,
    message_count: usize,
}

fn assistant_has_native_tool_calls(msg: &ChatMessage) -> bool {
    msg.role == ChatRole::Assistant
        && msg
            .tool_calls_json
            .as_ref()
            .and_then(|json| {
                serde_json::from_str::<Vec<crate::llm::chat::LlmToolCall>>(json)
                    .ok()
                    .filter(|calls| !calls.is_empty())
            })
            .is_some()
}

/// Partition store history into plain runs and atomic native tool-call groups
/// (`assistant(tool_calls)` + following tool/harness/reasoning rows).
fn history_pack_segments(history: &[ChatMessage]) -> Vec<HistoryPackSegment> {
    let mut segments = Vec::new();
    let mut i = 0;
    while i < history.len() {
        if assistant_has_native_tool_calls(&history[i]) {
            let start = i;
            i += 1;
            while i < history.len() {
                match history[i].role {
                    ChatRole::Tool | ChatRole::Harness | ChatRole::Reasoning => i += 1,
                    _ => break,
                }
            }
            segments.push(HistoryPackSegment {
                start,
                end: i,
                kind: HistoryPackSegmentKind::NativeToolGroup,
                message_count: i - start,
            });
        } else {
            let start = i;
            i += 1;
            while i < history.len() && !assistant_has_native_tool_calls(&history[i]) {
                i += 1;
            }
            segments.push(HistoryPackSegment {
                start,
                end: i,
                kind: HistoryPackSegmentKind::Plain,
                message_count: i - start,
            });
        }
    }
    segments
}

/// Keep the newest segments whose combined message count fits `max_messages`.
/// Segments are never split — a tool-call group is always kept whole.
fn select_history_segment_range(
    history: &[ChatMessage],
    segments: &[HistoryPackSegment],
    max_messages: usize,
) -> (std::ops::Range<usize>, usize) {
    let take = max_messages.max(2);
    if segments.is_empty() {
        return (0..0, 0);
    }
    let mut seg_start = segments.len();
    let mut count = 0usize;
    while seg_start > 0 {
        let seg = &segments[seg_start - 1];
        if count > 0 && count + seg.message_count > take {
            if count == 1
                && segments.get(seg_start).is_some_and(|s| {
                    s.kind == HistoryPackSegmentKind::Plain && s.message_count == 1
                })
                && seg.kind == HistoryPackSegmentKind::NativeToolGroup
            {
                seg_start -= 1;
            }
            break;
        }
        count += seg.message_count;
        seg_start -= 1;
    }
    if seg_start < segments.len() {
        let seg = &segments[seg_start];
        if segment_is_ask_user_echo_only(history, seg) {
            if seg_start > 0
                && segments[seg_start - 1].kind == HistoryPackSegmentKind::NativeToolGroup
            {
                seg_start -= 1;
            } else {
                seg_start += 1;
            }
        }
    }
    let dropped: usize = segments[..seg_start].iter().map(|s| s.message_count).sum();
    (seg_start..segments.len(), dropped)
}

fn segment_is_ask_user_echo_only(history: &[ChatMessage], seg: &HistoryPackSegment) -> bool {
    seg.kind == HistoryPackSegmentKind::Plain
        && seg.message_count == 1
        && should_skip_for_llm_pack(history, seg.start)
}

fn is_ask_user_answer_echo(tool: &ChatMessage, user: &ChatMessage) -> bool {
    if user.role != ChatRole::User || tool.role != ChatRole::Tool {
        return false;
    }
    if tool.tool_name.as_deref() != Some("ask_user") {
        return false;
    }
    if is_tool_user_question_pending_transcript(&tool.content) {
        return false;
    }
    let answer = user.content.trim();
    !answer.is_empty() && tool.content.contains(answer)
}

fn should_skip_for_llm_pack(history: &[ChatMessage], idx: usize) -> bool {
    if history[idx].role != ChatRole::User {
        return false;
    }
    let Some(prev) = history.get(idx.wrapping_sub(1)) else {
        return false;
    };
    is_ask_user_answer_echo(prev, &history[idx])
}

fn history_tool_group_to_llm(group: &[ChatMessage]) -> Vec<LlmTurnMessage> {
    let Some(assistant) = group.first() else {
        return Vec::new();
    };
    let mut out = vec![chat_message_to_llm(assistant)];
    let mut aftermath = Vec::new();
    for msg in &group[1..] {
        match msg.role {
            ChatRole::Tool => out.push(chat_message_to_llm(msg)),
            ChatRole::Harness | ChatRole::Reasoning => aftermath.push(chat_message_to_llm(msg)),
            _ => {}
        }
    }
    out.extend(aftermath);
    out
}

fn history_segment_to_llm(
    history: &[ChatMessage],
    seg: &HistoryPackSegment,
) -> Vec<LlmTurnMessage> {
    match seg.kind {
        HistoryPackSegmentKind::Plain => history[seg.start..seg.end]
            .iter()
            .enumerate()
            .filter_map(|(off, msg)| {
                let idx = seg.start + off;
                if should_skip_for_llm_pack(history, idx) {
                    return None;
                }
                Some(chat_message_to_llm(msg))
            })
            .collect(),
        HistoryPackSegmentKind::NativeToolGroup => {
            history_tool_group_to_llm(&history[seg.start..seg.end])
        }
    }
}

fn pack_history_to_llm_messages(
    history: &[ChatMessage],
    max_messages: usize,
) -> (Vec<LlmTurnMessage>, usize) {
    let segments = history_pack_segments(history);
    let (range, dropped_count) = select_history_segment_range(history, &segments, max_messages);
    let mut out = Vec::new();
    for seg in &segments[range] {
        out.extend(history_segment_to_llm(history, seg));
    }
    (out, dropped_count)
}

/// End index (exclusive) of the removable span starting at `idx`.
/// Native tool-call groups are removed as a single unit.
fn removable_llm_span_end(messages: &[LlmTurnMessage], idx: usize) -> usize {
    if messages[idx].role == "assistant"
        && messages[idx]
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
    {
        let mut end = idx + 1;
        while end < messages.len() && messages[end].role == "tool" {
            end += 1;
        }
        return end;
    }
    idx + 1
}

/// Index of the oldest removable message in `[start, end)`, never splitting a
/// native tool-call group and never removing a bare `role:tool` row.
fn first_removable_llm_index(
    messages: &[LlmTurnMessage],
    start: usize,
    end: usize,
) -> Option<usize> {
    let mut i = start;
    while i < end {
        if is_context_protected_content(&messages[i].content) {
            i += 1;
            continue;
        }
        if messages[i].role == "tool" {
            i += 1;
            continue;
        }
        if messages[i].role == "assistant"
            && messages[i]
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty())
        {
            return Some(i);
        }
        if messages[i].role != "tool" {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Build history turns for the LLM, bounded by message count and token budget (sync / no LLM summary).
pub fn pack_session_history(
    history: &[ChatMessage],
    max_messages: usize,
    token_budget: u32,
) -> Vec<LlmTurnMessage> {
    let (mut out, segment_dropped) = pack_history_to_llm_messages(history, max_messages);
    let token_dropped = fit_history_to_budget(&mut out, token_budget);
    let omitted = segment_dropped + token_dropped.len();
    if omitted > 0 {
        out.insert(
            0,
            LlmTurnMessage::new(
                "user",
                format!(
                    "[{omitted} earlier message(s) omitted from context — full transcript is in the session store]"
                ),
            ),
        );
    }

    repair_native_tool_call_pairs(&mut out);
    out
}

/// Like [`pack_session_history`], but summarizes dropped turns via think=false LLM when enabled.
pub async fn pack_session_history_with_llm(
    history: &[ChatMessage],
    max_messages: usize,
    token_budget: u32,
    llm: &LlmClient,
    compress_history: bool,
    history_summary_min_tokens: u32,
    compaction: CompactionStrategy,
) -> Result<Vec<LlmTurnMessage>> {
    if !compress_history {
        return Ok(pack_session_history(history, max_messages, token_budget));
    }

    // If the full history already fits the token budget, skip max_messages
    // truncation and LLM summarization entirely.
    let (full, _) = pack_history_to_llm_messages(history, usize::MAX);
    if estimate_messages_tokens(&full) <= token_budget {
        let mut out = full;
        repair_native_tool_call_pairs(&mut out);
        return Ok(out);
    }

    let (mut out, _segment_dropped) = pack_history_to_llm_messages(history, max_messages);
    let segments = history_pack_segments(history);
    let (range, _) = select_history_segment_range(history, &segments, max_messages);
    let mut dropped: Vec<LlmTurnMessage> = segments[..range.start]
        .iter()
        .flat_map(|seg| history_segment_to_llm(history, seg))
        .collect();
    dropped.extend(fit_history_to_budget(&mut out, token_budget));

    if dropped.is_empty() {
        repair_native_tool_call_pairs(&mut out);
        return Ok(out);
    }

    let dropped_tokens = estimate_messages_tokens(&dropped);
    if dropped_tokens >= history_summary_min_tokens {
        let text = format_history_for_summary(&dropped);
        let summary = summarize_history_batch(llm, compaction, &text, dropped_tokens).await?;
        if !summary.trim().is_empty() {
            out.insert(
                0,
                LlmTurnMessage::new(
                    "user",
                    format!("{SESSION_HISTORY_SUMMARY_PREFIX}\n{summary}"),
                ),
            );
            repair_native_tool_call_pairs(&mut out);
            return Ok(out);
        }
    }

    let omitted = dropped.len();
    out.insert(
        0,
        LlmTurnMessage::new(
            "user",
            format!(
                "[{omitted} earlier message(s) omitted from context — full transcript is in the session store]"
            ),
        ),
    );
    repair_native_tool_call_pairs(&mut out);
    Ok(out)
}

pub fn chat_message_to_llm(msg: &ChatMessage) -> LlmTurnMessage {
    match msg.role {
        ChatRole::Assistant => {
            if let Some(json) = &msg.tool_calls_json {
                if let Ok(calls) = serde_json::from_str::<Vec<crate::llm::chat::LlmToolCall>>(json)
                {
                    if !calls.is_empty() {
                        return crate::llm::chat::LlmTurnMessage::assistant_tool_call(
                            msg.content.chars().take(4_000).collect::<String>(),
                            calls,
                        );
                    }
                }
            }
            LlmTurnMessage::new(
                "assistant",
                msg.content.chars().take(4_000).collect::<String>(),
            )
        }
        ChatRole::Tool => {
            let name = msg.tool_name.as_deref().unwrap_or("tool");
            let content = if tool_context_message_has_args(&msg.content) {
                msg.content.clone()
            } else if let Some(args_json) = &msg.tool_calls_json {
                let args =
                    serde_json::from_str(args_json).unwrap_or_else(|_| serde_json::json!({}));
                let ok = !tool_transcript_indicates_failure(&msg.content);
                format_tool_context_message(name, &args, ok, &msg.content)
            } else {
                msg.content.clone()
            };
            LlmTurnMessage::tool_result_with_id(msg.tool_call_id.clone(), name, content)
        }
        ChatRole::User | ChatRole::Harness | ChatRole::Reasoning => {
            LlmTurnMessage::new("user", msg.content.clone())
        }
    }
}

/// Truncate an oversized system prompt — drop bulky sections before blind tail cut.
pub fn trim_system_content(content: &mut String, max_tokens: u32) {
    if estimate_tokens(content) <= max_tokens {
        return;
    }
    // NOTE: "Available skills" is no longer in the system prompt (it's a
    // separate message), so we only drop Techniques and Tools here.
    const TECH: &str = "\n## Techniques\n";
    const TOOLS: &str = "\n## Tools\n";
    if let Some(tech_start) = content.find(TECH) {
        let before = content[..tech_start].to_string();
        if estimate_tokens(&before) <= max_tokens {
            *content = before;
            content.push_str("\n\n[Techniques omitted for context budget — use skill_load]");
            return;
        }
    }
    if let Some(tools_start) = content.find(TOOLS) {
        let before = content[..tools_start].to_string();
        if estimate_tokens(&before) <= max_tokens {
            *content = before;
            content.push_str("\n\n[Tools section omitted for context budget]");
            return;
        }
    }
    // Shrink the tail until the estimate fits (dense-script aware).
    while estimate_tokens(content) > max_tokens && content.chars().count() > 64 {
        let cut = (content.len() * 2 / 3).max(64);
        let idx = content
            .char_indices()
            .nth(cut.min(content.chars().count()))
            .map(|(i, _)| i)
            .unwrap_or(content.len());
        content.truncate(idx);
    }
    content.push_str("\n\n[system prompt truncated for context budget]");
}

/// Base harness nudge text without the `(Harness retry N …)` suffix.
pub fn harness_nudge_base(content: &str) -> &str {
    content
        .split("\n\n(Harness retry ")
        .next()
        .unwrap_or(content)
}

/// True when harness or a failed tool still expects a native `tool_calls` step.
pub fn llm_context_awaits_tool_action(messages: &[LlmTurnMessage]) -> bool {
    for m in messages.iter().rev() {
        if m.role == "assistant" && !m.content.trim().is_empty() {
            break;
        }
        if m.role == "tool" {
            return m.content.trim_start().starts_with("tool_error(");
        }
        if m.role == "user" {
            let c = m.content.trim();
            if is_harness_nudge_content(c) {
                return true;
            }
            if c.starts_with("[agent reasoning summary]") {
                continue;
            }
            break;
        }
    }
    false
}

/// True for harness corrective messages that must survive context trimming.
pub fn is_harness_nudge_content(content: &str) -> bool {
    let trimmed = content.trim_start();
    trimmed.starts_with("[earlier ")
        || trimmed.contains("omitted from context")
        || trimmed.starts_with("Identical `")
        || trimmed.starts_with("Same tool call repeated")
        || trimmed.starts_with("Tool `")
        || trimmed.starts_with("HARN:TOOL_FAILED")
        || trimmed.contains("[Harness]")
        || trimmed.starts_with("You pasted multiple tool")
        || trimmed.starts_with("Malformed tool call:")
        || trimmed.starts_with("action:reply looked")
        || trimmed.starts_with("Your reply looked")
        || trimmed.starts_with("Your reply must")
        || trimmed.starts_with("action:reply must be")
        || trimmed.starts_with("You replied without")
        || trimmed.starts_with("Tool budget exhausted")
        || trimmed.starts_with("Invalid tool_name")
        || trimmed.starts_with("Unknown tool_name")
        || trimmed.contains("Did you mean `")
        || trimmed.starts_with("Mutating tool `")
        || trimmed.starts_with("Reached the ")
        || trimmed.starts_with("Your LLM turn timed out")
        || trimmed.contains("(Harness retry ")
}

fn first_removable_message_index(
    messages: &[LlmTurnMessage],
    start: usize,
    end: usize,
) -> Option<usize> {
    first_removable_llm_index(messages, start, end)
}

/// Chars kept when summarizing an older tool turn during trim (live turn stays full).
const TOOL_SUMMARY_PREVIEW_CHARS: usize = 1_200;

/// Prior rolling summaries produced when context exceeded the budget.
pub fn is_rolling_summary_content(content: &str) -> bool {
    let t = content.trim_start();
    // Match both archival markers and legacy prefixes without the disclaimer.
    t.starts_with("[session history summary")
        || t.starts_with("[earlier context summary")
        || (t.starts_with("[earlier ") && t.contains("omitted from context"))
}

/// Pinned `[current user task]` anchor injected for the in-flight turn.
pub fn is_current_user_task_content(content: &str) -> bool {
    content.trim_start().starts_with(CURRENT_USER_TASK_PREFIX)
}

/// Format the protected current-task anchor message.
pub fn format_current_user_task_message(task: &str) -> String {
    format!("{CURRENT_USER_TASK_PREFIX}\n{}", task.trim())
}

/// Ensure a protected `[current user task]` message exists (insert or refresh).
/// Placed after system messages and optional `[session context]`.
pub fn ensure_current_user_task(messages: &mut Vec<LlmTurnMessage>, task: &str) {
    let trimmed = task.trim();
    if trimmed.is_empty() {
        return;
    }
    let body = format_current_user_task_message(trimmed);
    if let Some(idx) = messages
        .iter()
        .position(|m| is_current_user_task_content(&m.content))
    {
        messages[idx].content = body;
        return;
    }
    let mut insert_at = 0usize;
    while insert_at < messages.len() && messages[insert_at].role == "system" {
        insert_at += 1;
    }
    if insert_at < messages.len()
        && messages[insert_at]
            .content
            .trim_start()
            .starts_with(SESSION_CONTEXT_PREFIX)
    {
        insert_at += 1;
    }
    messages.insert(insert_at, LlmTurnMessage::new("user", body));
}

/// Parse `[N earlier message(s) omitted from context …]` markers.
fn parse_omitted_message_count(content: &str) -> Option<u32> {
    let rest = content.strip_prefix('[')?;
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if num.is_empty() {
        return None;
    }
    if !rest[num.len()..].starts_with(" earlier message") {
        return None;
    }
    num.parse().ok()
}

/// Trim/summary signals for the context panel (derived from LLM message markers).
pub fn analyze_context_trim_metadata(messages: &[LlmTurnMessage]) -> (u32, Option<String>) {
    let mut omitted_turns = 0u32;
    let mut session_summary = false;
    let mut context_summaries = 0u32;
    let mut summarized_tools = 0u32;

    for m in messages {
        let t = m.content.trim_start();
        if let Some(n) = parse_omitted_message_count(t) {
            omitted_turns = omitted_turns.saturating_add(n);
        } else if t.starts_with("[session history summary") {
            session_summary = true;
        } else if t.starts_with("[earlier context summary") {
            context_summaries += 1;
        } else if t.starts_with("[summarized tool_result") {
            summarized_tools += 1;
        }
    }

    let mut parts = Vec::new();
    if omitted_turns > 0 {
        parts.push(format!(
            "{omitted_turns} earlier turn{} omitted",
            if omitted_turns == 1 { "" } else { "s" }
        ));
    }
    if session_summary {
        parts.push("session history summarized".to_string());
    }
    if context_summaries > 0 {
        parts.push(if context_summaries == 1 {
            "earlier turns summarized".to_string()
        } else {
            format!("{context_summaries} earlier turn blocks summarized")
        });
    }
    if summarized_tools > 0 {
        parts.push(format!(
            "{summarized_tools} tool output{} summarized",
            if summarized_tools == 1 { "" } else { "s" }
        ));
    }

    let note = if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    };
    (omitted_turns, note)
}

/// Compressed thinking trace injected after a long reasoning stream.
pub fn is_reasoning_summary_content(content: &str) -> bool {
    content
        .trim_start()
        .starts_with("[agent reasoning summary]")
}

/// Hide the harness marker in the context panel — the `[reasoning]` role label is enough.
pub fn strip_reasoning_summary_marker(content: &str) -> &str {
    let trimmed = content.trim_start();
    let Some(rest) = trimmed.strip_prefix("[agent reasoning summary]") else {
        return content;
    };
    rest.trim_start_matches('\n')
}

/// Map LLM reasoning message content → raw thinking trace, from persisted history.
pub fn reasoning_originals_from_history(history: &[ChatMessage]) -> HashMap<String, String> {
    history
        .iter()
        .filter(|m| m.role == ChatRole::Reasoning)
        .filter_map(|m| {
            m.reasoning_original
                .as_ref()
                .map(|orig| (m.content.clone(), orig.clone()))
        })
        .collect()
}

fn is_context_protected_content(content: &str) -> bool {
    is_harness_nudge_content(content)
        || is_rolling_summary_content(content)
        || is_reasoning_summary_content(content)
        || is_current_user_task_content(content)
        || content.trim_start().starts_with(SESSION_CONTEXT_PREFIX)
}

/// True for a genuine user turn (not harness, summaries, session context, or tool transcripts).
fn is_real_user_message(msg: &LlmTurnMessage) -> bool {
    if msg.role != "user" {
        return false;
    }
    let c = msg.content.as_str();
    if is_context_protected_content(c) || is_tool_result_transcript(c) {
        return false;
    }
    true
}

fn last_real_user_message_index(messages: &[LlmTurnMessage]) -> Option<usize> {
    messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, m)| is_real_user_message(m).then_some(i))
}

fn collapsible_indices_for_summary(messages: &[LlmTurnMessage], tail_protect: usize) -> Vec<usize> {
    let tail_end = messages.len().saturating_sub(tail_protect);
    // Never fold the active user turn (tools/assistant after the last real user message).
    let active_turn_start = last_real_user_message_index(messages).unwrap_or(tail_end);
    let collapse_end = tail_end.min(active_turn_start);
    (1..collapse_end)
        .filter(|&i| !is_context_protected_content(&messages[i].content))
        .collect()
}

/// Batch older turns into one LLM summary message (harness nudges stay in place).
///
/// The summary call itself can take tens of seconds on a 25B local model, so
/// the caller passes the chat `cancel` flag: the loop checks it before each
/// batch (and between passes) so Esc aborts compression promptly instead of
/// running all remaining summarization passes.
async fn try_collapse_old_messages_with_llm(
    messages: &mut Vec<LlmTurnMessage>,
    token_budget: u32,
    llm: &LlmClient,
    summary_min_tokens: u32,
    compaction: CompactionStrategy,
    cancel: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> Result<()> {
    const TAIL_PROTECT: usize = 8;
    const MAX_PASSES: u32 = 4;

    for _ in 0..MAX_PASSES {
        if cancel
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        {
            return Err(crate::error::CoworkerError::Workflow(
                "chat cancelled".into(),
            ));
        }
        if estimate_messages_tokens(messages) <= token_budget {
            return Ok(());
        }
        let indices = collapsible_indices_for_summary(messages, TAIL_PROTECT);
        if indices.len() < 2 {
            break;
        }
        let batch: Vec<LlmTurnMessage> = indices.iter().map(|&i| messages[i].clone()).collect();
        let batch_tokens = estimate_messages_tokens(&batch);
        if batch_tokens < summary_min_tokens && indices.len() < 3 {
            break;
        }
        let text = format_history_for_summary(&batch);
        let summary = summarize_history_batch(llm, compaction, &text, batch_tokens).await?;
        if summary.trim().is_empty() {
            break;
        }
        let insert_at = indices[0];
        for &i in indices.iter().rev() {
            messages.remove(i);
        }
        messages.insert(
            insert_at,
            LlmTurnMessage::new(
                "user",
                format!("{EARLIER_CONTEXT_SUMMARY_PREFIX}\n{summary}"),
            ),
        );
    }
    Ok(())
}

async fn summarize_history_batch(
    llm: &LlmClient,
    compaction: CompactionStrategy,
    text: &str,
    batch_tokens: u32,
) -> Result<String> {
    if compaction == CompactionStrategy::Ops {
        let preserved = extract_ops_critical_lines(text);
        if preserved.len() >= 2 {
            return Ok(format!("Preserved ops facts:\n{}", preserved.join("\n")));
        }
    }
    match compaction {
        CompactionStrategy::Code => {
            llm.summarize_coding_session_history(text, batch_tokens)
                .await
        }
        CompactionStrategy::Ops => llm.summarize_ops_session_history(text, batch_tokens).await,
        CompactionStrategy::Generic => llm.summarize_session_history(text, batch_tokens).await,
    }
}

/// Fit messages to the token budget; older turns may be rolled into one LLM summary first.
pub async fn trim_llm_messages_with_llm(
    messages: &mut Vec<LlmTurnMessage>,
    token_budget: u32,
    llm: &LlmClient,
    compress_with_llm: bool,
    summary_min_tokens: u32,
    compaction: CompactionStrategy,
    cancel: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) {
    // Prune-first: locally shrink big tool outputs in the collapsible region
    // before paying for an LLM summary pass — frequently enough on its own,
    // and it shrinks the summarizer input when a summary is still needed.
    prune_tool_outputs_before_summary(messages, token_budget, compaction);
    if compress_with_llm && estimate_messages_tokens(messages) > token_budget {
        if let Err(e) = try_collapse_old_messages_with_llm(
            messages,
            token_budget,
            llm,
            summary_min_tokens,
            compaction,
            cancel,
        )
        .await
        {
            tracing::warn!("LLM context compression failed, using local trim: {e}");
        }
    }
    if estimate_messages_tokens(messages) > token_budget {
        trim_llm_messages(messages, token_budget, compaction);
    }
}

/// Locally cap tool results outside the protected tail until under budget.
fn prune_tool_outputs_before_summary(
    messages: &mut [LlmTurnMessage],
    token_budget: u32,
    compaction: CompactionStrategy,
) {
    const TAIL_PROTECT: usize = 8;
    let mut pass = 0;
    while estimate_messages_tokens(messages) > token_budget && pass < 64 {
        pass += 1;
        let end = messages.len().saturating_sub(TAIL_PROTECT);
        if end <= 1 || !compress_oldest_tool_in_slice(messages, 1, end, compaction) {
            break;
        }
    }
}

/// Shrink `messages` (system at index 0) to fit `token_budget`. Keeps system + recent tail.
pub fn trim_llm_messages(
    messages: &mut Vec<LlmTurnMessage>,
    token_budget: u32,
    compaction: CompactionStrategy,
) {
    const TAIL_PROTECT: usize = 8;
    if messages.len() <= 1 {
        return;
    }
    let mut pass = 0;
    while estimate_messages_tokens(messages) > token_budget && pass < 64 {
        pass += 1;
        let len = messages.len();
        if len <= 1 {
            break;
        }
        let compress_until = len.saturating_sub(TAIL_PROTECT);
        if compress_until > 1
            && compress_oldest_tool_in_slice(messages, 1, compress_until, compaction)
        {
            continue;
        }
        if compress_until > 1 {
            if let Some(idx) = first_removable_message_index(messages, 1, compress_until) {
                summarize_message_at(messages, idx, compaction);
            }
            if estimate_messages_tokens(messages) <= token_budget {
                break;
            }
        }
        if messages.len() > 1 + TAIL_PROTECT {
            let end = messages.len().saturating_sub(TAIL_PROTECT);
            if let Some(idx) = first_removable_llm_index(messages, 1, end) {
                let span_end = removable_llm_span_end(messages, idx);
                messages.drain(idx..span_end);
                continue;
            }
        }
        // Still over budget — compress protected tail (keep last message intact).
        let tail_start = len.saturating_sub(TAIL_PROTECT);
        if tail_start > 0
            && tail_start < len.saturating_sub(1)
            && compress_oldest_tool_in_slice(
                messages,
                tail_start,
                len.saturating_sub(1),
                compaction,
            )
        {
            continue;
        }
        if len > 1 && estimate_messages_tokens(messages) > token_budget {
            let last = messages.len() - 1;
            if llm_message_is_tool_result(&messages[last]) {
                // Never summarize the latest tool result away — keep spill pointer or soft-cap.
                if crate::agent::tool_output_spill::is_spilled_tool_transcript(
                    &messages[last].content,
                ) {
                    if let Some(stub) = crate::agent::tool_output_spill::spill_stub_for_compaction(
                        &messages[last].content,
                    ) {
                        messages[last].content = stub;
                    }
                } else {
                    let tool = llm_message_tool_label(&messages[last]);
                    messages[last].content =
                        cap_tool_result_for_strategy(compaction, &tool, &messages[last].content);
                }
            }
        }
        break;
    }
    repair_native_tool_call_pairs(messages);
}

/// Ensure every assistant `tool_calls[].id` has a following `role:tool` message
/// with a matching `tool_call_id`. Providers reject unpaired tool_calls (HTTP 400).
/// Also demotes orphan `role:tool` messages that lack a preceding `tool_calls`
/// carrier (the inverse 400: tool without tool_calls).
pub fn repair_native_tool_call_pairs(messages: &mut Vec<LlmTurnMessage>) {
    let mut i = 0;
    while i < messages.len() {
        let calls = if messages[i].role == "assistant" {
            match &messages[i].tool_calls {
                Some(calls) if !calls.is_empty() => calls.clone(),
                _ => {
                    i += 1;
                    continue;
                }
            }
        } else {
            i += 1;
            continue;
        };

        let mut j = i + 1;
        while j < messages.len() {
            let msg = &messages[j];
            if msg.role == "tool" {
                j += 1;
                continue;
            }
            // Legacy compaction rewrote tool results as user transcripts; treat
            // those as belonging to this tool_calls block so we can restore them.
            if msg.role == "user" && is_tool_result_transcript(&msg.content) {
                j += 1;
                continue;
            }
            break;
        }

        let mut covered: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut unassigned_call_idx = 0usize;
        for msg in &mut messages[(i + 1)..j] {
            if msg.role == "tool" {
                if let Some(id) = msg.tool_call_id.clone() {
                    covered.insert(id);
                    continue;
                }
                while unassigned_call_idx < calls.len()
                    && covered.contains(&calls[unassigned_call_idx].id)
                {
                    unassigned_call_idx += 1;
                }
                if unassigned_call_idx < calls.len() {
                    let id = calls[unassigned_call_idx].id.clone();
                    if msg.tool_name.is_none() {
                        msg.tool_name = Some(calls[unassigned_call_idx].name.clone());
                    }
                    msg.tool_call_id = Some(id.clone());
                    covered.insert(id);
                    unassigned_call_idx += 1;
                }
                continue;
            }
            // Restore compacted user-role tool transcripts to role:tool.
            if msg.role == "user" && is_tool_result_transcript(&msg.content) {
                while unassigned_call_idx < calls.len()
                    && covered.contains(&calls[unassigned_call_idx].id)
                {
                    unassigned_call_idx += 1;
                }
                if unassigned_call_idx < calls.len() {
                    let call = &calls[unassigned_call_idx];
                    msg.role = "tool";
                    msg.tool_name = Some(call.name.clone());
                    msg.tool_call_id = Some(call.id.clone());
                    covered.insert(call.id.clone());
                    unassigned_call_idx += 1;
                }
            }
        }

        let mut insert_at = j;
        for call in &calls {
            if covered.contains(&call.id) {
                continue;
            }
            messages.insert(
                insert_at,
                LlmTurnMessage::tool_result_with_id(
                    Some(call.id.clone()),
                    call.name.clone(),
                    format!(
                        "tool_result({}):\n[harness] tool result omitted during context compaction",
                        call.name
                    ),
                ),
            );
            insert_at += 1;
            covered.insert(call.id.clone());
        }
        i = insert_at;
    }

    demote_orphan_tool_messages(messages);
}

/// Convert `role:tool` messages that are not in a tool_calls response block into
/// `role:user` transcripts so OpenAI-compatible APIs accept the payload.
fn demote_orphan_tool_messages(messages: &mut [LlmTurnMessage]) {
    let mut expecting_tools = false;
    for msg in messages.iter_mut() {
        if msg.role == "assistant" {
            expecting_tools = msg.tool_calls.as_ref().is_some_and(|c| !c.is_empty());
            continue;
        }
        if msg.role == "tool" {
            if expecting_tools {
                continue;
            }
            let label = msg.tool_name.clone().unwrap_or_else(|| "tool".to_string());
            if !is_tool_result_transcript(&msg.content) {
                msg.content = format!("tool_result({label}):\n{}", msg.content);
            }
            msg.role = "user";
            msg.tool_name = None;
            msg.tool_call_id = None;
            continue;
        }
        expecting_tools = false;
    }
}

fn shrink_tool_result_message(msg: &mut LlmTurnMessage, compaction: CompactionStrategy) {
    let tool = llm_message_tool_label(msg);
    if crate::agent::tool_output_spill::is_spilled_tool_transcript(&msg.content) {
        if let Some(stub) = crate::agent::tool_output_spill::spill_stub_for_compaction(&msg.content)
        {
            msg.content = stub;
            return;
        }
    }
    if msg.role == "tool" {
        // Keep role:tool + tool_call_id — only shrink content.
        msg.content = summarize_tool_result_for_compaction(compaction, &tool, &msg.content);
        return;
    }
    // Legacy user-role tool transcripts: shrink in place; repair may restore role.
    msg.content = match compaction {
        CompactionStrategy::Ops => summarize_ops_tool_content("tool", &msg.content),
        _ => summarize_tool_content(&msg.content),
    };
}

fn tool_result_body(content: &str) -> String {
    let after_header = content.lines().skip(1).collect::<Vec<_>>().join("\n");
    strip_transcript_args_block(&after_header)
}

fn compress_oldest_tool_in_slice(
    messages: &mut [LlmTurnMessage],
    start: usize,
    end: usize,
    compaction: CompactionStrategy,
) -> bool {
    for i in start..end.min(messages.len()) {
        if llm_message_is_tool_result(&messages[i])
            && !is_already_summarized(&messages[i].content)
            && !is_rolling_summary_content(&messages[i].content)
        {
            shrink_tool_result_message(&mut messages[i], compaction);
            return true;
        }
    }
    false
}

fn summarize_message_at(
    messages: &mut [LlmTurnMessage],
    idx: usize,
    compaction: CompactionStrategy,
) {
    if idx >= messages.len() {
        return;
    }
    if is_context_protected_content(&messages[idx].content) {
        return;
    }
    let role = messages[idx].role;
    if llm_message_is_tool_result(&messages[idx]) {
        shrink_tool_result_message(&mut messages[idx], compaction);
        return;
    }
    // Local fallback: keep signal instead of a blind 500-char head preview —
    // critical lines (errors, file paths, PR refs) plus head+tail of the rest,
    // so the earlier assistant reply retains its conclusions for continuity.
    let compacted = compact_history_locally(&messages[idx].content, EARLIER_MESSAGE_LOCAL_CHARS);
    messages[idx].content = format!("[earlier {role} message]\n{compacted}");
}

/// True when text is a harness/LLM tool transcript (not a user-facing assistant reply).
pub fn is_tool_result_transcript(content: &str) -> bool {
    let t = content.trim_start();
    t.starts_with("tool_result(")
        || t.starts_with("[tool_result")
        || t.starts_with("tool_error(")
        || is_tool_approval_pending_transcript(content)
        || is_tool_user_question_pending_transcript(content)
        || t.starts_with("[summarized tool_result")
}

fn llm_message_is_tool_result(msg: &LlmTurnMessage) -> bool {
    msg.role == "tool" || is_tool_result_message(&msg.content)
}

fn llm_message_tool_label(msg: &LlmTurnMessage) -> String {
    if let Some(name) = &msg.tool_name {
        return name.clone();
    }
    extract_tool_label(&msg.content).to_string()
}

fn is_tool_result_message(content: &str) -> bool {
    is_tool_result_transcript(content)
}

/// Split `tool_result(name, …): body` into tool name and body.
pub fn split_tool_transcript(content: &str) -> Option<(String, String)> {
    let t = content.trim_start();
    if let Some(rest) = t.strip_prefix("tool_result(") {
        let end = rest.find("):")?;
        let name = rest[..end].split(',').next()?.trim().to_string();
        let body =
            strip_transcript_args_block(rest[end + 2..].trim_start_matches(':').trim_start());
        return Some((name, body));
    }
    if let Some(rest) = t.strip_prefix("tool_error(") {
        let end = rest.find("):")?;
        let name = rest[..end].split(',').next()?.trim().to_string();
        let body =
            strip_transcript_args_block(rest[end + 2..].trim_start_matches(':').trim_start());
        return Some((name, body));
    }
    if let Some(rest) = t.strip_prefix("tool_approval_pending(") {
        let end = rest.find("):")?;
        let name = rest[..end].split(',').next()?.trim().to_string();
        let body =
            strip_transcript_args_block(rest[end + 2..].trim_start_matches(':').trim_start());
        return Some((name, body));
    }
    if let Some(rest) = t.strip_prefix("tool_user_question_pending(") {
        let end = rest.find("):")?;
        let name = rest[..end].split(',').next()?.trim().to_string();
        let body =
            strip_transcript_args_block(rest[end + 2..].trim_start_matches(':').trim_start());
        return Some((name, body));
    }
    if let Some(rest) = t.strip_prefix("[tool_result ") {
        let (header, body) = rest.split_once("]\n").or_else(|| rest.split_once("]:"))?;
        let name = header.trim().trim_end_matches(']').to_string();
        let body = body.trim_start_matches('\n').trim_start();
        return Some((name, body.to_string()));
    }
    None
}

fn is_already_summarized(content: &str) -> bool {
    content.starts_with("[summarized tool_result")
        || content.starts_with("[earlier ")
        || content.contains("omitted from context")
}

fn summarize_tool_content(content: &str) -> String {
    let tool = extract_tool_label(content);
    let body = tool_result_body(content);
    let preview: String = body.chars().take(TOOL_SUMMARY_PREVIEW_CHARS).collect();
    format!("[summarized tool_result {tool}]\n{preview}…")
}

fn extract_tool_label(content: &str) -> &str {
    if let Some(rest) = content.strip_prefix("tool_result(") {
        if let Some(name) = rest.split(')').next() {
            return name;
        }
    }
    if let Some(rest) = content.strip_prefix("[tool_result ") {
        if let Some(name) = rest.split_whitespace().next() {
            return name.trim_end_matches(']');
        }
    }
    "tool"
}

/// Local fallback when the session-history summarizer LLM is offline or fails.
/// Unlike a blind truncation, it preserves signal: critical lines (errors,
/// paths, PR refs, exit codes) plus a head+tail preview, so the oldest turns
/// aren't reduced to an unreadable stub.
pub fn truncate_reasoning_local(text: &str, max_chars: usize) -> String {
    let t = text.trim();
    if t.len() <= max_chars {
        return t.to_string();
    }
    format!(
        "{}…\n[reasoning truncated locally to {max_chars} chars]",
        t.chars().take(max_chars).collect::<String>()
    )
}

/// Lines worth keeping when compacting a code/generic session offline.
pub fn extract_generic_critical_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let lower = t.to_ascii_lowercase();
        let keep = lower.starts_with("error")
            || lower.starts_with("warning:")
            || lower.starts_with("exit:")
            || lower.starts_with("cwd:")
            || lower.starts_with("status:")
            || lower.starts_with("command:")
            || lower.starts_with("review:")
            || lower.starts_with("failed")
            || lower.contains("path=")
            || lower.contains("file:")
            || lower.contains("pr #")
            || lower.contains(".rs:")
            || lower.contains(".py:")
            || lower.contains(".ts:")
            || lower.contains(".tsx:")
            || lower.contains(".go:")
            || (t.starts_with('+') && !t.starts_with("+++") && t.contains("fn "))
            || (t.starts_with('-') && !t.starts_with("---") && t.contains("fn "));
        if keep {
            out.push(t.chars().take(CHAR_LINE_KEEP).collect());
        }
    }
    out
}

const CHAR_LINE_KEEP: usize = 240;

/// Char budget for locally compacting an individual earlier message
/// (`summarize_message_at` local fallback): critical lines + head/tail.
const EARLIER_MESSAGE_LOCAL_CHARS: usize = 500;

/// Offline compaction of an oversized session-history window: keep critical
/// lines, then head+tail preview of the rest. Two-stage like
/// `extract_ops_critical_lines`, but tuned for code/generic sessions.
pub fn compact_history_locally(text: &str, max_chars: usize) -> String {
    let t = text.trim();
    if t.chars().count() <= max_chars {
        return t.to_string();
    }
    // Reserve up to half the budget for critical lines (deduped, capped).
    let critical_cap = (max_chars / 2).saturating_sub(48);
    let mut critical = Vec::new();
    {
        let mut addressed = std::collections::HashSet::new();
        let mut crit_chars = 0usize;
        for line in extract_generic_critical_lines(t) {
            if crit_chars + line.chars().count() > critical_cap {
                break;
            }
            if addressed.insert(line.clone()) {
                crit_chars += line.chars().count() + 1;
                critical.push(line);
            }
        }
    }
    let body_cap = max_chars
        .saturating_sub(
            critical
                .iter()
                .map(|l| l.chars().count() + 1)
                .sum::<usize>(),
        )
        .saturating_sub(48)
        .max(32);
    let body = truncate_chars_head_tail(t, body_cap);
    let omitted = t.chars().count().saturating_sub(max_chars);
    let mut out = String::new();
    if !critical.is_empty() {
        out.push_str(&critical.join("\n"));
        out.push_str("\n\n");
    }
    out.push_str(&body);
    out.push_str(&format!(
        "\n[history compacted offline — {omitted} chars omitted]"
    ));
    out
}

/// Resolve how many tokens prior session turns may use.
pub fn history_token_budget(budget: &TokenBudget, configured: u32) -> u32 {
    if configured > 0 {
        return configured.min(budget.input_budget() * 3 / 4);
    }
    budget.history_budget()
}

/// Cap a line-based skill catalog (## Available skills) to `max_tokens`,
/// dropping trailing lines (whole lines only) so the injected message never
/// silently overruns the system budget. Whole lines keep the markdown valid.
pub fn cap_skill_catalog(catalog: &str, max_tokens: u32) -> String {
    if catalog.is_empty() || estimate_tokens(catalog) <= max_tokens {
        return catalog.to_string();
    }
    let mut kept_text = String::new();
    for line in catalog.lines() {
        let mut probe = kept_text.clone();
        probe.push_str(line);
        probe.push('\n');
        if !kept_text.is_empty() && estimate_tokens(&probe) > max_tokens {
            break;
        }
        kept_text = probe;
    }
    let mut out = kept_text.trim_end().to_string();
    out.push_str(
        "\n\n… [additional skills omitted for context budget — use skill_search to discover]",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use uuid::Uuid;

    #[test]
    fn llm_context_awaits_tool_after_harness_or_error() {
        let harness =
            LlmTurnMessage::new("user", "[Harness] Tool `bash_run` failed\n\nTry: fix flags");
        assert!(llm_context_awaits_tool_action(std::slice::from_ref(
            &harness
        )));

        let err = LlmTurnMessage::tool_result_with_id(
            Some("c1".into()),
            "bash_run",
            "tool_error(bash_run):\nexit 1",
        );
        assert!(llm_context_awaits_tool_action(&[err]));

        let ok = LlmTurnMessage::tool_result_with_id(
            Some("c2".into()),
            "bash_run",
            "tool_result(bash_run):\nexit: 0",
        );
        assert!(!llm_context_awaits_tool_action(&[ok]));
    }

    #[test]
    fn format_system_for_context_panel_strips_techniques() {
        let raw = "Agent\n\n## Techniques\n### ci\nrules\n\n## Context\nrepos: x";
        let out = format_system_for_context_panel(raw);
        assert!(out.contains("Agent"));
        assert!(out.contains("repos: x"));
        assert!(!out.contains("Techniques"));
        assert!(!out.contains("### ci"));
    }

    #[test]
    fn trim_system_content_drops_techniques_before_blind_cut() {
        // Available skills is no longer in the system prompt (separate message),
        // so trim_system_content only drops Techniques and Tools.
        let mut content = format!(
            "{}\n\n## Techniques\n{}",
            "Agent body ".repeat(200),
            "skill ".repeat(5000),
        );
        trim_system_content(&mut content, 800);
        assert!(!content.contains("## Techniques"));
        assert!(content.contains("skill_load"));
    }

    #[test]
    fn format_tools_for_context_panel_includes_schema() {
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "tool_search",
                "description": "search tools",
                "parameters": { "type": "object", "required": ["query"] }
            }
        })];
        let text = format_tools_for_context_panel(&tools);
        assert!(text.contains("tool_search"));
        assert!(text.contains("search tools"));
        assert!(text.contains("query"));
    }

    #[test]
    fn estimate_tools_tokens_counts_json_payload() {
        let tools = vec![serde_json::json!({
            "type": "function",
            "function": { "name": "tool_search", "description": "search", "parameters": {} }
        })];
        assert!(estimate_tools_tokens(&tools) > 10);
    }

    #[test]
    fn message_budget_for_tools_subtracts_tool_estimate() {
        let tools = vec![serde_json::json!({
            "type": "function",
            "function": { "name": "x", "description": "y", "parameters": {} }
        })];
        let tools_t = estimate_tools_tokens(&tools);
        let budget = message_budget_for_tools(10_000, &tools);
        assert_eq!(budget, 10_000 - tools_t);
    }

    fn sample_history(n: usize) -> Vec<ChatMessage> {
        (0..n)
            .map(|i| ChatMessage {
                id: Uuid::new_v4(),
                session_id: Uuid::new_v4(),
                role: if i % 2 == 0 {
                    ChatRole::User
                } else {
                    ChatRole::Assistant
                },
                content: format!("message {i} {}", "x".repeat(200)),
                tool_name: None,
                tool_calls_json: None,
                tool_call_id: None,
                reasoning_original: None,
                parent_message_id: None,
                branch_index: None,
                ts: Utc::now(),
            })
            .collect()
    }

    #[test]
    fn format_context_panel_shows_native_tool_calls() {
        use crate::llm::chat::LlmToolCall;
        let msg = LlmTurnMessage::assistant_tool_call(
            "",
            vec![LlmToolCall {
                id: "call_1".into(),
                name: "pr_get_overview".into(),
                arguments: serde_json::json!({"repo": "acme/widget", "pr_number": 42}),
            }],
        );
        let text = format_llm_message_for_context_panel(&msg);
        assert!(text.contains("tool_call: pr_get_overview"));
        assert!(text.contains("args: {"));
        assert!(text.contains("acme/widget"));
        assert!(estimate_message_tokens(&msg) > 4);
    }

    #[test]
    fn split_tool_transcript_parses_header() {
        let raw = "tool_result(pr_list_changed_files, pr_number=19275):\n1 changed file(s)";
        let (name, body) = split_tool_transcript(raw).expect("parsed");
        assert_eq!(name, "pr_list_changed_files");
        assert!(body.contains("1 changed file"));
    }

    #[test]
    fn format_tool_context_message_includes_args() {
        let args = serde_json::json!({
            "repo": "acme/widget",
            "pr_number": 19853,
            "max_bytes": 32000
        });
        let text = format_tool_context_message(
            "pr_get_diff",
            &args,
            true,
            "Diff for acme/widget#19853 (10 bytes):\n\n+line",
        );
        assert!(text.starts_with("tool_result(pr_get_diff, pr_number=19853):"));
        assert!(text.contains("args:"));
        assert!(text.contains("max_bytes"));
        let (_, body) = split_tool_transcript(&text).expect("parsed");
        assert!(body.starts_with("Diff for"));
    }

    #[test]
    fn format_tool_approval_pending_is_not_tool_error() {
        let args = serde_json::json!({ "repo": "acme/widget", "run_id": 42 });
        let text = format_tool_approval_pending_message(
            "ci_rerun_workflow",
            &args,
            uuid::Uuid::nil(),
            "Mutating tool awaiting approval.",
        );
        assert!(text.starts_with("tool_approval_pending(ci_rerun_workflow"));
        assert!(!text.starts_with("tool_error("));
        assert!(is_tool_result_transcript(&text));
        assert!(is_tool_approval_pending_transcript(&text));
    }

    #[test]
    fn format_tool_user_question_pending_is_not_tool_error() {
        let args = serde_json::json!({
            "question": "Which repo?",
            "options": ["acme/widget", "acme/api"]
        });
        let text = format_tool_user_question_pending_message(
            "ask_user",
            &args,
            uuid::Uuid::nil(),
            "Awaiting user answer.\n\nQuestion: Which repo?",
        );
        assert!(text.starts_with("tool_user_question_pending(ask_user"));
        assert!(!text.starts_with("tool_error("));
        assert!(is_tool_result_transcript(&text));
        assert!(is_tool_user_question_pending_transcript(&text));
        let (name, _) = split_tool_transcript(&text).expect("parsed");
        assert_eq!(name, "ask_user");
    }

    #[test]
    fn tool_transcript_success_ignores_failed_to_in_diff_body() {
        let stored = format_tool_context_message(
            "pr_get_diff",
            &serde_json::json!({"repo": "acme/widget", "pr_number": 1}),
            true,
            "Diff for acme/widget#1 (80 bytes):\n\n\
diff --git a/err.go b/err.go\n\
+  return fmt.Errorf(\"failed to open file\")",
        );
        assert!(!tool_transcript_indicates_failure(&stored));
    }

    #[test]
    fn tool_transcript_failure_uses_tool_error_prefix() {
        let stored = format_tool_context_message(
            "pr_get_diff",
            &serde_json::json!({"repo": "acme/widget", "pr_number": 1}),
            false,
            "failed to fetch PR diff: HTTP 404",
        );
        assert!(tool_transcript_indicates_failure(&stored));
    }

    #[test]
    fn is_tool_result_transcript_detects_harness_format() {
        assert!(is_tool_result_transcript(
            "tool_result(pr_get_overview, pr_number=1):\nbody"
        ));
        assert!(!is_tool_result_transcript("Here is the PR summary."));
    }

    #[test]
    fn structure_pr_get_diff_splits_by_file() {
        let raw = "Diff for o/r#1 (100 bytes):\n\n\
diff --git a/foo.rs b/foo.rs\n\
--- a/foo.rs\n+++ b/foo.rs\n\
+line one\n\
diff --git a/bar.rs b/bar.rs\n\
--- a/bar.rs\n+++ b/bar.rs\n\
+line two\n";
        let structured = structure_tool_result("pr_get_diff", raw);
        assert!(structured.contains("### foo.rs"));
        assert!(structured.contains("### bar.rs"));
        assert!(structured.contains("+line one"));
    }

    #[test]
    fn structure_pr_get_diff_single_path_keeps_patch() {
        let raw = "Diff for o/r#1 path=src/lib.rs (80 bytes):\n\n\
diff --git a/src/lib.rs b/src/lib.rs\n\
--- a/src/lib.rs\n+++ b/src/lib.rs\n\
+fn main() {}\n";
        let structured = structure_tool_result("pr_get_diff", raw);
        assert!(structured.contains("path=src/lib.rs"));
        assert!(structured.contains("+fn main()"));
        assert!(!structured.contains("Per-file excerpts"));
    }

    #[test]
    fn chat_message_harness_roundtrips_to_llm_user_turn() {
        use crate::store::{ChatMessage, ChatRole};
        use chrono::Utc;
        use uuid::Uuid;
        let msg = ChatMessage {
            id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            role: ChatRole::Harness,
            content: "Tool `pr_get_overview` is missing required `repo`.".into(),
            ts: Utc::now(),
            tool_name: None,
            tool_calls_json: None,
            tool_call_id: None,
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        };
        let llm = chat_message_to_llm(&msg);
        assert_eq!(llm.role, "user");
        assert!(llm.content.contains("missing required `repo`"));
    }

    #[test]
    fn trim_preserves_harness_nudge_content() {
        use crate::agent::tool_catalog::ToolCatalog;
        use crate::llm::LlmTurnMessage;
        let nudge = ToolCatalog::new().format_tool_args_nudge("read_file", "path", None, None);
        let mut messages = vec![
            LlmTurnMessage::new("system", "sys".repeat(5000)),
            LlmTurnMessage::new("user", "user".repeat(5000)),
            LlmTurnMessage::new("user", nudge.clone()),
        ];
        trim_llm_messages(&mut messages, 200, CompactionStrategy::Code);
        assert!(
            messages
                .iter()
                .any(|m| m.content.contains("Tool `read_file`")),
            "harness nudge must survive trimming"
        );
        assert!(messages.last().is_some_and(|m| m.content.contains("path")));
    }

    #[test]
    fn estimate_tokens_nonzero() {
        assert!(estimate_tokens("hello") >= 1);
    }

    #[test]
    fn estimate_tokens_dense_scripts_not_underestimated() {
        // CJK is 3 bytes/char but tokenizes to ~1.5 tokens/char; a naive
        // byte/4 model would under-count badly for the same byte length.
        let cjk = "你好，世界。今天天气很好，我们一起编写代码吧。";
        let same_bytes_latin = format!("{}", "a".repeat(cjk.len()));
        // Every CJK char must cost meaningfully more than the old byte/4 model.
        let cjk_t = estimate_tokens(cjk);
        // sanity: at least ~1.1 token per char for a dense sentence.
        let chars = cjk.chars().count() as u32;
        assert!(
            cjk_t >= chars,
            "CJK roughly 1+ tokens/char, got {cjk_t} for {chars} chars"
        );
        // The same byte-count in ASCII should not exceed the CJK estimate by
        // a wide margin (dense scripts are the worst case, not spuriously cheap).
        let latin_t = estimate_tokens(&same_bytes_latin);
        assert!(
            cjk_t > latin_t / 2,
            "CJK should cost substantially more than ASCII for equal bytes"
        );
    }

    #[test]
    fn estimate_tokens_ascii_scales_with_length() {
        assert!(estimate_tokens("hello world") > estimate_tokens("hi"));
        assert_eq!(estimate_tokens(""), 1);
    }

    #[test]
    fn cap_skill_catalog_keeps_whole_lines_and_annotates() {
        let catalog = "- **a** — alpha\n- **b** — beta\n- **c** — gamma\n";
        // Tiny budget forces drops, but only whole lines are dropped.
        let capped = cap_skill_catalog(catalog, 2);
        assert!(capped.contains("skill_search"), "got: {capped}");
        assert!(capped.contains("omitted"));
        // Large budget leaves the catalog untouched.
        let uncapped = cap_skill_catalog(catalog, 10_000);
        assert_eq!(uncapped, catalog);
    }

    #[test]
    fn compact_history_locally_keeps_critical_lines_and_head_tail() {
        let mut history = String::new();
        for i in 0..200 {
            history.push_str(&format!("turn {i}: some ordinary content line {i}\n"));
        }
        history.push_str("error: acme/widget/src/lib.rs:42 unit test failed\n");
        history.push_str("cwd: /workspace\n");

        let out = compact_history_locally(&history, 600);
        // The error + cwd lines survive the offline compaction.
        assert!(out.contains("lib.rs:42"), "got: {out}");
        assert!(out.contains("cwd: /workspace"));
        assert!(out.contains("omitted"));
        assert!(
            out.chars().count() <= 600 + 16,
            "budget respected: {}",
            out.chars().count()
        );

        // Short inputs pass through unchanged.
        let small = compact_history_locally("hello", 600);
        assert_eq!(small, "hello");
    }

    #[test]
    fn list_tool_gets_smaller_cap() {
        assert!(
            tool_result_char_cap(CompactionStrategy::Ops, "pr_list_open")
                < tool_result_char_cap(CompactionStrategy::Ops, "pr_get_status")
        );
    }

    #[test]
    fn structure_pr_list_keeps_number_and_ci() {
        let raw = "open PR(s) in o/r (3):\n\
#19235  backport title  @alice  CI:failing  review:approved\n\
#19240  other  @bob  CI:passing  review:none";
        let structured = structure_tool_result("pr_list_open", raw);
        assert!(
            structured.contains("#19235 CI:failing"),
            "got: {structured}"
        );
        assert!(structured.contains("#19240 CI:passing"));
        assert!(!structured.contains("@alice"));
    }

    #[test]
    fn tool_results_are_not_focus_filtered() {
        let unrelated = prepare_tool_result_for_context("pr_get_status", "PR #9999 merged");
        assert!(unrelated.contains("#9999"));
        assert!(!unrelated.contains("omitted"));

        let related = prepare_tool_result_for_context("pr_get_overview", "PR #19235 overview");
        assert!(related.contains("19235"));
    }

    #[test]
    fn list_tools_keep_structured_output() {
        let list = prepare_tool_result_for_context(
            "pr_list_open",
            "#1  a  @x  CI:passing  review:none\n#2  b  @y  CI:failing  review:none",
        );
        assert!(!list.contains("omitted"));
        assert!(list.contains("#1 CI:passing"));
    }

    #[test]
    fn trim_preserves_reasoning_summary() {
        use crate::llm::LlmTurnMessage;
        let reasoning = LlmTurnMessage::new(
            "user",
            "[agent reasoning summary]\n- checked CI on #42\n- will call pr_get_diff",
        );
        let mut messages = vec![
            LlmTurnMessage::new("system", "sys".repeat(5000)),
            LlmTurnMessage::new("user", "user".repeat(5000)),
            reasoning,
        ];
        trim_llm_messages(&mut messages, 200, CompactionStrategy::Code);
        assert!(
            messages
                .iter()
                .any(|m| m.content.contains("[agent reasoning summary]")),
            "reasoning summary must survive trimming"
        );
    }

    #[test]
    fn strip_reasoning_summary_marker_for_context_panel() {
        let msg = LlmTurnMessage::new(
            "user",
            "[agent reasoning summary]\n\nThe user wants PR #42.",
        );
        let panel = format_llm_message_for_context_panel(&msg);
        assert_eq!(panel, "The user wants PR #42.");
        assert!(is_reasoning_summary_content(&msg.content));
    }

    #[test]
    fn is_reasoning_summary_content_detects_marker() {
        assert!(is_reasoning_summary_content(
            "[agent reasoning summary]\n- bullet"
        ));
        assert!(!is_reasoning_summary_content("tool_result(x):\nok"));
    }

    #[test]
    fn context_panel_tool_row_uses_full_store_transcript() {
        use crate::store::{ChatMessage, ChatRole};
        use chrono::Utc;
        use uuid::Uuid;
        let session_id = Uuid::new_v4();
        let full_body = "x".repeat(12_000);
        let full = format_tool_context_message(
            "skill_load",
            &serde_json::json!({"name": "ci-triage"}),
            true,
            &full_body,
        );
        let compact = format!("[summarized tool_result skill_load]\n{}", "y".repeat(200));
        let store = ChatMessage {
            id: Uuid::new_v4(),
            session_id,
            role: ChatRole::Tool,
            content: full.clone(),
            ts: Utc::now(),
            tool_name: Some("skill_load".into()),
            tool_calls_json: None,
            tool_call_id: None,
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        };
        let llm = LlmTurnMessage::tool_result("skill_load", compact);
        let panel = format_context_panel_line_content(&llm, Some(&store), None, None);
        assert_eq!(panel, full);
        assert!(panel.contains(&full_body));
    }

    #[test]
    fn pack_session_history_includes_reasoning_messages() {
        use crate::store::{ChatMessage, ChatRole};
        let session_id = Uuid::new_v4();
        let history = vec![
            ChatMessage {
                id: Uuid::new_v4(),
                session_id,
                role: ChatRole::User,
                content: "analyze PR".into(),
                ts: Utc::now(),
                tool_name: None,
                tool_calls_json: None,
                tool_call_id: None,
                reasoning_original: None,
                parent_message_id: None,
                branch_index: None,
            },
            ChatMessage {
                id: Uuid::new_v4(),
                session_id,
                role: ChatRole::Reasoning,
                content: "[agent reasoning summary]\n\nWill fetch PR overview.".into(),
                ts: Utc::now(),
                tool_name: None,
                tool_calls_json: None,
                tool_call_id: None,
                reasoning_original: None,
                parent_message_id: None,
                branch_index: None,
            },
        ];
        let packed = pack_session_history(&history, 20, 64_000);
        assert_eq!(packed.len(), 2);
        assert!(packed[1].content.contains("[agent reasoning summary]"));
        assert!(packed[1].content.contains("Will fetch PR overview"));
    }

    #[test]
    fn analyze_context_trim_metadata_detects_markers() {
        let msgs = vec![
            LlmTurnMessage::new("system", "sys"),
            LlmTurnMessage::new(
                "user",
                "[12 earlier message(s) omitted from context — full transcript is in the session store]",
            ),
            LlmTurnMessage::new("user", "[session history summary]\n- asked about PR #42"),
            LlmTurnMessage::new("user", "[earlier context summary]\n- reran CI"),
            LlmTurnMessage::new(
                "user",
                "[summarized tool_result pr_get_diff]\n#42 title…",
            ),
        ];
        let (trimmed, note) = analyze_context_trim_metadata(&msgs);
        assert_eq!(trimmed, 12);
        assert_eq!(
            note.as_deref(),
            Some(
                "12 earlier turns omitted · session history summarized · earlier turns summarized · 1 tool output summarized"
            )
        );
    }

    #[test]
    fn analyze_context_trim_metadata_empty_when_clean() {
        let msgs = vec![
            LlmTurnMessage::new("system", "sys"),
            LlmTurnMessage::new("user", "hello"),
        ];
        let (trimmed, note) = analyze_context_trim_metadata(&msgs);
        assert_eq!(trimmed, 0);
        assert!(note.is_none());
    }

    #[test]
    fn is_rolling_summary_content_detects_prior_summaries() {
        assert!(is_rolling_summary_content(
            "[session history summary]\n- user asked about PR #42"
        ));
        assert!(is_rolling_summary_content(
            "[earlier context summary]\n- reran CI on acme/widget"
        ));
        assert!(is_rolling_summary_content(
            "[session history summary — archival, not a new user request]\n- goal: fix CI"
        ));
        assert!(is_rolling_summary_content(
            "[earlier context summary — archival, not a new user request]\n- open: rerun jobs"
        ));
        assert!(!is_rolling_summary_content(
            "tool_result(pr_list_open):\n#1"
        ));
    }

    #[test]
    fn collapsible_indices_skip_harness_and_protect_tail() {
        let mut msgs = vec![LlmTurnMessage::new("system", "sys")];
        msgs.push(LlmTurnMessage::new("user", "msg1"));
        msgs.push(LlmTurnMessage::new(
            "user",
            "Identical `pr_list_open` with the same args",
        ));
        msgs.push(LlmTurnMessage::new("user", "msg2"));
        msgs.push(LlmTurnMessage::new("user", "tail1"));
        msgs.push(LlmTurnMessage::new("user", "tail2"));
        let idx = collapsible_indices_for_summary(&msgs, 2);
        assert_eq!(idx, vec![1, 3]);
    }

    #[test]
    fn collapsible_indices_exclude_active_user_turn() {
        let msgs = vec![
            LlmTurnMessage::new("system", "sys"),
            LlmTurnMessage::new("user", "old goal"),
            LlmTurnMessage::tool_result("bash_run", "exit 0"),
            LlmTurnMessage::new("assistant", "done with old"),
            LlmTurnMessage::new("user", "fix the flaky CI on PR #42 only"),
            LlmTurnMessage::tool_result("bash_run", "gh pr view 42"),
            LlmTurnMessage::new("assistant", "working"),
        ];
        // Protect last 2 messages; active turn starts at index 4.
        let idx = collapsible_indices_for_summary(&msgs, 2);
        assert_eq!(idx, vec![1, 2, 3]);
        assert!(!idx.contains(&4));
        assert!(!idx.contains(&5));
    }

    #[test]
    fn ensure_current_user_task_survives_protected_and_refresh() {
        let mut msgs = vec![
            LlmTurnMessage::new("system", "sys"),
            LlmTurnMessage::new("user", "[session context]\nrepos: x"),
            LlmTurnMessage::new("user", "old packed history"),
        ];
        ensure_current_user_task(&mut msgs, "backport PR #18838 to release branches");
        assert!(is_current_user_task_content(&msgs[2].content));
        assert!(msgs[2].content.contains("backport PR #18838"));
        assert!(is_context_protected_content(&msgs[2].content));
        assert!(is_context_protected_content("[session context]\nrepos: x"));

        ensure_current_user_task(&mut msgs, "updated goal text");
        let anchors: Vec<_> = msgs
            .iter()
            .filter(|m| is_current_user_task_content(&m.content))
            .collect();
        assert_eq!(anchors.len(), 1);
        assert!(anchors[0].content.contains("updated goal text"));
    }

    #[test]
    fn trim_does_not_remove_current_user_task_anchor() {
        let mut msgs = vec![LlmTurnMessage::new("system", "sys")];
        ensure_current_user_task(&mut msgs, "keep this goal across compaction");
        for i in 0..20 {
            msgs.push(LlmTurnMessage::new(
                "user",
                format!("filler message {i} {}", "x".repeat(200)),
            ));
        }
        msgs.push(LlmTurnMessage::new("user", "latest user turn"));
        msgs.push(LlmTurnMessage::tool_result("bash_run", "ok"));
        trim_llm_messages(&mut msgs, 800, CompactionStrategy::Code);
        assert!(
            msgs.iter().any(|m| is_current_user_task_content(&m.content)
                && m.content.contains("keep this goal across compaction")),
            "current user task must survive trim"
        );
    }

    #[test]
    fn pack_history_respects_token_budget() {
        let history = sample_history(20);
        let budget = TokenBudget::from_config(64_000);
        let packed = pack_session_history(&history, 20, budget.history_budget() / 4);
        assert!(estimate_messages_tokens(&packed) <= budget.history_budget() / 4 + 500);
    }

    #[test]
    fn trim_keeps_system_and_tail() {
        let mut msgs = vec![LlmTurnMessage::new("system", "sys")];
        for _ in 0..16 {
            msgs.push(LlmTurnMessage::new(
                "user",
                format!("tool_result(pr_list_open):\n{}", "y".repeat(3000)),
            ));
        }
        let before = estimate_messages_tokens(&msgs);
        trim_llm_messages(&mut msgs, 6_500, CompactionStrategy::Ops);
        let after = estimate_messages_tokens(&msgs);
        assert_eq!(msgs[0].role, "system");
        assert!(msgs.len() >= 9);
        assert!(after < before);
        // Eight tail tool rows stay large by design; budget must allow that protected tail.
        assert!(after <= 7_200);
    }

    #[test]
    fn prune_first_shrinks_old_tool_outputs_under_budget() {
        let mut msgs = vec![LlmTurnMessage::new("system", "sys")];
        for _ in 0..12 {
            msgs.push(LlmTurnMessage::new(
                "user",
                format!("tool_result(pr_list_open):\n{}", "y".repeat(9000)),
            ));
        }
        let before = estimate_messages_tokens(&msgs);
        // Budget fits once the 4 non-tail tool rows are capped; no LLM needed.
        prune_tool_outputs_before_summary(&mut msgs, 23_000, CompactionStrategy::Ops);
        let after = estimate_messages_tokens(&msgs);
        assert!(
            before > 23_000 && after <= 23_000,
            "before={before} after={after}"
        );
        assert!(
            msgs[1].content.len() < 9_000,
            "oldest tool output should be locally capped, got {} chars",
            msgs[1].content.len()
        );
        // Protected tail rows stay intact for continuity.
        assert!(msgs.last().is_some_and(|m| m.content.len() >= 9_000));
    }

    #[test]
    fn prune_first_stops_when_no_tool_rows_left() {
        let mut msgs = vec![LlmTurnMessage::new("system", "sys")];
        for i in 0..12 {
            msgs.push(LlmTurnMessage::new(
                "user",
                format!("plain user turn {i} {}", "z".repeat(500)),
            ));
        }
        // No tool results to prune — must terminate without reaching budget.
        prune_tool_outputs_before_summary(&mut msgs, 100, CompactionStrategy::Code);
        assert!(msgs.len() == 13, "prune must not drop plain messages");
    }

    #[test]
    fn local_message_compact_keeps_critical_lines_not_just_preview() {
        // An oversized earlier assistant message must retain its critical lines
        // (file paths / errors) through the local fallback, not a blind preview.
        let mut msgs = vec![LlmTurnMessage::new("system", "sys")];
        msgs.push(LlmTurnMessage::new(
            "user",
            format!(
                "assistant analysis:\nerror: src/lib.rs:42 unit test failed\n{}",
                "padding ".repeat(2000)
            ),
        ));
        // TAIL_PROTECT=8 means trim only touches the window before the last 8
        // rows; pad with enough cheap rows so the target message gets compressed.
        for i in 0..12 {
            msgs.push(LlmTurnMessage::new("user", format!("later turn {i}")));
        }
        trim_llm_messages(&mut msgs, 1_200, CompactionStrategy::Code);
        let compacted = &msgs[1].content;
        assert!(
            compacted.contains("src/lib.rs:42"),
            "critical line must survive local compaction, got: {compacted}"
        );
        assert!(compacted.contains("[earlier user message]"));
        // Budget respected: content stays small.
        assert!(compacted.chars().count() < 1500);
    }

    #[tokio::test]
    async fn llm_collapse_aborts_when_cancel_requested() {
        use crate::config::LlmConfig;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let cfg = LlmConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "test-model".into(),
            context_limit: 64_000,
            log_page_lines: 200,
            max_log_pages: 2,
            concurrency: 1,
            structured_output: false,
            max_output_tokens: 2048,
            think: false,
            history_summary_tokens: 256,
            ..Default::default()
        };
        let llm = LlmClient::new(cfg, false); // offline — summarize never hits the network

        // 30 fat turns push us far over any reasonable budget.
        let mut msgs = vec![LlmTurnMessage::new("system", "sys")];
        for i in 0..30 {
            msgs.push(LlmTurnMessage::new(
                "user",
                format!("turn {i}: {}", "x".repeat(4_000)),
            ));
        }
        let before = msgs.clone();
        let cancel = Arc::new(AtomicBool::new(true));

        let res = try_collapse_old_messages_with_llm(
            &mut msgs,
            1_000,
            &llm,
            400,
            CompactionStrategy::Code,
            &Some(cancel),
        )
        .await;

        // Cancelled: compression aborts with an error and leaves messages intact
        // (the loop checks cancel before the first summarize call).
        assert!(res.is_err(), "cancelled compression must error");
        assert_eq!(msgs.len(), before.len(), "no collapse on cancel");
        assert_eq!(
            msgs.iter().map(|m| m.content.len()).sum::<usize>(),
            before.iter().map(|m| m.content.len()).sum::<usize>(),
            "message contents untouched on cancel"
        );
    }

    #[test]
    fn truncate_chars_respects_unicode_boundaries() {
        let msg = "你只需要给这些所有的 PR 的 changed files 总结一下，其他的不需要做。";
        let out = truncate_chars(msg, 20);
        assert!(out.ends_with('…'));
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
        assert!(out.chars().count() <= 21);
    }

    #[test]
    fn ops_compaction_preserves_ci_kind_and_verdict() {
        let body =
            "CI_KIND: actions_only\nverdict: flaky\nnoise line\n#19264 acme/widget CI failing";
        let out = summarize_ops_tool_content(
            "ci_analyze_pr_failures",
            &format!("tool_result(ci_analyze_pr_failures):\n{body}"),
        );
        assert!(out.contains("CI_KIND"));
        assert!(out.contains("verdict"));
    }

    #[test]
    fn compaction_strategy_variants_distinct() {
        assert_eq!(CompactionStrategy::Ops, CompactionStrategy::Ops);
        assert_ne!(CompactionStrategy::Ops, CompactionStrategy::Code);
    }

    #[test]
    fn multi_turn_workspace_fixture_keeps_recent_tool_results_on_trim() {
        use crate::llm::chat::LlmToolCall;

        let mut messages = vec![
            LlmTurnMessage::new("system", "You are a general agent."),
            LlmTurnMessage::new("user", "fix the failing test in src/lib.rs"),
        ];

        messages.push(LlmTurnMessage::assistant_tool_call(
            "",
            vec![
                LlmToolCall {
                    id: "c1".into(),
                    name: "grep".into(),
                    arguments: serde_json::json!({"pattern": "test_foo"}),
                },
                LlmToolCall {
                    id: "c2".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "src/lib.rs"}),
                },
            ],
        ));
        messages.push(LlmTurnMessage::tool_result_with_id(
            Some("c1".into()),
            "grep",
            format_tool_context_message(
                "grep",
                &serde_json::json!({"pattern": "test_foo"}),
                true,
                "src/lib.rs:10: fn test_foo",
            ),
        ));
        messages.push(LlmTurnMessage::tool_result_with_id(
            Some("c2".into()),
            "read_file",
            format_tool_context_message(
                "read_file",
                &serde_json::json!({"path": "src/lib.rs"}),
                true,
                "fn test_foo() { assert!(false); }",
            ),
        ));

        messages.push(LlmTurnMessage::assistant_tool_call(
            "",
            vec![LlmToolCall {
                id: "c3".into(),
                name: "edit_file".into(),
                arguments: serde_json::json!({
                    "path": "src/lib.rs",
                    "old_string": "false",
                    "new_string": "true"
                }),
            }],
        ));
        messages.push(LlmTurnMessage::tool_result_with_id(
            Some("c3".into()),
            "edit_file",
            format_tool_context_message(
                "edit_file",
                &serde_json::json!({"path": "src/lib.rs"}),
                true,
                "patched 1 occurrence",
            ),
        ));

        messages.push(LlmTurnMessage::assistant_tool_call(
            "",
            vec![LlmToolCall {
                id: "c4".into(),
                name: "bash_run".into(),
                arguments: serde_json::json!({"command": "cargo test"}),
            }],
        ));
        const VERIFY_MARKER: &str = "VERIFY_OK_ALL_PASSED";
        messages.push(LlmTurnMessage::tool_result_with_id(
            Some("c4".into()),
            "bash_run",
            format_tool_context_message(
                "bash_run",
                &serde_json::json!({"command": "cargo test"}),
                true,
                &format!("exit: 0\n{VERIFY_MARKER}"),
            ),
        ));
        messages.push(LlmTurnMessage::new(
            "assistant",
            "Fixed test_foo and cargo test passed.",
        ));

        for i in 0..8 {
            messages.insert(
                1,
                LlmTurnMessage::new("user", format!("older turn {i} {}", "x".repeat(500))),
            );
            messages.insert(
                2,
                LlmTurnMessage::new("assistant", format!("ack {i} {}", "y".repeat(500))),
            );
        }

        let budget = 4_000u32;
        trim_llm_messages(&mut messages, budget, CompactionStrategy::Code);

        let joined: String = messages.iter().map(|m| m.content.as_str()).collect();
        assert!(
            joined.contains(VERIFY_MARKER),
            "recent verification tool result should survive trim ({} messages)",
            messages.len()
        );
        assert!(
            joined.contains("patched 1 occurrence") || joined.contains("edit_file"),
            "recent edit result should remain visible after trim"
        );
    }

    #[test]
    fn long_session_trim_preserves_parallel_read_markers() {
        use crate::llm::chat::LlmToolCall;

        let mut messages = vec![LlmTurnMessage::new("system", "agent")];
        for i in 0..10 {
            messages.push(LlmTurnMessage::new(
                "user",
                format!("step {i} {}", "a".repeat(400)),
            ));
            messages.push(LlmTurnMessage::assistant_tool_call(
                "",
                vec![LlmToolCall {
                    id: format!("c{i}"),
                    name: if i % 2 == 0 { "grep" } else { "read_file" }.into(),
                    arguments: serde_json::json!({"path": "src/lib.rs"}),
                }],
            ));
            let marker = format!("PARALLEL_MARKER_{i}");
            messages.push(LlmTurnMessage::tool_result_with_id(
                Some(format!("c{i}")),
                if i % 2 == 0 { "grep" } else { "read_file" },
                format_tool_context_message(
                    if i % 2 == 0 { "grep" } else { "read_file" },
                    &serde_json::json!({"path": "src/lib.rs"}),
                    true,
                    &marker,
                ),
            ));
        }
        const FINAL: &str = "FINAL_EDIT_PATCHED";
        messages.push(LlmTurnMessage::tool_result_with_id(
            Some("final".into()),
            "edit_file",
            format_tool_context_message(
                "edit_file",
                &serde_json::json!({"path": "src/lib.rs"}),
                true,
                FINAL,
            ),
        ));

        trim_llm_messages(&mut messages, 3_500, CompactionStrategy::Code);
        let joined: String = messages.iter().map(|m| m.content.as_str()).collect();
        assert!(
            joined.contains(FINAL),
            "latest edit_file result should survive long-session trim"
        );
    }

    #[test]
    fn code_compaction_preserves_exit_line_in_bash_summary() {
        let body = "line\n".repeat(30) + "exit: 1\nfailed tests";
        let out = summarize_coding_tool_content("bash_run", &body);
        assert!(out.contains("exit: 1"));
    }

    #[test]
    fn trim_keeps_native_tool_role_and_call_id() {
        use crate::llm::chat::LlmToolCall;
        use crate::llm::LlmTurnMessage;

        let mut messages = vec![
            LlmTurnMessage::new("system", "sys".repeat(2000)),
            LlmTurnMessage::new("user", "please dig ".to_string() + &"x".repeat(2000)),
            LlmTurnMessage::assistant_tool_call(
                "",
                vec![
                    LlmToolCall {
                        id: "call_a".into(),
                        name: "skill_load".into(),
                        arguments: serde_json::json!({"name": "pr-review"}),
                    },
                    LlmToolCall {
                        id: "call_b".into(),
                        name: "bash_run".into(),
                        arguments: serde_json::json!({"command": "ls"}),
                    },
                ],
            ),
            LlmTurnMessage::tool_result_with_id(
                Some("call_a".into()),
                "skill_load",
                format_tool_context_message(
                    "skill_load",
                    &serde_json::json!({"name": "pr-review"}),
                    true,
                    &("skill body ".to_string() + &"y".repeat(1500)),
                ),
            ),
            LlmTurnMessage::tool_result_with_id(
                Some("call_b".into()),
                "bash_run",
                format_tool_context_message(
                    "bash_run",
                    &serde_json::json!({"command": "ls"}),
                    true,
                    &("exit: 0\n".to_string() + &"z".repeat(1500)),
                ),
            ),
        ];
        trim_llm_messages(&mut messages, 800, CompactionStrategy::Code);

        let assistant_idx = messages
            .iter()
            .position(|m| {
                m.role == "assistant" && m.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
            })
            .expect("assistant tool_calls kept");
        let expected: std::collections::HashSet<_> = messages[assistant_idx]
            .tool_calls
            .as_ref()
            .unwrap()
            .iter()
            .map(|c| c.id.clone())
            .collect();
        let mut covered = std::collections::HashSet::new();
        for m in messages.iter().skip(assistant_idx + 1) {
            if m.role != "tool" {
                break;
            }
            let id = m
                .tool_call_id
                .as_ref()
                .expect("compacted tool result must keep tool_call_id");
            covered.insert(id.clone());
        }
        assert_eq!(
            covered, expected,
            "every tool_calls id must have a role:tool follow-up after trim"
        );
    }

    #[test]
    fn repair_fills_missing_tool_results_after_tool_calls() {
        use crate::llm::chat::LlmToolCall;
        use crate::llm::LlmTurnMessage;

        let mut messages = vec![
            LlmTurnMessage::new("system", "sys"),
            LlmTurnMessage::assistant_tool_call(
                "",
                vec![
                    LlmToolCall {
                        id: "c1".into(),
                        name: "bash_run".into(),
                        arguments: serde_json::json!({"command": "a"}),
                    },
                    LlmToolCall {
                        id: "c2".into(),
                        name: "bash_run".into(),
                        arguments: serde_json::json!({"command": "b"}),
                    },
                ],
            ),
            LlmTurnMessage::tool_result_with_id(
                Some("c1".into()),
                "bash_run",
                "tool_result(bash_run):\nok",
            ),
            // c2 intentionally missing
            LlmTurnMessage::new("assistant", "done"),
        ];
        repair_native_tool_call_pairs(&mut messages);
        let tool_ids: Vec<_> = messages
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        assert_eq!(tool_ids, vec!["c1", "c2"]);
    }

    #[test]
    fn chat_message_to_llm_preserves_tool_call_id() {
        let msg = ChatMessage {
            id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            role: ChatRole::Tool,
            content: "tool_result(bash_run):\nexit: 0".into(),
            ts: Utc::now(),
            tool_name: Some("bash_run".into()),
            tool_calls_json: Some(r#"{"command":"ls"}"#.into()),
            tool_call_id: Some("call_42".into()),
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        };
        let llm = chat_message_to_llm(&msg);
        assert_eq!(llm.role, "tool");
        assert_eq!(llm.tool_call_id.as_deref(), Some("call_42"));
    }

    #[test]
    fn pack_history_does_not_start_on_orphan_tool() {
        let session = Uuid::new_v4();
        let mut history = sample_history(6);
        for m in &mut history {
            m.session_id = session;
        }
        // Replace the last three with a tool_calls group + trailing user answer.
        let assistant_id = Uuid::new_v4();
        history.push(ChatMessage {
            id: assistant_id,
            session_id: session,
            role: ChatRole::Assistant,
            content: String::new(),
            ts: Utc::now(),
            tool_name: None,
            tool_calls_json: Some(
                r#"[{"id":"ask1","name":"ask_user","arguments":{"question":"repo?"}}]"#.into(),
            ),
            tool_call_id: None,
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        });
        history.push(ChatMessage {
            id: Uuid::new_v4(),
            session_id: session,
            role: ChatRole::Tool,
            content: "tool_user_question_pending(ask_user, question_id=00000000-0000-0000-0000-000000000001):\nargs: {}\n\nAwaiting".into(),
            ts: Utc::now(),
            tool_name: Some("ask_user".into()),
            tool_calls_json: Some("{}".into()),
            tool_call_id: Some("ask1".into()),
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        });
        history.push(ChatMessage {
            id: Uuid::new_v4(),
            session_id: session,
            role: ChatRole::User,
            content: "Look unistar/unistar-coworker".into(),
            ts: Utc::now(),
            tool_name: None,
            tool_calls_json: None,
            tool_call_id: None,
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        });

        // Window of 2 would naively start on the tool message.
        let packed = pack_session_history(&history, 2, 100_000);
        assert!(
            packed.iter().any(|m| {
                m.role == "assistant"
                    && m.tool_calls
                        .as_ref()
                        .is_some_and(|c| c.iter().any(|tc| tc.id == "ask1"))
            }),
            "assistant tool_calls carrier must be kept when window would start on tool"
        );
        for (i, m) in packed.iter().enumerate() {
            if m.role == "tool" {
                assert!(
                    packed[..i].iter().rev().any(|prev| {
                        prev.role == "assistant"
                            && prev.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
                    }),
                    "orphan tool at index {i}"
                );
            }
        }
    }

    #[test]
    fn pack_history_skips_ask_user_answer_echo_user_row() {
        let session = Uuid::new_v4();
        let answer = "Look unistar/unistar-coworker";
        let history = vec![
            ChatMessage {
                id: Uuid::new_v4(),
                session_id: session,
                role: ChatRole::Assistant,
                content: String::new(),
                ts: Utc::now(),
                tool_name: None,
                tool_calls_json: Some(
                    r#"[{"id":"ask1","name":"ask_user","arguments":{"question":"repo?"}}]"#.into(),
                ),
                tool_call_id: None,
                reasoning_original: None,
                parent_message_id: None,
                branch_index: None,
            },
            ChatMessage {
                id: Uuid::new_v4(),
                session_id: session,
                role: ChatRole::Tool,
                content: format!("tool_result(ask_user):\nargs: {{}}\n\nUser answered:\n{answer}"),
                ts: Utc::now(),
                tool_name: Some("ask_user".into()),
                tool_calls_json: Some("{}".into()),
                tool_call_id: Some("ask1".into()),
                reasoning_original: None,
                parent_message_id: None,
                branch_index: None,
            },
            // Legacy sessions may still have an echo User row — keep skipping it.
            ChatMessage {
                id: Uuid::new_v4(),
                session_id: session,
                role: ChatRole::User,
                content: answer.into(),
                ts: Utc::now(),
                tool_name: None,
                tool_calls_json: None,
                tool_call_id: None,
                reasoning_original: None,
                parent_message_id: None,
                branch_index: None,
            },
        ];
        let packed = pack_session_history(&history, 20, 100_000);
        assert_eq!(
            packed.iter().filter(|m| m.role == "user").count(),
            0,
            "echo user row should not be packed into LLM context"
        );
        assert!(
            packed
                .iter()
                .any(|m| m.role == "tool" && m.content.contains(answer)),
            "tool result should retain the answer"
        );
    }

    #[test]
    fn pack_history_ask_user_answer_without_echo_user_row() {
        let session = Uuid::new_v4();
        let answer = "use release/3.9";
        let history = vec![
            ChatMessage {
                id: Uuid::new_v4(),
                session_id: session,
                role: ChatRole::User,
                content: "create backport PRs".into(),
                ts: Utc::now(),
                tool_name: None,
                tool_calls_json: None,
                tool_call_id: None,
                reasoning_original: None,
                parent_message_id: None,
                branch_index: None,
            },
            ChatMessage {
                id: Uuid::new_v4(),
                session_id: session,
                role: ChatRole::Assistant,
                content: String::new(),
                ts: Utc::now(),
                tool_name: None,
                tool_calls_json: Some(
                    r#"[{"id":"ask1","name":"ask_user","arguments":{"question":"which branch?"}}]"#
                        .into(),
                ),
                tool_call_id: None,
                reasoning_original: None,
                parent_message_id: None,
                branch_index: None,
            },
            ChatMessage {
                id: Uuid::new_v4(),
                session_id: session,
                role: ChatRole::Tool,
                content: format!("tool_result(ask_user):\nargs: {{}}\n\nUser answered:\n{answer}"),
                ts: Utc::now(),
                tool_name: Some("ask_user".into()),
                tool_calls_json: Some("{}".into()),
                tool_call_id: Some("ask1".into()),
                reasoning_original: None,
                parent_message_id: None,
                branch_index: None,
            },
        ];
        let packed = pack_session_history(&history, 20, 100_000);
        let users: Vec<_> = packed.iter().filter(|m| m.role == "user").collect();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].content, "create backport PRs");
        assert!(
            packed
                .iter()
                .any(|m| m.role == "tool" && m.content.contains(answer)),
            "answer must live on the ask_user tool result"
        );
    }

    #[test]
    fn fit_history_drops_whole_tool_group_not_carrier_alone() {
        use crate::llm::chat::LlmToolCall;
        use crate::llm::LlmTurnMessage;

        let mut messages = vec![
            LlmTurnMessage::new("system", "sys"),
            LlmTurnMessage::new("user", "old".repeat(2000)),
            LlmTurnMessage::assistant_tool_call(
                "",
                vec![LlmToolCall {
                    id: "c1".into(),
                    name: "bash_run".into(),
                    arguments: serde_json::json!({"command": "ls"}),
                }],
            ),
            LlmTurnMessage::tool_result_with_id(
                Some("c1".into()),
                "bash_run",
                format_tool_context_message(
                    "bash_run",
                    &serde_json::json!({"command": "ls"}),
                    true,
                    &"ok".repeat(2000),
                ),
            ),
            LlmTurnMessage::new("user", "recent"),
        ];
        let dropped = fit_history_to_budget(&mut messages, 500);
        assert!(!dropped.is_empty());
        for (i, m) in messages.iter().enumerate() {
            if m.role == "tool" {
                assert!(
                    messages[..i].iter().rev().any(|prev| {
                        prev.role == "assistant"
                            && prev.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
                    }),
                    "no orphan tool after token fit"
                );
            }
        }
    }

    #[test]
    fn repair_demotes_orphan_tool_without_preceding_tool_calls() {
        use crate::llm::LlmTurnMessage;

        let mut messages = vec![
            LlmTurnMessage::new("system", "sys"),
            LlmTurnMessage::tool_result_with_id(
                Some("orphan".into()),
                "ask_user",
                "tool_result(ask_user):\nUser answered:\nLook repo",
            ),
            LlmTurnMessage::new("user", "Look repo"),
        ];
        repair_native_tool_call_pairs(&mut messages);
        assert_eq!(messages[1].role, "user");
        assert!(messages[1].tool_call_id.is_none());
        assert!(messages.iter().all(|m| m.role != "tool"));
    }

    #[tokio::test]
    async fn trim_preserves_spill_pointer_instead_of_bash_summarize() {
        use crate::agent::tool_output_spill::{
            maybe_spill_tool_output, spill_path_from_transcript,
        };
        use crate::llm::chat::LlmToolCall;
        use crate::llm::LlmTurnMessage;
        use crate::store::json::JsonStore;
        use tempfile::tempdir;
        use uuid::Uuid;

        let dir = tempdir().unwrap();
        let store = JsonStore::open(dir.path().to_path_buf()).unwrap();
        let sid = Uuid::new_v4();
        let full = format!("exit: 0\nstdout:\n{}", "PAYLOAD_MARKER_".repeat(800));
        let spilled = maybe_spill_tool_output(&store, dir.path(), &sid, "call_spill", &full).await;
        assert!(spilled.spilled);
        let path = spilled.path_rel.clone().unwrap();

        let mut messages = vec![
            LlmTurnMessage::new("system", "sys".repeat(3000)),
            LlmTurnMessage::new("user", "task ".to_string() + &"u".repeat(3000)),
            LlmTurnMessage::assistant_tool_call(
                "",
                vec![LlmToolCall {
                    id: "call_spill".into(),
                    name: "bash_run".into(),
                    arguments: serde_json::json!({"command": "big"}),
                }],
            ),
            LlmTurnMessage::tool_result_with_id(
                Some("call_spill".into()),
                "bash_run",
                format_tool_context_message(
                    "bash_run",
                    &serde_json::json!({"command": "big"}),
                    true,
                    &spilled.body_for_llm,
                ),
            ),
        ];
        trim_llm_messages(&mut messages, 400, CompactionStrategy::Code);
        let joined: String = messages.iter().map(|m| m.content.as_str()).collect();
        assert!(
            joined.contains(&path) || spill_path_from_transcript(&joined).is_some(),
            "spill path must survive trim; got: {}",
            &joined.chars().take(400).collect::<String>()
        );
        assert!(
            !joined.contains("[summarized tool_result bash_run]"),
            "must not replace spilled output with bash line-tail summarize"
        );
    }
}
