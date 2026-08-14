//! Approval / ask_user resume plumbing — extracted from `chat_loop.rs`.
//! Applies human decisions to the store + LLM message list, keeping native
//! `tool_calls` pairing intact so providers accept the resumed turn.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use chrono::Utc;
use serde_json::Value;
use tokio::sync::{broadcast, Mutex};
use uuid::Uuid;

use crate::agent::ask_user_tool::{
    format_pending_question_body, format_user_answer_body_with_question, AskUserPause,
};
use crate::agent::budget::TokenBudget;
use crate::agent::chat_discovery::ChatDiscoveryState;
use crate::agent::chat_duplicate::push_harness_nudge;
use crate::agent::chat_loop::{
    append_tool_result_message, persist_native_assistant_tool_call_step, record_session_file_edit,
    run_chat_turn, store_update_session_runtime, ChatTurnInput, ChatTurnResult, ToolCallSummary,
};
use crate::agent::chat_progress::{
    emit_progress, format_tool_args_short, is_flow_activity_tool, ChatProgress,
};
use crate::agent::chat_snapshot::emit_context_snapshot;
use crate::agent::context::{
    format_tool_context_message, format_tool_user_question_pending_message,
    is_tool_approval_pending_transcript, is_tool_user_question_pending_transcript,
    repair_native_tool_call_pairs, truncate_chars,
};
use crate::agent::file_tools;
use crate::app::AppEvent;
use crate::config::{ChatToolMode, Config};
use crate::error::Result;
use crate::llm::chat::{ChatAgentStep, LlmToolCall};
use crate::llm::{LlmClient, LlmTurnMessage};
use crate::mcp::McpPool;
use crate::store::{ChatRole, Store};

#[derive(Debug, Clone)]
pub struct ResumeChatAfterApproval {
    pub approval_id: Uuid,
    pub approved: bool,
    pub detail: String,
    pub tool_name: String,
    pub tool_args: Value,
    /// Native API id matching the assistant `tool_calls[].id` for this tool.
    pub tool_call_id: String,
}

#[derive(Debug, Clone)]
pub struct ResumeChatAfterUserAnswer {
    pub question_id: Uuid,
    pub answer: String,
    pub tool_call_id: String,
    pub tool_args: Value,
}

#[allow(clippy::too_many_arguments)]
pub async fn resume_chat_after_approval(
    config: &Config,
    store: Arc<dyn Store>,
    mcp: Arc<McpPool>,
    llm: Arc<LlmClient>,
    session_id: Uuid,
    resume: ResumeChatAfterApproval,
    progress: Option<broadcast::Sender<AppEvent>>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<ChatTurnResult> {
    run_chat_turn(
        config,
        store,
        mcp,
        llm,
        ChatTurnInput {
            session_id: Some(session_id),
            user_message: String::new(),
            progress,
            cancel,
            resume: Some(resume),
            resume_user_answer: None,
            regenerate_from: None,
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn resume_chat_after_user_answer(
    config: &Config,
    store: Arc<dyn Store>,
    mcp: Arc<McpPool>,
    llm: Arc<LlmClient>,
    session_id: Uuid,
    resume: ResumeChatAfterUserAnswer,
    progress: Option<broadcast::Sender<AppEvent>>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<ChatTurnResult> {
    run_chat_turn(
        config,
        store,
        mcp,
        llm,
        ChatTurnInput {
            session_id: Some(session_id),
            user_message: String::new(),
            progress,
            cancel,
            resume: None,
            resume_user_answer: Some(resume),
            regenerate_from: None,
        },
    )
    .await
}

pub(crate) async fn apply_approval_resolution(
    store: &dyn Store,
    session_id: &Uuid,
    session: &mut crate::store::ChatSession,
    llm_messages: &mut Vec<LlmTurnMessage>,
    resume: &ResumeChatAfterApproval,
    progress: &Option<broadcast::Sender<AppEvent>>,
) -> Result<()> {
    let ResumeChatAfterApproval {
        approval_id,
        approved,
        detail,
        tool_name,
        tool_args,
        tool_call_id,
    } = resume;

    if *approved && file_tools::is_mutating_file_tool(tool_name) {
        record_session_file_edit(session, tool_name, tool_args, detail);
        store_update_session_runtime(store, session).await?;
    }

    let body = if *approved {
        format!("Approved: {detail}")
    } else {
        format!("Approval denied: {detail}")
    };
    let ctx = format_tool_context_message(tool_name, tool_args, *approved, &body);
    let marker = format!("approval_id={approval_id}");
    let history = store.list_chat_messages(session_id, 10_000).await?;

    let mut resolved_call_id = tool_call_id.clone();
    if resolved_call_id.is_empty() {
        if let Some(id) = history.iter().rev().find_map(|m| {
            if m.role != ChatRole::Tool {
                return None;
            }
            if m.content.contains(&marker)
                || (m.tool_name.as_deref() == Some(tool_name.as_str())
                    && (is_tool_approval_pending_transcript(&m.content)
                        || m.content.contains("Approval denied:")
                        || m.content.contains("Approved:")))
            {
                return m.tool_call_id.clone();
            }
            None
        }) {
            resolved_call_id = id;
        }
    }
    if resolved_call_id.is_empty() {
        if let Some(id) = llm_messages.iter().rev().find_map(|m| {
            m.tool_calls
                .as_ref()?
                .iter()
                .find(|c| c.name == *tool_name)
                .map(|c| c.id.clone())
        }) {
            resolved_call_id = id;
        }
    }

    if let Some(msg) = history
        .iter()
        .rev()
        .find(|m| m.role == ChatRole::Tool && m.content.contains(&marker))
        .cloned()
        .or_else(|| {
            if resolved_call_id.is_empty() {
                return None;
            }
            history
                .iter()
                .rev()
                .find(|m| {
                    m.role == ChatRole::Tool
                        && m.tool_call_id.as_deref() == Some(resolved_call_id.as_str())
                })
                .cloned()
        })
    {
        let mut updated = msg;
        updated.content = ctx.clone();
        if updated.tool_call_id.is_none() && !resolved_call_id.is_empty() {
            updated.tool_call_id = Some(resolved_call_id.clone());
        }
        updated.ts = Utc::now();
        store.update_chat_message(&updated).await?;
    }

    ensure_assistant_tool_call_carrier(llm_messages, &resolved_call_id, tool_name, tool_args);

    let existing = llm_messages.iter_mut().rev().find(|m| {
        m.role == "tool"
            && (m.content.contains(&marker)
                || (!resolved_call_id.is_empty()
                    && m.tool_call_id.as_deref() == Some(resolved_call_id.as_str()))
                || (m.tool_name.as_deref() == Some(tool_name.as_str())
                    && is_tool_approval_pending_transcript(&m.content)))
    });
    if let Some(msg) = existing {
        msg.content = ctx.clone();
        if msg.tool_call_id.is_none() && !resolved_call_id.is_empty() {
            msg.tool_call_id = Some(resolved_call_id.clone());
        }
        msg.tool_name = Some(tool_name.clone());
    } else {
        let insert_at = tool_result_insert_index(llm_messages, &resolved_call_id);
        llm_messages.insert(
            insert_at,
            LlmTurnMessage::tool_result_with_id(
                (!resolved_call_id.is_empty()).then(|| resolved_call_id.clone()),
                tool_name,
                ctx,
            ),
        );
    }
    repair_native_tool_call_pairs(llm_messages);

    emit_progress(
        progress,
        ChatProgress::ApprovalResolved {
            approval_id: *approval_id,
            tool_name: tool_name.clone(),
            approved: *approved,
            detail: detail.clone(),
        },
    );
    // Close the orphan ToolStart from the pre-approval path so UI status is not
    // stuck on "running" / 执行中 after the tool already finished.
    emit_approval_tool_done(progress, tool_name, tool_args, *approved, detail);
    if *approved && crate::agent::review_gate::is_review_gated_tool(tool_name) {
        push_harness_nudge(
            llm_messages,
            format!(
                "Tool `{tool_name}` was approved and ran successfully. \
                 Do not call it again for the same task — reply to the user in natural language."
            ),
        );
    }
    Ok(())
}

/// Emit `ToolDone` after approval so transcript/UI can pair it with the earlier `ToolStart`.
pub(crate) fn emit_approval_tool_done(
    progress: &Option<broadcast::Sender<AppEvent>>,
    tool_name: &str,
    tool_args: &Value,
    approved: bool,
    detail: &str,
) {
    emit_approval_tool_done_with_id(progress, tool_name, tool_args, approved, detail, "");
}

pub(crate) fn emit_approval_tool_done_with_id(
    progress: &Option<broadcast::Sender<AppEvent>>,
    tool_name: &str,
    tool_args: &Value,
    approved: bool,
    detail: &str,
    tool_call_id: &str,
) {
    if is_flow_activity_tool(tool_name) {
        return;
    }
    emit_progress(
        progress,
        ChatProgress::ToolDone {
            name: tool_name.to_string(),
            args_short: format_tool_args_short(tool_args),
            ok: approved,
            elapsed_ms: 0,
            output_preview: truncate_chars(detail, 6_000),
            tool_call_id: tool_call_id.to_string(),
        },
    );
}

/// Legacy / review-gate pauses sometimes stored only the tool result. Inject a
/// matching assistant `tool_calls` carrier so providers accept the resume turn.
pub(crate) fn ensure_assistant_tool_call_carrier(
    messages: &mut Vec<LlmTurnMessage>,
    tool_call_id: &str,
    tool_name: &str,
    tool_args: &Value,
) {
    if tool_call_id.is_empty() {
        return;
    }
    let has_carrier = messages.iter().any(|m| {
        m.role == "assistant"
            && m.tool_calls
                .as_ref()
                .is_some_and(|calls| calls.iter().any(|c| c.id == tool_call_id))
    });
    if has_carrier {
        return;
    }
    let insert_at = messages
        .iter()
        .position(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some(tool_call_id))
        .or_else(|| {
            messages.iter().position(|m| {
                m.role == "tool"
                    && m.tool_name.as_deref() == Some(tool_name)
                    && is_tool_approval_pending_transcript(&m.content)
            })
        })
        .unwrap_or(messages.len());
    messages.insert(
        insert_at,
        LlmTurnMessage::assistant_tool_call(
            String::new(),
            vec![LlmToolCall {
                id: tool_call_id.to_string(),
                name: tool_name.to_string(),
                arguments: tool_args.clone(),
            }],
        ),
    );
}

pub(crate) async fn apply_user_answer_resolution(
    store: &dyn Store,
    session_id: &Uuid,
    llm_messages: &mut Vec<LlmTurnMessage>,
    resume: &ResumeChatAfterUserAnswer,
    progress: &Option<broadcast::Sender<AppEvent>>,
) -> Result<()> {
    let ResumeChatAfterUserAnswer {
        question_id,
        answer,
        tool_call_id,
        tool_args,
    } = resume;

    let question = tool_args
        .get("question")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let body = format_user_answer_body_with_question(question, answer);
    let ctx = format_tool_context_message("ask_user", tool_args, true, &body);
    let marker = format!("question_id={question_id}");
    let history = store.list_chat_messages(session_id, 10_000).await?;
    if let Some(msg) = history
        .iter()
        .rev()
        .find(|m| m.role == ChatRole::Tool && m.content.contains(&marker))
    {
        let mut updated = msg.clone();
        updated.content = ctx.clone();
        if updated.tool_call_id.is_none() && !tool_call_id.is_empty() {
            updated.tool_call_id = Some(tool_call_id.clone());
        }
        updated.ts = Utc::now();
        store.update_chat_message(&updated).await?;
    }

    let existing = llm_messages.iter_mut().rev().find(|m| {
        m.role == "tool"
            && (m.content.contains(&marker)
                || (!tool_call_id.is_empty()
                    && m.tool_call_id.as_deref() == Some(tool_call_id.as_str()))
                || (m.tool_name.as_deref() == Some("ask_user")
                    && is_tool_user_question_pending_transcript(&m.content)))
    });
    if let Some(msg) = existing {
        msg.content = ctx.clone();
        if msg.tool_call_id.is_none() && !tool_call_id.is_empty() {
            msg.tool_call_id = Some(tool_call_id.clone());
        }
        msg.tool_name = Some("ask_user".into());
    } else {
        // Insert after the owning assistant tool_calls — never after a later user
        // message, which would create an orphan tool turn the provider rejects.
        let insert_at = tool_result_insert_index(llm_messages, tool_call_id);
        llm_messages.insert(
            insert_at,
            LlmTurnMessage::tool_result_with_id(
                (!tool_call_id.is_empty()).then(|| tool_call_id.clone()),
                "ask_user",
                ctx,
            ),
        );
    }
    repair_native_tool_call_pairs(llm_messages);

    emit_progress(
        progress,
        ChatProgress::UserAnswerResolved {
            question_id: *question_id,
            answer: answer.trim().to_string(),
        },
    );
    Ok(())
}

/// Index immediately after the assistant `tool_calls` block that owns `tool_call_id`
/// (or after its existing tool results). Falls back to end-of-list only when no
/// carrier exists (repair will demote an orphan if needed).
fn tool_result_insert_index(messages: &[LlmTurnMessage], tool_call_id: &str) -> usize {
    let mut carrier = None;
    for (i, m) in messages.iter().enumerate().rev() {
        if m.role != "assistant" {
            continue;
        }
        let Some(calls) = &m.tool_calls else {
            continue;
        };
        if calls.is_empty() {
            continue;
        }
        if !tool_call_id.is_empty() {
            if calls.iter().any(|c| c.id == tool_call_id) {
                carrier = Some(i);
                break;
            }
            continue;
        }
        if calls.iter().any(|c| c.name == "ask_user") {
            carrier = Some(i);
            break;
        }
    }
    let Some(start) = carrier else {
        return messages.len();
    };
    let mut end = start + 1;
    while end < messages.len() && messages[end].role == "tool" {
        end += 1;
    }
    end
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn queue_ask_user_pause(
    store: &dyn Store,
    session_id: &Uuid,
    step: &ChatAgentStep,
    progress: &Option<broadcast::Sender<AppEvent>>,
    llm_messages: &mut Vec<LlmTurnMessage>,
    tool_calls: &mut Vec<ToolCallSummary>,
    pause: &AskUserPause,
    llm_rounds: u32,
    token_budget: &TokenBudget,
    discovery: Arc<Mutex<ChatDiscoveryState>>,
    tool_mode: ChatToolMode,
    runtime_panel: (String, u64),
    reasoning_originals: &HashMap<String, String>,
) -> Result<()> {
    persist_native_assistant_tool_call_step(store, session_id, step).await?;

    let pending_body = format_pending_question_body(&pause.request);
    let body = format_tool_user_question_pending_message(
        "ask_user",
        &pause.tool_args,
        pause.question_id,
        &pending_body,
    );

    emit_progress(
        progress,
        ChatProgress::UserQuestionQueued {
            question_id: pause.question_id,
            session_id: *session_id,
            question: pause.request.question.clone(),
            options: pause.request.options.clone(),
            context: pause.request.context.clone(),
            tool_call_id: pause.tool_call_id.clone(),
            tool_args_json: pause.tool_args.to_string(),
        },
    );
    tool_calls.push(ToolCallSummary {
        tool_name: "ask_user".into(),
        output: pending_body.clone(),
    });
    append_tool_result_message(
        store,
        session_id,
        &body,
        "ask_user",
        pause.tool_args.to_string(),
        Some(pause.tool_call_id.as_str()),
    )
    .await?;
    llm_messages.push(LlmTurnMessage::tool_result_with_id(
        Some(pause.tool_call_id.clone()),
        "ask_user",
        body,
    ));
    emit_context_snapshot(
        progress,
        llm_messages,
        llm_rounds,
        token_budget,
        &discovery,
        tool_mode,
        Some((runtime_panel.0.as_str(), runtime_panel.1)),
        Some((store, *session_id)),
        reasoning_originals,
    )
    .await;
    Ok(())
}
