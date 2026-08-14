//! Session-history packing — extracted from `context.rs`.
//! Converts persisted store history into budget-bounded LLM turns, keeping
//! native tool-call groups atomic and optionally summarizing dropped segments.

use crate::agent::budget::TokenBudget;
use crate::agent::context::{
    estimate_messages_tokens, format_history_for_summary, format_tool_context_message,
    is_tool_user_question_pending_transcript, tool_context_message_has_args,
    tool_transcript_indicates_failure, SESSION_HISTORY_SUMMARY_PREFIX,
};
use crate::agent::context_trimming::{
    compress_oldest_tool_in_slice, first_removable_llm_index, removable_llm_span_end,
    repair_native_tool_call_pairs, summarize_history_batch, CompactionStrategy,
};
use crate::error::Result;
use crate::llm::{LlmClient, LlmTurnMessage};
use crate::store::{ChatMessage, ChatRole};

pub(crate) fn fit_history_to_budget(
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

/// Resolve how many tokens prior session turns may use.
pub fn history_token_budget(budget: &TokenBudget, configured: u32) -> u32 {
    if configured > 0 {
        return configured.min(budget.input_budget() * 3 / 4);
    }
    budget.history_budget()
}
