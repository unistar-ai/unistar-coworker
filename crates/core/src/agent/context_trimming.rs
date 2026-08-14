//! Context trimming & compaction — extracted from `context.rs`.
//! Strategy-aware tool-result capping/summarization, LLM collapse of old turns,
//! local prune-first fallback, and native tool_call pair repair.

use std::collections::HashMap;

use crate::agent::context::{
    estimate_messages_tokens, estimate_tokens, format_history_for_summary,
    is_current_user_task_content, is_harness_nudge_content, is_tool_approval_pending_transcript,
    is_tool_user_question_pending_transcript, strip_transcript_args_block, truncate_chars,
    truncate_chars_head_tail, EARLIER_CONTEXT_SUMMARY_PREFIX,
};
use crate::agent::parse::{parse_issue_line, parse_pr_line};
use crate::engine::SESSION_CONTEXT_PREFIX;
use crate::error::Result;
use crate::llm::{LlmClient, LlmTurnMessage};
use crate::store::{ChatMessage, ChatRole};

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

pub(crate) fn summarize_coding_tool_content(tool_name: &str, content: &str) -> String {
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

pub(crate) fn summarize_ops_tool_content(tool_name: &str, content: &str) -> String {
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

pub(crate) fn first_removable_message_index(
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

pub(crate) fn is_context_protected_content(content: &str) -> bool {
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

pub(crate) fn collapsible_indices_for_summary(messages: &[LlmTurnMessage], tail_protect: usize) -> Vec<usize> {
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
pub(crate) async fn try_collapse_old_messages_with_llm(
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

pub(crate) async fn summarize_history_batch(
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
pub(crate) fn prune_tool_outputs_before_summary(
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

pub(crate) fn compress_oldest_tool_in_slice(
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

/// End index (exclusive) of the removable span starting at `idx`.
/// Native tool-call groups are removed as a single unit.
pub(crate) fn removable_llm_span_end(messages: &[LlmTurnMessage], idx: usize) -> usize {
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
pub(crate) fn first_removable_llm_index(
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

pub(crate) fn llm_message_is_tool_result(msg: &LlmTurnMessage) -> bool {
    msg.role == "tool" || is_tool_result_message(&msg.content)
}

pub(crate) fn llm_message_tool_label(msg: &LlmTurnMessage) -> String {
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
