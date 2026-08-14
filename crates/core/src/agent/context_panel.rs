//! Context-panel formatting — extracted from `context.rs`.
//! Human-readable rendering of tools/system/skill sections and per-turn bodies
//! for the TUI/Web LLM Context view.

use serde_json::{json, Value};

use crate::agent::context::{format_tool_context_message, tool_context_message_has_args};
use crate::agent::context_trimming::{
    llm_message_is_tool_result, llm_message_tool_label, strip_reasoning_summary_marker,
};
use crate::llm::LlmTurnMessage;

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
