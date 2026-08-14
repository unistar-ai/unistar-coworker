//! Chat progress events and flow-line formatting — extracted from `chat_loop.rs`.
//! The `ChatProgress` enum is the TUI/Web rendering contract; helpers here only
//! format and emit, never mutate turn state.

use serde_json::Value;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::agent::chat_snapshot::ContextSnapshot;
use crate::agent::context::truncate_chars;
use crate::app::AppEvent;

#[derive(Debug, Clone)]
pub enum ChatProgress {
    TurnThinking {
        turn: u32,
        elapsed_secs: u64,
    },
    ToolStart {
        name: String,
        args_short: String,
        /// Full tool args JSON for Web UI (display line stays short).
        tool_args_json: String,
        /// Native `tool_calls[].id` — pairs Start/Done when multiple same-name tools run in parallel.
        tool_call_id: String,
    },
    /// Heartbeat while a readonly MCP tool is in flight (elapsed / paging hint).
    ToolProgress {
        name: String,
        detail: String,
    },
    ToolDone {
        name: String,
        args_short: String,
        ok: bool,
        elapsed_ms: u128,
        /// Capped body for TUI expand (see `chat_tool_outputs`).
        output_preview: String,
        /// Same id as the matching [`Self::ToolStart`] (empty for legacy emitters).
        tool_call_id: String,
    },
    /// In-progress native tool call label while streaming.
    ToolPending {
        label: String,
    },
    ApprovalQueued {
        approval_id: Uuid,
        session_id: Uuid,
        tool_name: String,
        tool_args_json: String,
        description: String,
        /// Native `tool_calls[].id` so deny/approve resume keeps OpenAI pairing.
        tool_call_id: String,
    },
    /// Mutating tool auto-approved or resolved without the TUI popup.
    ApprovalResolved {
        approval_id: Uuid,
        tool_name: String,
        approved: bool,
        detail: String,
    },
    /// `ask_user` paused — waiting for a human answer (applied as the tool result).
    UserQuestionQueued {
        question_id: Uuid,
        session_id: Uuid,
        question: String,
        options: Vec<String>,
        context: Option<String>,
        tool_call_id: String,
        tool_args_json: String,
    },
    /// User answered an `ask_user` pause; turn continues.
    UserAnswerResolved {
        question_id: Uuid,
        /// Full answer text (also used as the ask_user tool result body).
        answer: String,
    },
    /// Summarizing streamed thinking via think=false LLM before the next step.
    ReasoningCompressing,
    /// Incremental assistant reply text while streaming.
    AssistantPartial {
        text: String,
    },
    /// Ollama thinking tokens (internal reasoning — not the final answer).
    ReasoningPartial {
        text: String,
    },
    /// Trimmed LLM messages sent on the next step (for TUI context panel).
    ContextSnapshot(ContextSnapshot),
    /// Harness blocked a repeated tool call before execution.
    DuplicateToolBlocked {
        tool_name: String,
        args_short: String,
        attempt: u32,
    },
    /// Harness rejected a tool call before execution (missing args, bad name, etc.).
    HarnessNudge {
        retry: u32,
        preview: String,
    },
    /// Reasoning summary materialized and persisted to the session store.
    ReasoningSummary {
        preview: String,
        /// Full reasoning body for expandable transcript rows.
        body: String,
        /// Raw (uncompressed) thinking trace, when it differs from `body`.
        /// `None` when no LLM compression occurred (body == original).
        original: Option<String>,
    },
    /// Transient skill / MCP flow in Messages (live only — like reasoning).
    ActivityFlow {
        kind: ActivityFlowKind,
        text: String,
    },
    /// Clear transient activity flow (tool/skill step finished).
    ActivityFlowClear,
}

/// Skill load vs MCP meta-tool trace shown transiently in the Messages pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityFlowKind {
    Skill,
    Github,
}

/// Live-only skill/MCP flow body for the Messages tail.
#[derive(Debug, Clone)]
pub struct ChatActivityFlow {
    pub kind: ActivityFlowKind,
    pub text: String,
}

/// Tools whose start/done rows are shown as transient activity, not persistent ✓/→ lines.
pub fn is_flow_activity_tool(name: &str) -> bool {
    matches!(
        name,
        "tool_list"
            | "tool_list_category"
            | "tool_search"
            | "tool_describe"
            | "tool_call"
            | "resource_read"
    )
}

pub(crate) fn activity_flow_kind_for_tool(name: &str) -> ActivityFlowKind {
    if matches!(name, "skill_load") {
        ActivityFlowKind::Skill
    } else {
        ActivityFlowKind::Github
    }
}

pub(crate) fn emit_activity_flow(
    progress: &Option<broadcast::Sender<AppEvent>>,
    kind: ActivityFlowKind,
    text: impl Into<String>,
) {
    let body = text.into();
    if body.trim().is_empty() {
        return;
    }
    emit_progress(progress, ChatProgress::ActivityFlow { kind, text: body });
}

pub(crate) fn emit_activity_flow_clear(progress: &Option<broadcast::Sender<AppEvent>>) {
    emit_progress(progress, ChatProgress::ActivityFlowClear);
}

pub fn format_skill_bootstrap_flow(skills: &[crate::engine::SkillSpec]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut lines = vec!["Preparing skills for this question:".to_string()];
    for skill in skills {
        if skill.tool_refs.is_empty() {
            lines.push(format!("  • {}", skill.name));
        } else {
            lines.push(format!(
                "  • {} — warm {}",
                skill.name,
                skill.tool_refs.join(", ")
            ));
        }
    }
    lines.join("\n")
}

pub(crate) fn format_flow_tool_start(name: &str, args: &Value) -> String {
    let args_short = format_tool_args_short(args);
    let header = match name {
        "tool_call" => {
            let inner = args.get("name").and_then(|v| v.as_str()).unwrap_or("?");
            format!("tool_call → {inner}")
        }
        "skill_load" => {
            let skill = args.get("name").and_then(|v| v.as_str()).unwrap_or("?");
            format!("skill_load → {skill}")
        }
        "resource_read" => "resource_read".to_string(),
        _ => name.to_string(),
    };
    if args_short.is_empty() {
        header
    } else {
        format!("{header}\n  args: {args_short}")
    }
}

pub(crate) fn format_flow_tool_done(name: &str, args: &Value, ok: bool, preview: &str) -> String {
    let mut text = format_flow_tool_start(name, args);
    let mark = if ok { "ok" } else { "failed" };
    text.push_str(&format!("\n  → {mark}"));
    let snippet = preview
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(preview);
    let snippet = truncate_chars(snippet, 240);
    if !snippet.trim().is_empty() {
        text.push_str(&format!("\n  {snippet}"));
    }
    text
}

impl ChatProgress {
    pub fn show_in_log(&self) -> bool {
        !matches!(
            self,
            Self::TurnThinking { .. }
                | Self::AssistantPartial { .. }
                | Self::ReasoningPartial { .. }
                | Self::ReasoningCompressing
                | Self::ContextSnapshot(_)
                | Self::ToolPending { .. }
                | Self::ToolProgress { .. }
                | Self::ActivityFlow { .. }
                | Self::ActivityFlowClear
        )
    }

    pub fn display_line(&self) -> String {
        match self {
            Self::ContextSnapshot(_) => String::new(),
            Self::TurnThinking { .. } => "  … thinking".into(),
            Self::AssistantPartial { .. } | Self::ReasoningPartial { .. } => String::new(),
            Self::ToolPending { .. } => String::new(),
            Self::ToolProgress { .. } => String::new(),
            Self::ToolStart {
                name, args_short, ..
            } => {
                if args_short.is_empty() {
                    format!("  → {name}")
                } else {
                    format!("  → {name}({args_short})")
                }
            }
            Self::ToolDone {
                name,
                args_short,
                ok,
                elapsed_ms,
                output_preview: _,
                tool_call_id: _,
            } => {
                let mark = if *ok { "✓" } else { "✗" };
                if args_short.is_empty() {
                    format!("  {mark} {name} ({elapsed_ms}ms)")
                } else {
                    format!("  {mark} {name}({args_short}) ({elapsed_ms}ms)")
                }
            }
            Self::ApprovalQueued {
                approval_id,
                tool_name,
                ..
            } => format!("  ⏳ approval pending: {tool_name} ({approval_id})"),
            Self::ApprovalResolved {
                tool_name,
                approved,
                ..
            } => {
                let mark = if *approved { "✓" } else { "✗" };
                format!("  {mark} approval resolved: {tool_name}")
            }
            Self::UserQuestionQueued { question, .. } => {
                let preview = truncate_chars(question, 80);
                format!("  ❓ ask_user: {preview}")
            }
            Self::UserAnswerResolved { answer, .. } => {
                let preview = truncate_chars(answer.trim(), 80);
                format!("  ✓ ask_user answered: {preview}")
            }
            Self::ReasoningCompressing => "  … summarizing reasoning".into(),
            Self::DuplicateToolBlocked {
                tool_name,
                args_short,
                attempt,
            } => {
                if args_short.is_empty() {
                    format!("  ⚠ duplicate {tool_name} (attempt {attempt})")
                } else {
                    format!("  ⚠ duplicate {tool_name}({args_short}) (attempt {attempt})")
                }
            }
            Self::HarnessNudge { retry, preview } => {
                format!("  ⚠ harness retry {retry}: {preview}")
            }
            Self::ReasoningSummary { preview, .. } => format!("  … reasoning: {preview}"),
            Self::ActivityFlow { .. } | Self::ActivityFlowClear => String::new(),
        }
    }

    pub fn status_text(&self) -> String {
        match self {
            Self::ContextSnapshot(_) => String::new(),
            Self::ActivityFlow { kind, .. } => match kind {
                ActivityFlowKind::Skill => "chat: loading skill…".into(),
                ActivityFlowKind::Github => "chat: GitHub…".into(),
            },
            Self::ActivityFlowClear => String::new(),
            Self::ReasoningCompressing => "chat: summarizing reasoning…".into(),
            Self::TurnThinking { turn, elapsed_secs } => {
                format!("chat thinking (step {turn}, {elapsed_secs}s)…")
            }
            Self::AssistantPartial { .. } => "chat: streaming reply…".into(),
            Self::ReasoningPartial { .. } => "chat: reasoning…".into(),
            Self::ToolPending { label } => format!("chat: {label}…"),
            Self::ToolProgress { name, detail } => format!("chat: {name} ({detail})…"),
            Self::ToolStart { name, .. } => format!("chat: {name}…"),
            Self::ToolDone { name, .. } => format!("chat: {name} done"),
            Self::ApprovalQueued { tool_name, .. } => {
                format!("chat: approval pending — confirm in popup ({tool_name})")
            }
            Self::ApprovalResolved {
                tool_name,
                approved,
                ..
            } => {
                if *approved {
                    format!("chat: approval auto-approved ({tool_name})")
                } else {
                    format!("chat: approval failed ({tool_name})")
                }
            }
            Self::UserQuestionQueued { question, .. } => {
                let preview = truncate_chars(question, 60);
                format!("chat: waiting for your answer — {preview}")
            }
            Self::UserAnswerResolved { .. } => "chat: answer received…".into(),
            Self::DuplicateToolBlocked {
                tool_name, attempt, ..
            } => {
                format!("chat: duplicate {tool_name} (attempt {attempt})")
            }
            Self::HarnessNudge { retry, .. } => {
                format!("chat: harness correction {retry}")
            }
            Self::ReasoningSummary { .. } => String::new(),
        }
    }
}

pub fn format_tool_args_short(args: &Value) -> String {
    let args = crate::agent::redact::redact_sensitive(args);
    let Some(map) = args.as_object() else {
        return String::new();
    };
    if map.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = map
        .iter()
        .take(3)
        .map(|(key, value)| format!("{key}={}", format_arg_value(value)))
        .collect();
    if map.len() > 3 {
        parts.push("…".into());
    }
    parts.join(", ")
}

fn format_arg_value(value: &Value) -> String {
    match value {
        Value::String(s) => truncate_chars(s, 28),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        other => truncate_chars(&other.to_string(), 28),
    }
}

pub(crate) fn emit_progress(progress: &Option<broadcast::Sender<AppEvent>>, event: ChatProgress) {
    if let Some(tx) = progress {
        let _ = tx.send(AppEvent::ChatProgress(event));
    }
}
