//! Context-panel snapshot construction — extracted from `chat_loop.rs`.
//! Pure-ish view building over the LLM message list plus the `emit_*` wrapper
//! that ships the snapshot to TUI/Web subscribers.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{broadcast, Mutex};
use uuid::Uuid;

use crate::agent::budget::TokenBudget;
use crate::agent::chat_discovery::ChatDiscoveryState;
use crate::agent::chat_progress::{emit_progress, ChatProgress};
use crate::agent::context::{
    analyze_context_trim_metadata, context_panel_store_tool_rows, estimate_message_tokens,
    estimate_messages_tokens, estimate_tokens, estimate_tools_tokens,
    format_context_panel_line_content, format_tools_for_context_panel,
    is_current_user_task_content, is_reasoning_summary_content, llm_turn_is_tool_result,
    skill_body_for_context_panel, tool_names_from_definitions, ContextPanelSources,
};
use crate::agent::tool_catalog;
use crate::app::AppEvent;
use crate::config::ChatToolMode;
use crate::engine::SkillSpec;
use crate::llm::LlmTurnMessage;

#[derive(Debug, Clone)]
pub struct ContextLine {
    /// TUI label — may differ from the LLM API role (e.g. tool results are API `user`).
    pub display_role: String,
    pub content: String,
    pub tokens: u32,
    /// Raw (uncompressed) thinking trace for reasoning rows, when compression
    /// was applied. The LLM only receives `content` (summary).
    pub reasoning_original: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ContextSkillBlock {
    pub name: String,
    pub body: String,
    pub tokens: u32,
    /// Frontmatter `description` — shown in the context panel skill preview.
    pub description: String,
    /// Frontmatter `always: true` — always-on skills are flagged in the preview.
    pub always: bool,
    /// Frontmatter `skills:` refs (technique skills this skill pulls in).
    pub skills: Vec<String>,
    /// Frontmatter `tools:` refs (business/harness tools this skill declares).
    pub tools: Vec<String>,
    /// Frontmatter `argument-hint` — usage cue shown in the preview.
    pub argument_hint: String,
    /// Frontmatter `intent_phrases` — lazy-routing trigger phrases.
    pub intent_phrases: Vec<String>,
    /// Frontmatter `intent_bonus_keywords` — bonus scoring substrings.
    pub intent_bonus_keywords: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ContextSnapshot {
    pub turn: u32,
    /// Estimated tokens in the current LLM message list.
    pub message_tokens: u32,
    /// Estimated tokens in native `tools[]` for the current/next LLM step.
    pub tools_tokens: u32,
    /// Readable tool schema text (matches API `tools[]` payload).
    pub tools_body: String,
    /// Tool function names exposed on this step.
    pub tool_names: Vec<String>,
    /// Technique skills injected via the system prompt (`## Techniques`).
    pub skill_blocks: Vec<ContextSkillBlock>,
    /// Sum of [`ContextSkillBlock::tokens`] (included in `message_tokens`).
    pub skills_tokens: u32,
    /// Input budget for messages + tools (context_limit minus fixed reserves).
    pub input_budget: u32,
    /// Model context window from config (llm.context_limit).
    pub context_limit: u32,
    pub message_count: usize,
    pub messages: Vec<ContextLine>,
    pub runtime_context_revision: Option<u64>,
    /// Count from `[N earlier message(s) omitted …]` markers in the LLM list.
    pub context_trimmed_turns: u32,
    /// Human-readable trim/summary note for the context panel.
    pub context_summary_note: Option<String>,
}

impl ContextSnapshot {
    pub fn total_tokens(&self) -> u32 {
        self.message_tokens.saturating_add(self.tools_tokens)
    }
}

pub fn build_context_snapshot(
    messages: &[LlmTurnMessage],
    turn: u32,
    token_budget: &TokenBudget,
    native_tools: &[Value],
    loaded_skills: &[SkillSpec],
    runtime_panel: Option<(&str, u64)>,
    panel_sources: ContextPanelSources<'_>,
) -> ContextSnapshot {
    let message_tokens = estimate_messages_tokens(messages);
    let tools_tokens = estimate_tools_tokens(native_tools);
    let tools_body = format_tools_for_context_panel(native_tools);
    let tool_names = tool_names_from_definitions(native_tools);
    let skill_blocks: Vec<ContextSkillBlock> = loaded_skills
        .iter()
        .map(|s| {
            let body = skill_body_for_context_panel(&s.body);
            let tokens = estimate_tokens(&body);
            ContextSkillBlock {
                name: s.name.clone(),
                body,
                tokens,
                description: s.description.clone(),
                always: s.always_load,
                skills: s.skill_refs.clone(),
                tools: s.tool_refs.clone(),
                argument_hint: s.argument_hint.clone(),
                intent_phrases: s.intent_phrases.clone(),
                intent_bonus_keywords: s.intent_bonus_keywords.clone(),
            }
        })
        .collect();
    let skills_tokens = skill_blocks.iter().map(|s| s.tokens).sum();
    let store_tools = panel_sources
        .store_messages
        .map(context_panel_store_tool_rows)
        .unwrap_or_default();
    let mut tool_idx = 0usize;
    let runtime_body = runtime_panel.map(|(body, _)| body);
    let lines: Vec<ContextLine> = messages
        .iter()
        .map(|m| {
            let store_tool = if llm_turn_is_tool_result(m) {
                let row = store_tools.get(tool_idx).copied();
                tool_idx += 1;
                row
            } else {
                None
            };
            let content = format_context_panel_line_content(
                m,
                store_tool,
                panel_sources.skill_registry,
                runtime_body,
            );
            ContextLine {
                display_role: context_display_role(m.role, &m.content),
                content,
                tokens: estimate_message_tokens(m),
                reasoning_original: if is_reasoning_summary_content(&m.content) {
                    panel_sources
                        .reasoning_originals
                        .and_then(|originals| originals.get(&m.content).cloned())
                } else {
                    None
                },
            }
        })
        .collect();
    let (context_trimmed_turns, context_summary_note) = analyze_context_trim_metadata(messages);
    ContextSnapshot {
        turn,
        message_tokens,
        tools_tokens,
        tools_body,
        tool_names,
        skill_blocks,
        skills_tokens,
        input_budget: token_budget.input_budget(),
        context_limit: token_budget.context_limit,
        message_count: messages.len(),
        messages: lines,
        runtime_context_revision: runtime_panel.map(|(_, rev)| rev),
        context_trimmed_turns,
        context_summary_note,
    }
}

/// Human-readable role for the context panel (API role alone is misleading).
pub fn context_display_role(api_role: &str, content: &str) -> String {
    if api_role == "system" {
        return "system".into();
    }
    let trimmed = content.trim_start();
    if trimmed.starts_with(crate::engine::SESSION_CONTEXT_PREFIX)
        || is_current_user_task_content(trimmed)
    {
        return "context".into();
    }
    if api_role == "assistant" {
        return "assistant".into();
    }
    if api_role == "tool" {
        return "tool".into();
    }
    if trimmed.starts_with("tool_result(")
        || trimmed.starts_with("tool_error(")
        || trimmed.starts_with("tool_approval_pending(")
        || trimmed.starts_with("tool_user_question_pending(")
        || trimmed.starts_with("[tool_result ")
        || trimmed.starts_with("[summarized tool_result ")
    {
        return "tool".into();
    }
    if trimmed.starts_with("[agent reasoning summary]") {
        return "reasoning".into();
    }
    if trimmed.starts_with("[earlier ")
        || trimmed.starts_with("[session history summary")
        || trimmed.contains("omitted from context")
        || trimmed.starts_with("Identical `")
        || trimmed.starts_with("Same tool call repeated")
        || trimmed.starts_with("Tool `")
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
    {
        return "harness".into();
    }
    "user".into()
}

pub(crate) async fn native_tools_for_session(
    discovery: &Arc<Mutex<ChatDiscoveryState>>,
    tool_mode: ChatToolMode,
) -> Vec<Value> {
    let state = discovery.lock().await;
    tool_catalog::ToolCatalog::new().native_tool_definitions_for_session(tool_mode, &state.warmed_tools)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn emit_context_snapshot(
    progress: &Option<broadcast::Sender<AppEvent>>,
    messages: &[LlmTurnMessage],
    turn: u32,
    token_budget: &TokenBudget,
    discovery: &Arc<Mutex<ChatDiscoveryState>>,
    tool_mode: ChatToolMode,
    runtime_panel: Option<(&str, u64)>,
    panel_store: Option<(&dyn crate::store::Store, Uuid)>,
    reasoning_originals: &HashMap<String, String>,
) {
    let store_messages = match panel_store {
        Some((store, session_id)) => store.list_chat_messages(&session_id, 300).await.ok(),
        None => None,
    };
    let native_tools = native_tools_for_session(discovery, tool_mode).await;
    let discovery_guard = discovery.lock().await;
    let loaded_skills = discovery_guard.loaded_skill_specs();
    let snap = build_context_snapshot(
        messages,
        turn,
        token_budget,
        &native_tools,
        &loaded_skills,
        runtime_panel,
        ContextPanelSources {
            store_messages: store_messages.as_deref(),
            skill_registry: Some(&discovery_guard.skill_registry),
            reasoning_originals: Some(reasoning_originals),
        },
    );
    emit_progress(progress, ChatProgress::ContextSnapshot(snap));
}
