use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::Value;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::agent::ask_user_tool::{self, is_ask_user_tool, AskUserPause};
use crate::agent::bash_tool;
use crate::agent::budget::TokenBudget;
use crate::agent::chat_completion_judge::{
    completion_rejected_nudge, judge_turn_completion, ToolUseSummary,
};
use crate::agent::chat_discovery::ChatDiscoveryState;
use crate::agent::chat_duplicate::{
    duplicate_tool_block_reason, fulfill_duplicate_readonly_tool, harness_retry_or_stop,
    maybe_block_duplicate_tool_call, prune_stale_missing_arg_nudges, push_harness_nudge,
    DuplicateToolBlock, MAX_HARNESS_CORRECTIONS,
};
use crate::agent::chat_stream::persist_interim_assistant_message;

use crate::agent::context::{
    ensure_current_user_task, estimate_tools_tokens, format_tool_approval_pending_message,
    format_tool_context_message, history_token_budget, message_budget_for_tools,
    pack_session_history_with_llm, trim_llm_messages_with_llm, trim_system_content,
};
use crate::agent::file_tools;
use crate::agent::hooks::{HookRunner, TurnContext};
use crate::agent::parse::parse_failing_runs;
use crate::agent::python_tool;
use crate::agent::runtime_context::{
    build_message_focus_lines, build_workspace_git_summary, load_workspace_agents_md,
    plan_runtime_context, RuntimeContextInput,
};
use crate::agent::tool_catalog;
use crate::app::AppEvent;
use crate::config::{ChatToolMode, Config};
use crate::engine::{
    compose_chat_system_prompt, format_session_context_message, load_chat_prompt_bundle_for_session,
};
use crate::error::{CoworkerError, Result};
use crate::llm::chat::{ChatAgentStep, LlmToolCall, ResolvedToolCall};
use crate::llm::{ChatAgentAction, ChatStepOptions, LlmClient, LlmTurnMessage};
use crate::mcp::McpPool;
use crate::store::{ChatMessage, ChatRole, Store};
use tokio::sync::Mutex;

pub use crate::agent::chat_progress::{
    format_skill_bootstrap_flow, format_tool_args_short, is_flow_activity_tool, ActivityFlowKind,
    ChatActivityFlow, ChatProgress,
};
pub(crate) use crate::agent::chat_progress::{
    activity_flow_kind_for_tool, emit_activity_flow, emit_activity_flow_clear, emit_progress,
    format_flow_tool_done, format_flow_tool_start,
};
pub use crate::agent::chat_resume::{
    resume_chat_after_approval, resume_chat_after_user_answer, ResumeChatAfterApproval,
    ResumeChatAfterUserAnswer,
};
pub(crate) use crate::agent::chat_resume::{
    apply_approval_resolution, apply_user_answer_resolution, emit_approval_tool_done,
    queue_ask_user_pause,
};
pub use crate::agent::chat_snapshot::{
    build_context_snapshot, context_display_role, ContextLine, ContextSkillBlock, ContextSnapshot,
};
pub(crate) use crate::agent::chat_snapshot::{emit_context_snapshot, native_tools_for_session};

use crate::agent::chat_mutating::{
    handle_mutating_tool_call, maybe_auto_approve_mutations, queue_review_fallback_approval,
    MutatingToolContext, MutatingToolOutcome,
};
use crate::agent::chat_readonly::{
    execute_readonly_tools_parallel, record_tool_outcome, ReadonlyToolContext, ReadonlyToolHarness,
    ReadonlyToolOutcome,
};
use crate::agent::chat_tool_args::{
    finalize_tool_args, is_mutating_tool, normalize_model_tool_args, tool_allows_repeat_fetch,
    tool_call_fingerprint,
};

fn append_assistant_to_llm_context(llm_messages: &mut Vec<LlmTurnMessage>, message: &str) {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return;
    }
    llm_messages.push(LlmTurnMessage::new("assistant", trimmed.to_string()));
}

#[derive(Debug, Clone)]
pub struct ToolCallSummary {
    pub tool_name: String,
    pub output: String,
}

impl ToolCallSummary {
    pub fn preview(&self, max: usize) -> String {
        if self.output.chars().count() <= max {
            return self.output.clone();
        }
        format!("{}…", self.output.chars().take(max).collect::<String>())
    }
}

#[derive(Debug, Clone)]
pub struct ChatTurnInput {
    pub session_id: Option<Uuid>,
    pub user_message: String,
    pub progress: Option<broadcast::Sender<AppEvent>>,
    pub cancel: Option<Arc<AtomicBool>>,
    /// Continue a paused turn after the user approves or denies a mutating tool.
    pub resume: Option<ResumeChatAfterApproval>,
    /// Continue a paused turn after the user answers an `ask_user` question.
    pub resume_user_answer: Option<ResumeChatAfterUserAnswer>,
    /// Regenerate: truncate the target assistant message and everything after it,
    /// then re-run the turn from the preceding user message.
    pub regenerate_from: Option<Uuid>,
}

pub fn is_chat_cancelled(err: &CoworkerError) -> bool {
    matches!(err, CoworkerError::Workflow(msg) if msg == "chat cancelled")
}

fn chat_cancelled_error() -> CoworkerError {
    CoworkerError::Workflow("chat cancelled".into())
}

fn chat_cancel_requested(cancel: &Option<Arc<AtomicBool>>) -> bool {
    cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
}

pub(crate) fn ensure_chat_not_cancelled(cancel: &Option<Arc<AtomicBool>>) -> Result<()> {
    if chat_cancel_requested(cancel) {
        Err(chat_cancelled_error())
    } else {
        Ok(())
    }
}

async fn wait_chat_cancel(cancel: Arc<AtomicBool>) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) async fn race_chat_cancel<T, F>(cancel: Option<Arc<AtomicBool>>, fut: F) -> Result<T>
where
    F: std::future::Future<Output = T>,
{
    match cancel {
        None => Ok(fut.await),
        Some(flag) => {
            tokio::select! {
                biased;
                _ = wait_chat_cancel(flag) => Err(chat_cancelled_error()),
                result = fut => Ok(result),
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatTurnResult {
    pub session_id: Uuid,
    pub assistant_message: String,
    pub tool_calls: Vec<ToolCallSummary>,
    /// Turn paused waiting for human approval on a mutating tool.
    pub awaiting_approval: bool,
    /// Turn paused waiting for the user to answer an `ask_user` question.
    pub awaiting_user_input: bool,
}

pub async fn run_chat_turn(
    config: &Config,
    store: Arc<dyn Store>,
    mcp: Arc<McpPool>,
    llm: Arc<LlmClient>,
    input: ChatTurnInput,
) -> Result<ChatTurnResult> {
    let ChatTurnInput {
        session_id,
        user_message,
        progress,
        cancel,
        resume,
        resume_user_answer,
        regenerate_from,
    } = input;
    let is_resume = resume.is_some() || resume_user_answer.is_some();
    let is_regenerate = regenerate_from.is_some();
    let user_message = user_message.as_str();
    if !config.chat.enabled {
        return Err(CoworkerError::Workflow(
            "chat mode disabled in config".into(),
        ));
    }

    let workspace = config.chat.workspace.clone();
    let mut session = match session_id {
        Some(id) => store
            .get_chat_session(&id)
            .await?
            .ok_or_else(|| CoworkerError::Workflow(format!("unknown chat session {id}")))?,
        None if is_resume => {
            return Err(CoworkerError::Workflow(
                "resume chat requires session_id".into(),
            ));
        }
        None => {
            let title = user_message.chars().take(48).collect::<String>();
            store.create_chat_session(Some(&title), None).await?
        }
    };
    let session_id = session.id;
    let (history, turn_user_id) = if is_regenerate {
        let all = store.list_chat_messages(&session.id, usize::MAX).await?;
        let target_id = regenerate_from
            .ok_or_else(|| CoworkerError::Workflow("regenerate_from missing".into()))?;
        let target = all
            .iter()
            .find(|m| m.id == target_id)
            .cloned()
            .ok_or_else(|| CoworkerError::Workflow(format!("unknown chat message {target_id}")))?;
        if target.role != ChatRole::Assistant {
            return Err(CoworkerError::Workflow(
                "regenerate target must be an assistant message".into(),
            ));
        }
        let cut = all
            .iter()
            .position(|m| m.id == target_id)
            .ok_or_else(|| CoworkerError::Workflow(format!("unknown chat message {target_id}")))?;
        store
            .truncate_chat_messages_from(&session.id, target_id)
            .await?;
        session.active_leaf_message_id = None;
        store.update_chat_session(&session).await?;
        let history: Vec<ChatMessage> = all.into_iter().take(cut).collect();
        let turn_user_id = history
            .iter()
            .rev()
            .find(|m| m.role == ChatRole::User)
            .map(|m| m.id)
            .ok_or_else(|| {
                CoworkerError::Workflow("cannot regenerate: no parent user message".into())
            })?;
        (history, turn_user_id)
    } else {
        let turn_user_id = if resume_user_answer.is_some() {
            // ask_user answers become the tool result only — do not append a User row.
            Uuid::nil()
        } else if !is_resume {
            append_message(
                store.as_ref(),
                &session.id,
                ChatRole::User,
                user_message,
                None,
                None,
                None,
            )
            .await?
        } else {
            Uuid::nil()
        };
        let history = store.list_chat_messages(&session.id, usize::MAX).await?;
        let turn_user_id = if turn_user_id != Uuid::nil() {
            turn_user_id
        } else {
            history
                .iter()
                .rev()
                .find(|m| m.role == ChatRole::User)
                .map(|m| m.id)
                .unwrap_or(Uuid::nil())
        };
        (history, turn_user_id)
    };
    let user_task = if resume_user_answer.is_some() || resume.is_some() {
        // Original user task (answer is not stored as a User message).
        history
            .iter()
            .rev()
            .find(|m| m.role == ChatRole::User)
            .map(|m| m.content.clone())
            .unwrap_or_default()
    } else if is_regenerate {
        history
            .iter()
            .find(|m| m.id == turn_user_id)
            .map(|m| m.content.clone())
            .unwrap_or_default()
    } else {
        user_message.to_string()
    };
    let user_task = user_task.as_str();
    let git_summary = build_workspace_git_summary(&workspace);
    let workspace_display = workspace.to_string_lossy().to_string();
    let skill_paths: Vec<_> = config
        .chat
        .skills
        .iter()
        .map(std::path::PathBuf::from)
        .collect();
    let tool_mode = config.chat.tool_mode;
    let lazy_skills = matches!(tool_mode, ChatToolMode::Auto | ChatToolMode::Lazy);
    let tools_doc = String::new();
    let (prompt_bundle, skill_registry) = load_chat_prompt_bundle_for_session(
        &config.chat.prompt,
        &skill_paths,
        tools_doc,
        String::new(),
        user_task,
        lazy_skills,
    )?;
    let loaded_skill_names: Vec<String> = prompt_bundle
        .skills
        .iter()
        .map(|s| s.name.clone())
        .collect();
    let focus_lines = build_message_focus_lines(store.as_ref(), user_task).await?;
    let prev_state =
        if session.runtime_state.revision > 0 || !session.runtime_state.workspace_path.is_empty() {
            Some(&session.runtime_state)
        } else {
            None
        };
    let recent_edits = session.runtime_state.recent_edits.clone();
    let project_agents = load_workspace_agents_md(&workspace);
    let runtime_plan = plan_runtime_context(RuntimeContextInput {
        workspace_path: &workspace_display,
        git_summary: &git_summary,
        recent_edits: &recent_edits,
        loaded_skills: loaded_skill_names,
        focus_lines,
        project_instructions: project_agents.as_deref(),
        prev_state,
    });
    session.runtime_state = runtime_plan.new_state.clone();
    store.update_chat_session(&session).await?;
    let runtime_panel = (runtime_plan.full_body.clone(), runtime_plan.revision);
    let tool_catalog = tool_catalog::ToolCatalog::new();
    let mut discovery_state =
        ChatDiscoveryState::with_bootstrap(user_task, skill_registry, &prompt_bundle.skills);
    ChatDiscoveryState::apply_github_pr_bootstrap(&mut discovery_state, user_task);
    discovery_state.rehydrate_from_tool_history(&history);
    for tool in crate::engine::SkillRegistry::collect_tool_refs(&prompt_bundle.skills) {
        discovery_state
            .warm_tool_from_registry(&tool, mcp.as_ref())
            .await;
    }
    let discovery = Arc::new(Mutex::new(discovery_state));
    if lazy_skills {
        let flow = format_skill_bootstrap_flow(&prompt_bundle.skills);
        if !flow.is_empty() {
            emit_activity_flow(&progress, ActivityFlowKind::Skill, flow);
        }
    }

    let token_budget = TokenBudget::from_config(config.llm.context_limit);
    let history_token_cap = history_token_budget(&token_budget, config.chat.history_tokens);

    let mut system_content = compose_chat_system_prompt(&prompt_bundle, tool_mode);
    trim_system_content(&mut system_content, token_budget.system_budget());

    let mut llm_messages = vec![LlmTurnMessage::new("system", system_content)];

    // Inject the Available skills catalog as a separate system message so it
    // isn't subject to trim_system_content's budget cuts. The catalog lists
    // every skill's name + description; the model uses it to pick skill_load
    // targets. Keeping it separate means a large skill set won't cause
    // mid-word truncation of the core system prompt. It is still bounded so
    // the combined system footprint stays inside `system_budget()`.
    let catalog = prompt_bundle.skill_catalog.trim();
    if !catalog.is_empty() {
        let catalog_cap = token_budget.system_budget() / 2;
        let capped = crate::agent::context::cap_skill_catalog(
            &format!("## Available skills\n\n{catalog}"),
            catalog_cap,
        );
        llm_messages.push(LlmTurnMessage::new("system", capped));
    }
    if !runtime_plan.skip_llm_injection {
        let session_context = format_session_context_message(&runtime_plan.llm_body);
        if !session_context.is_empty() {
            llm_messages.push(LlmTurnMessage::new("user", session_context));
        }
    }

    let summary_llm = if let Some(name) = &config.chat.compaction.summary_model {
        if let Some(cfg) = config.llm_profiles.get(name) {
            let online = crate::llm::ollama::probe(cfg).await;
            Some(Arc::new(crate::llm::LlmClient::new(cfg.clone(), online)))
        } else {
            None
        }
    } else {
        None
    };
    let history_llm: &crate::llm::LlmClient =
        summary_llm.as_deref().unwrap_or_else(|| llm.as_ref());

    let compaction = config.chat.compaction.to_strategy();
    // Pack history to the *per-turn* message budget (not the conservative 40%
    // history cap) so we don't pay for a costly LLM summarization when the
    // turn could simply hold the full history. The 40% cap remains the
    // packing floor when the user explicitly configured `history_tokens`, but
    // with no explicit override the roomier per-turn budget wins and the loop
    // trim below enforces the final limit.
    let pack_tools = native_tools_for_session(&discovery, tool_mode).await;
    let pack_budget = message_budget_for_tools(token_budget.input_budget(), &pack_tools);
    let pack_cap = if config.chat.history_tokens > 0 {
        history_token_cap
    } else {
        pack_budget
    };
    // Cancel-aware history packing: the summarizer can take tens of seconds, so
    // Esc must abort it. `race_chat_cancel` races the inner future (whose output
    // is itself a Result), so unwrap both layers here.
    let packed = match race_chat_cancel(
        cancel.clone(),
        pack_session_history_with_llm(
            &history,
            config.chat.history_messages as usize,
            pack_cap,
            history_llm,
            config.chat.compress_history,
            config.chat.history_summary_min_tokens,
            compaction,
        ),
    )
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Err(e),
        Err(e) => return Err(e),
    };
    llm_messages.extend(packed);
    ensure_current_user_task(&mut llm_messages, user_task);
    prune_stale_missing_arg_nudges(&mut llm_messages);

    let approved_resume_seed = resume.as_ref().and_then(|r| {
        r.approved
            .then(|| (r.tool_name.clone(), r.tool_args.clone()))
    });
    if let Some(resume) = resume {
        apply_approval_resolution(
            store.as_ref(),
            &session_id,
            &mut session,
            &mut llm_messages,
            &resume,
            &progress,
        )
        .await?;
    }
    if let Some(resume) = resume_user_answer {
        apply_user_answer_resolution(
            store.as_ref(),
            &session_id,
            &mut llm_messages,
            &resume,
            &progress,
        )
        .await?;
    }

    let max_turns = config.chat.max_turns;
    let max_tools = config.chat.max_tool_calls;
    let max_duration_secs = config.chat.max_duration_secs;
    let mut tool_calls: Vec<ToolCallSummary> = Vec::new();
    let mut tools_used = 0u32;
    // Duplicate guard is scoped to this user-message turn only. Do not rehydrate from
    // session history — PR/CI snapshots go stale after pushes and users re-fetch.
    // Exception: after human approval resume, seed the just-approved call so the model
    // cannot immediately re-queue the same mutating tool (infinite approval / harness loop).
    let mut tool_exec_records: HashMap<String, ToolExecRecord> = HashMap::new();
    if let Some((tool_name, tool_args)) = approved_resume_seed {
        tool_exec_records.insert(
            tool_call_fingerprint(&tool_name, &tool_args),
            ToolExecRecord {
                succeeded: true,
                fail_count: 0,
            },
        );
    }
    let mut duplicate_tool_nudges: HashMap<String, u32> = HashMap::new();
    let mut duplicate_ui_shown: HashSet<String> = HashSet::new();
    let mut duplicate_forced_reply_nudged = false;
    let mut harness_corrections = 0u32;
    let mut context_pressure_retries = 0u32;
    let turn_started = Instant::now();
    let mut llm_rounds = 0u32;
    let config_arc = Arc::new(config.clone());
    let hook_runner = HookRunner::builtin();
    let mut reasoning_originals = crate::agent::context::reasoning_originals_from_history(&history);

    emit_context_snapshot(
        &progress,
        &llm_messages,
        0,
        &token_budget,
        &discovery,
        tool_mode,
        Some((runtime_panel.0.as_str(), runtime_panel.1)),
        Some((store.as_ref(), session.id)),
        &reasoning_originals,
    )
    .await;

    loop {
        ensure_chat_not_cancelled(&cancel)?;
        if chat_duration_exceeded(max_duration_secs, turn_started) {
            break;
        }
        if chat_limit_reached(max_turns, llm_rounds) {
            break;
        }
        if harness_corrections > MAX_HARNESS_CORRECTIONS {
            break;
        }
        llm_rounds += 1;

        let native_tools = native_tools_for_session(&discovery, tool_mode).await;
        let message_budget = message_budget_for_tools(token_budget.input_budget(), &native_tools);
        let estimated_tokens = crate::agent::context::estimate_messages_tokens(&llm_messages)
            + estimate_tools_tokens(&native_tools);
        let mut turn_ctx = TurnContext {
            token_budget: token_budget.clone(),
            estimated_tokens,
            last_tool: None,
            compaction,
            pending_warm_tools: Vec::new(),
        };
        hook_runner.before_llm_turn(&mut turn_ctx)?;

        emit_progress(
            &progress,
            ChatProgress::TurnThinking {
                turn: llm_rounds,
                elapsed_secs: turn_started.elapsed().as_secs(),
            },
        );
        emit_activity_flow_clear(&progress);
        race_chat_cancel(
            cancel.clone(),
            trim_llm_messages_with_llm(
                &mut llm_messages,
                message_budget,
                history_llm,
                config.chat.compress_history,
                config.chat.history_summary_min_tokens,
                compaction,
                &cancel,
            ),
        )
        .await?;
        ensure_current_user_task(&mut llm_messages, user_task);
        emit_context_snapshot(
            &progress,
            &llm_messages,
            llm_rounds,
            &token_budget,
            &discovery,
            tool_mode,
            Some((runtime_panel.0.as_str(), runtime_panel.1)),
            Some((store.as_ref(), session.id)),
            &reasoning_originals,
        )
        .await;
        tracing::debug!(
            "chat context ~{} msg + ~{} tools tokens (budget {})",
            crate::agent::context::estimate_messages_tokens(&llm_messages),
            estimate_tools_tokens(&native_tools),
            token_budget.input_budget()
        );
        let stream_opts = ChatStepOptions {
            compress_reasoning: config.chat.compress_reasoning,
            cancel: cancel.clone(),
            reasoning_only_warn_secs: config.chat.reasoning_only_warn_secs,
            stream_wall_secs: config.chat.stream_wall_secs,
        };
        let outcome = match chat_llm_step_timeout(config.chat.llm_step_timeout_secs) {
            Some(timeout) => {
                match race_chat_cancel(cancel.clone(), async {
                    tokio::time::timeout(
                        timeout,
                        llm.chat_agent_step_with_progress(
                            &llm_messages,
                            &native_tools,
                            stream_opts.clone(),
                            |stream| {
                                if !stream.reasoning.is_empty() {
                                    emit_progress(
                                        &progress,
                                        ChatProgress::ReasoningPartial {
                                            text: stream.reasoning,
                                        },
                                    );
                                }
                                if let Some(label) = stream.tool_pending {
                                    emit_progress(&progress, ChatProgress::ToolPending { label });
                                }
                                if let Some(partial) = stream.reply_partial {
                                    emit_progress(
                                        &progress,
                                        ChatProgress::AssistantPartial { text: partial },
                                    );
                                }
                            },
                        ),
                    )
                    .await
                })
                .await
                {
                    Ok(Ok(Ok(outcome))) => Some(outcome),
                    Ok(Ok(Err(e))) => {
                        if try_compact_after_llm_pressure(
                            &e,
                            &mut context_pressure_retries,
                            &mut llm_messages,
                            &mut llm_rounds,
                            message_budget,
                            history_llm,
                            config.chat.history_summary_min_tokens,
                            compaction,
                            user_task,
                            &progress,
                            store.as_ref(),
                            &session.id,
                            &token_budget,
                            &discovery,
                            tool_mode,
                            Some((runtime_panel.0.as_str(), runtime_panel.1)),
                            &reasoning_originals,
                            cancel.clone(),
                        )
                        .await?
                        {
                            continue;
                        }
                        return Err(e);
                    }
                    Ok(Err(_)) => {
                        tracing::warn!(
                            "chat llm step timed out after {}s (round {llm_rounds})",
                            timeout.as_secs()
                        );
                        let nudge = "Your LLM turn timed out (too much internal reasoning). \
Call one tool via the native tool API, or reply with a short natural-language answer.";
                        if harness_retry_or_stop(
                            &mut harness_corrections,
                            &progress,
                            store.as_ref(),
                            &session.id,
                            nudge,
                            &mut llm_messages,
                        )
                        .await?
                        {
                            break;
                        }
                        None
                    }
                    Err(e) => return Err(e),
                }
            }
            None => {
                match race_chat_cancel(
                    cancel.clone(),
                    llm.chat_agent_step_with_progress(
                        &llm_messages,
                        &native_tools,
                        stream_opts,
                        |stream| {
                            if !stream.reasoning.is_empty() {
                                emit_progress(
                                    &progress,
                                    ChatProgress::ReasoningPartial {
                                        text: stream.reasoning,
                                    },
                                );
                            }
                            if let Some(label) = stream.tool_pending {
                                emit_progress(&progress, ChatProgress::ToolPending { label });
                            }
                            if let Some(partial) = stream.reply_partial {
                                emit_progress(
                                    &progress,
                                    ChatProgress::AssistantPartial { text: partial },
                                );
                            }
                        },
                    ),
                )
                .await
                {
                    Ok(Ok(outcome)) => Some(outcome),
                    Ok(Err(e)) => {
                        if try_compact_after_llm_pressure(
                            &e,
                            &mut context_pressure_retries,
                            &mut llm_messages,
                            &mut llm_rounds,
                            message_budget,
                            history_llm,
                            config.chat.history_summary_min_tokens,
                            compaction,
                            user_task,
                            &progress,
                            store.as_ref(),
                            &session.id,
                            &token_budget,
                            &discovery,
                            tool_mode,
                            Some((runtime_panel.0.as_str(), runtime_panel.1)),
                            &reasoning_originals,
                            cancel.clone(),
                        )
                        .await?
                        {
                            continue;
                        }
                        return Err(e);
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        let Some(outcome) = outcome else {
            continue;
        };
        // A successful LLM step clears overflow budget so a later oversize
        // request in the same turn can still compact+retry.
        context_pressure_retries = 0;
        if let Some(raw) = &outcome.reasoning_for_context {
            let will_compress = crate::llm::chat::should_compress_reasoning(
                config.chat.compress_reasoning,
                raw,
                config.chat.reasoning_compress_min_chars,
            );
            if will_compress {
                emit_progress(&progress, ChatProgress::ReasoningCompressing);
            }
            let summary_body = crate::llm::chat::materialize_reasoning_for_context(
                llm.as_ref(),
                raw,
                config.chat.compress_reasoning,
                config.chat.reasoning_compress_min_chars,
            )
            .await?;
            if !summary_body.trim().is_empty() {
                let content = format!("[agent reasoning summary]\n\n{summary_body}");
                llm_messages.push(LlmTurnMessage::new("user", content.clone()));
                // Keep a separate original only when the summarizer produced a
                // distinct summary. If summarizer output was discarded and we
                // fell back to verbatim text, summary == raw — show once in UI.
                let original = if will_compress && summary_body.trim() != raw.trim() {
                    Some(raw.as_str())
                } else {
                    None
                };
                persist_reasoning_summary(
                    store.as_ref(),
                    &session.id,
                    &progress,
                    &content,
                    original,
                )
                .await?;
                if let Some(orig) = original {
                    reasoning_originals.insert(content, orig.to_string());
                }
            }
            emit_context_snapshot(
                &progress,
                &llm_messages,
                llm_rounds,
                &token_budget,
                &discovery,
                tool_mode,
                Some((runtime_panel.0.as_str(), runtime_panel.1)),
                Some((store.as_ref(), session.id)),
                &reasoning_originals,
            )
            .await;
        }
        let step = outcome.step;
        tracing::debug!("chat llm round {llm_rounds}: {:?}", step.action);
        persist_interim_assistant_message(store.as_ref(), &session.id, &step).await?;

        match step.action {
            ChatAgentAction::Reply => {
                if crate::agent::context::is_tool_result_transcript(&step.message) {
                    let nudge = "Your reply must be a natural-language answer for the user, \
not a tool-result transcript. Synthesize from tool results already in context.";
                    if harness_retry_or_stop(
                        &mut harness_corrections,
                        &progress,
                        store.as_ref(),
                        &session.id,
                        nudge,
                        &mut llm_messages,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }
                if crate::agent::context::llm_context_awaits_tool_action(&llm_messages) {
                    let nudge = "Harness or a failed tool is still open — call the next step via \
native tool_calls. Do not end with assistant text alone.";
                    if harness_retry_or_stop(
                        &mut harness_corrections,
                        &progress,
                        store.as_ref(),
                        &session.id,
                        nudge,
                        &mut llm_messages,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }
                if step.message.trim().is_empty() {
                    let nudge = "Your reply was empty — write a natural-language answer for the \
user, or call tools if more work remains.";
                    if harness_retry_or_stop(
                        &mut harness_corrections,
                        &progress,
                        store.as_ref(),
                        &session.id,
                        nudge,
                        &mut llm_messages,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }
                let message = step.message.clone();
                let tools_for_judge: Vec<ToolUseSummary> = tool_calls
                    .iter()
                    .map(|tc| ToolUseSummary {
                        name: tc.tool_name.clone(),
                        output_preview: tc.preview(200),
                    })
                    .collect();
                let accept_reply = match judge_turn_completion(
                    llm.as_ref(),
                    user_task,
                    &llm_messages,
                    &tools_for_judge,
                    &message,
                )
                .await
                {
                    Ok(verdict) if verdict.complete => true,
                    Ok(verdict) => {
                        let nudge = completion_rejected_nudge(&verdict.reason);
                        if harness_retry_or_stop(
                            &mut harness_corrections,
                            &progress,
                            store.as_ref(),
                            &session.id,
                            &nudge,
                            &mut llm_messages,
                        )
                        .await?
                        {
                            break;
                        }
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            "completion judge transport error ({e}) — accepting reply (fail-open)"
                        );
                        true
                    }
                };
                if accept_reply {
                    append_message(
                        store.as_ref(),
                        &session.id,
                        ChatRole::Assistant,
                        &message,
                        None,
                        None,
                        None,
                    )
                    .await?;
                    append_assistant_to_llm_context(&mut llm_messages, &message);
                    emit_context_snapshot(
                        &progress,
                        &llm_messages,
                        llm_rounds,
                        &token_budget,
                        &discovery,
                        tool_mode,
                        Some((runtime_panel.0.as_str(), runtime_panel.1)),
                        Some((store.as_ref(), session.id)),
                        &reasoning_originals,
                    )
                    .await;
                    return Ok(ChatTurnResult {
                        session_id: session.id,
                        assistant_message: message,
                        tool_calls,
                        awaiting_approval: false,
                        awaiting_user_input: false,
                    });
                }
            }
            ChatAgentAction::Tool => {
                if chat_limit_reached(max_tools, tools_used) {
                    let nudge = "Tool budget exhausted — reply with your best answer \
from tool results already in context.";
                    if harness_retry_or_stop(
                        &mut harness_corrections,
                        &progress,
                        store.as_ref(),
                        &session.id,
                        nudge,
                        &mut llm_messages,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }

                if step.tool_calls.is_empty() {
                    let nudge = "Tool action missing tool_calls — call at least one tool via the native tool API.";
                    if harness_retry_or_stop(
                        &mut harness_corrections,
                        &progress,
                        store.as_ref(),
                        &session.id,
                        nudge,
                        &mut llm_messages,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }

                let prepared: Vec<PreparedToolCall> = step
                    .tool_calls
                    .iter()
                    .map(|c| prepare_tool_call(c, user_task))
                    .collect();

                if let Some(nudge) = validate_prepared_tool_calls(&prepared, &tool_catalog) {
                    if harness_retry_or_stop(
                        &mut harness_corrections,
                        &progress,
                        store.as_ref(),
                        &session.id,
                        &nudge,
                        &mut llm_messages,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }

                let bash_cmds: Vec<&str> = prepared
                    .iter()
                    .filter_map(|call| {
                        if call.name != "bash_run" {
                            return None;
                        }
                        call.args.get("command").and_then(|v| v.as_str())
                    })
                    .collect();
                if let Some(nudge) = {
                    let state = discovery.lock().await;
                    crate::engine::skill_routing::nudge_if_gh_bash_without_gh_cli_skill(
                        bash_cmds.iter().copied(),
                        &state.loaded_skills,
                    )
                } {
                    if harness_retry_or_stop(
                        &mut harness_corrections,
                        &progress,
                        store.as_ref(),
                        &session.id,
                        &nudge,
                        &mut llm_messages,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }
                if let Some(nudge) = {
                    let state = discovery.lock().await;
                    crate::engine::skill_routing::nudge_if_acli_bash_without_atlassian_cli_skill(
                        bash_cmds.iter().copied(),
                        &state.loaded_skills,
                    )
                } {
                    if harness_retry_or_stop(
                        &mut harness_corrections,
                        &progress,
                        store.as_ref(),
                        &session.id,
                        &nudge,
                        &mut llm_messages,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }
                if let Some(nudge) = {
                    let state = discovery.lock().await;
                    crate::engine::skill_routing::nudge_if_slack_bash_without_slack_cli_skill(
                        bash_cmds.iter().copied(),
                        &state.loaded_skills,
                    )
                } {
                    if harness_retry_or_stop(
                        &mut harness_corrections,
                        &progress,
                        store.as_ref(),
                        &session.id,
                        &nudge,
                        &mut llm_messages,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }

                let batch_size = prepared.len() as u32;
                if max_tools > 0 && tools_used.saturating_add(batch_size) > max_tools {
                    let nudge = "Tool budget exhausted — reply with your best answer \
from tool results already in context.";
                    if harness_retry_or_stop(
                        &mut harness_corrections,
                        &progress,
                        store.as_ref(),
                        &session.id,
                        nudge,
                        &mut llm_messages,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }

                if let Some(duplicate) = prepared.iter().find_map(|call| {
                    if tool_allows_repeat_fetch(&call.name) {
                        return None;
                    }
                    duplicate_tool_block_reason(tool_exec_records.get(&call.fingerprint))
                        .map(|block| (call.clone(), block))
                }) {
                    let (call, block) = duplicate;
                    let mut round = ToolRoundState {
                        harness_corrections: &mut harness_corrections,
                        progress: &progress,
                        store: store.as_ref(),
                        session_id: &session.id,
                        workspace: &workspace,
                        llm_messages: &mut llm_messages,
                        duplicate_tool_nudges: &mut duplicate_tool_nudges,
                        duplicate_ui_shown: &mut duplicate_ui_shown,
                        duplicate_forced_reply_nudged: &mut duplicate_forced_reply_nudged,
                        tool_calls: &mut tool_calls,
                        tool_exec_records: &mut tool_exec_records,
                        tool_catalog: &tool_catalog,
                        user_task,
                        discovery: discovery.clone(),
                    };
                    let auto_fulfill = block == DuplicateToolBlock::AlreadySucceeded
                        && (call.name == "skill_load"
                            || prepared.len() == 1
                            || crate::agent::review_gate::is_review_gated_tool(&call.name));
                    if auto_fulfill
                        && fulfill_duplicate_readonly_tool(&mut round, &step, &call, &prepared)
                            .await?
                    {
                        continue;
                    }
                    if maybe_block_duplicate_tool_call(&mut round, &call, block).await? {
                        break;
                    }
                    continue;
                }

                push_native_assistant_tool_calls(&mut llm_messages, &step);

                let (mut readonly, mut mutating, mut ask_user_calls): (Vec<_>, Vec<_>, Vec<_>) =
                    (Vec::new(), Vec::new(), Vec::new());
                for call in prepared {
                    if is_ask_user_tool(&call.name) {
                        ask_user_calls.push(call);
                    } else if is_mutating_tool(&call.name) || mcp.is_mcp_mutating(&call.name).await
                    {
                        mutating.push(call);
                    } else {
                        readonly.push(call);
                    }
                }

                if let Some(ask_call) = ask_user_calls.first().cloned() {
                    if ask_user_calls.len() > 1 || !readonly.is_empty() || !mutating.is_empty() {
                        tracing::warn!(
                            "ask_user must run alone; ignoring {} other tool_call(s) in the same round",
                            ask_user_calls.len().saturating_sub(1)
                                + readonly.len()
                                + mutating.len()
                        );
                    }
                    // Providers require every tool_calls[].id to get a tool result.
                    // Keep only ask_user on the assistant message we just pushed.
                    retain_only_tool_call_on_last_assistant(&mut llm_messages, &ask_call.id);
                    let ask_step = ChatAgentStep {
                        action: step.action,
                        message: step.message.clone(),
                        tool_calls: vec![ResolvedToolCall {
                            id: ask_call.id.clone(),
                            name: ask_call.name.clone(),
                            args: ask_call.args.clone(),
                        }],
                    };
                    tools_used += 1;
                    let pause = match ask_user_tool::parse_ask_user_args(&ask_call.args) {
                        Ok(request) => AskUserPause {
                            question_id: Uuid::new_v4(),
                            request,
                            tool_call_id: ask_call.id.clone(),
                            tool_args: ask_call.args.clone(),
                        },
                        Err(e) => {
                            let mut round = ToolRoundState {
                                harness_corrections: &mut harness_corrections,
                                progress: &progress,
                                store: store.as_ref(),
                                session_id: &session.id,
                                workspace: &workspace,
                                llm_messages: &mut llm_messages,
                                duplicate_tool_nudges: &mut duplicate_tool_nudges,
                                duplicate_ui_shown: &mut duplicate_ui_shown,
                                duplicate_forced_reply_nudged: &mut duplicate_forced_reply_nudged,
                                tool_calls: &mut tool_calls,
                                tool_exec_records: &mut tool_exec_records,
                                tool_catalog: &tool_catalog,
                                user_task,
                                discovery: discovery.clone(),
                            };
                            record_tool_outcome(
                                &mut round,
                                ReadonlyToolOutcome {
                                    call: ask_call,
                                    output: format!("tool error: {e}"),
                                    ok: false,
                                    llm_review_rejected: None,
                                    awaiting_user: None,
                                },
                                Some(&mcp),
                            )
                            .await?;
                            continue;
                        }
                    };
                    queue_ask_user_pause(
                        store.as_ref(),
                        &session_id,
                        &ask_step,
                        &progress,
                        &mut llm_messages,
                        &mut tool_calls,
                        &pause,
                        llm_rounds,
                        &token_budget,
                        discovery.clone(),
                        tool_mode,
                        runtime_panel.clone(),
                        &reasoning_originals,
                    )
                    .await?;
                    return Ok(ChatTurnResult {
                        session_id: session.id,
                        assistant_message: String::new(),
                        tool_calls,
                        awaiting_approval: false,
                        awaiting_user_input: true,
                    });
                }

                if !readonly.is_empty() {
                    tools_used += readonly.len() as u32;
                    let outcomes = execute_readonly_tools_parallel(
                        ReadonlyToolHarness {
                            store: store.clone(),
                            mcp: mcp.clone(),
                            discovery: discovery.clone(),
                            cancel: cancel.clone(),
                            progress: progress.clone(),
                        },
                        ReadonlyToolContext {
                            user_task,
                            bash: &config.chat.bash,
                            python: &config.chat.python,
                            workspace: &workspace,
                            session_id: &session_id,
                            llm: Arc::clone(&llm),
                            config: Arc::clone(&config_arc),
                            progress: progress.clone(),
                            cancel: cancel.clone(),
                        },
                        readonly,
                    )
                    .await?;
                    let mut turn_awaiting_approval = false;
                    let mut turn_awaiting_user = false;
                    let mut persisted_assistant_for_pause = false;
                    for outcome in outcomes {
                        if let Some(pause) = outcome.awaiting_user.clone() {
                            queue_ask_user_pause(
                                store.as_ref(),
                                &session_id,
                                &step,
                                &progress,
                                &mut llm_messages,
                                &mut tool_calls,
                                &pause,
                                llm_rounds,
                                &token_budget,
                                discovery.clone(),
                                tool_mode,
                                runtime_panel.clone(),
                                &reasoning_originals,
                            )
                            .await?;
                            turn_awaiting_user = true;
                            continue;
                        }
                        if let Some(review) = outcome.llm_review_rejected.clone() {
                            let PreparedToolCall { id, name, args, .. } = &outcome.call;
                            match handle_llm_review_rejection(
                                store.as_ref(),
                                &session_id,
                                &workspace,
                                config,
                                &store,
                                &mcp,
                                &progress,
                                &mut llm_messages,
                                &mut tool_calls,
                                &step,
                                &mut persisted_assistant_for_pause,
                                id,
                                name,
                                args,
                                &review,
                            )
                            .await?
                            {
                                LlmReviewRejectionOutcome::AutoApproved { detail } => {
                                    if file_tools::is_mutating_file_tool(name) {
                                        record_session_file_edit(&mut session, name, args, &detail);
                                        store_update_session_runtime(store.as_ref(), &session)
                                            .await?;
                                    }
                                    let mut round = ToolRoundState {
                                        harness_corrections: &mut harness_corrections,
                                        progress: &progress,
                                        store: store.as_ref(),
                                        session_id: &session.id,
                                        workspace: &workspace,
                                        llm_messages: &mut llm_messages,
                                        duplicate_tool_nudges: &mut duplicate_tool_nudges,
                                        duplicate_ui_shown: &mut duplicate_ui_shown,
                                        duplicate_forced_reply_nudged:
                                            &mut duplicate_forced_reply_nudged,
                                        tool_calls: &mut tool_calls,
                                        tool_exec_records: &mut tool_exec_records,
                                        tool_catalog: &tool_catalog,
                                        user_task,
                                        discovery: discovery.clone(),
                                    };
                                    record_tool_outcome(
                                        &mut round,
                                        ReadonlyToolOutcome {
                                            call: outcome.call,
                                            output: detail,
                                            ok: true,
                                            llm_review_rejected: None,
                                            awaiting_user: None,
                                        },
                                        Some(&mcp),
                                    )
                                    .await?;
                                }
                                LlmReviewRejectionOutcome::AwaitingApproval => {
                                    turn_awaiting_approval = true;
                                }
                            }
                            continue;
                        }
                        if outcome.ok && file_tools::is_mutating_file_tool(&outcome.call.name) {
                            record_session_file_edit(
                                &mut session,
                                &outcome.call.name,
                                &outcome.call.args,
                                &outcome.output,
                            );
                            store_update_session_runtime(store.as_ref(), &session).await?;
                        }
                        if outcome.ok {
                            hook_runner.after_tool_result(
                                &mut turn_ctx,
                                &outcome.call.name,
                                &outcome.output,
                            )?;
                        }
                        let mut round = ToolRoundState {
                            harness_corrections: &mut harness_corrections,
                            progress: &progress,
                            store: store.as_ref(),
                            session_id: &session.id,
                            workspace: &workspace,
                            llm_messages: &mut llm_messages,
                            duplicate_tool_nudges: &mut duplicate_tool_nudges,
                            duplicate_ui_shown: &mut duplicate_ui_shown,
                            duplicate_forced_reply_nudged: &mut duplicate_forced_reply_nudged,
                            tool_calls: &mut tool_calls,
                            tool_exec_records: &mut tool_exec_records,
                            tool_catalog: &tool_catalog,
                            user_task,
                            discovery: discovery.clone(),
                        };
                        record_tool_outcome(&mut round, outcome, Some(&mcp)).await?;
                    }
                    if turn_awaiting_user {
                        return Ok(ChatTurnResult {
                            session_id: session.id,
                            assistant_message: String::new(),
                            tool_calls,
                            awaiting_approval: false,
                            awaiting_user_input: true,
                        });
                    }
                    if turn_awaiting_approval {
                        return Ok(ChatTurnResult {
                            session_id: session.id,
                            assistant_message: String::new(),
                            tool_calls,
                            awaiting_approval: true,
                            awaiting_user_input: false,
                        });
                    }
                    if !turn_ctx.pending_warm_tools.is_empty() {
                        let mut state = discovery.lock().await;
                        for name in turn_ctx.pending_warm_tools.drain(..) {
                            state.warm_tool_from_registry(&name, mcp.as_ref()).await;
                        }
                    }
                    emit_context_snapshot(
                        &progress,
                        &llm_messages,
                        llm_rounds,
                        &token_budget,
                        &discovery,
                        tool_mode,
                        Some((runtime_panel.0.as_str(), runtime_panel.1)),
                        Some((store.as_ref(), session.id)),
                        &reasoning_originals,
                    )
                    .await;
                }

                if let Some(mut_call) = mutating.first().cloned() {
                    if mutating.len() > 1 {
                        tracing::warn!(
                            "model returned {} mutating tool_calls; only the first runs per round",
                            mutating.len()
                        );
                    }
                    tools_used += 1;
                    match handle_mutating_tool_call(
                        MutatingToolContext {
                            store: store.as_ref(),
                            session_id: &session_id,
                            session: &mut session,
                            workspace: &workspace,
                            step: &step,
                            config,
                            store_arc: &store,
                            mcp: &mcp,
                            progress: &progress,
                            llm_messages: &mut llm_messages,
                            tool_calls: &mut tool_calls,
                            llm_rounds,
                            token_budget: &token_budget,
                            discovery: discovery.clone(),
                            tool_mode,
                            runtime_panel: runtime_panel.clone(),
                            reasoning_originals: &reasoning_originals,
                        },
                        &mut_call,
                    )
                    .await?
                    {
                        MutatingToolOutcome::Continue => {}
                        MutatingToolOutcome::AwaitingApproval => {
                            return Ok(ChatTurnResult {
                                session_id: session.id,
                                assistant_message: String::new(),
                                tool_calls,
                                awaiting_approval: true,
                                awaiting_user_input: false,
                            });
                        }
                    }
                }
            }
        }
    }

    let stop = if harness_corrections > MAX_HARNESS_CORRECTIONS {
        ChatStopReason::HarnessCorrections {
            max: MAX_HARNESS_CORRECTIONS,
        }
    } else {
        chat_stop_reason(max_duration_secs, max_turns, turn_started)
    };
    let fallback = synthesize_turn_exhausted_reply(&tool_calls, user_task, stop);
    append_message(
        store.as_ref(),
        &session.id,
        ChatRole::Assistant,
        &fallback,
        None,
        None,
        None,
    )
    .await?;
    append_assistant_to_llm_context(&mut llm_messages, &fallback);
    emit_context_snapshot(
        &progress,
        &llm_messages,
        llm_rounds,
        &token_budget,
        &discovery,
        tool_mode,
        Some((runtime_panel.0.as_str(), runtime_panel.1)),
        Some((store.as_ref(), session.id)),
        &reasoning_originals,
    )
    .await;
    Ok(ChatTurnResult {
        session_id: session.id,
        assistant_message: fallback,
        tool_calls,
        awaiting_approval: false,
        awaiting_user_input: false,
    })
}

pub(crate) async fn append_message(
    store: &dyn Store,
    session_id: &Uuid,
    role: ChatRole,
    content: &str,
    tool_name: Option<&str>,
    tool_calls_json: Option<String>,
    reasoning_original: Option<&str>,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    store
        .append_chat_message(&ChatMessage {
            id,
            session_id: *session_id,
            role,
            content: content.to_string(),
            ts: Utc::now(),
            tool_name: tool_name.map(str::to_string),
            tool_calls_json,
            tool_call_id: None,
            reasoning_original: reasoning_original.map(str::to_string),
            parent_message_id: None,
            branch_index: None,
        })
        .await?;
    Ok(id)
}

/// Persist a native tool result with its `tool_call_id` so history reload keeps
/// OpenAI-compatible tool_calls pairing.
pub(crate) async fn append_tool_result_message(
    store: &dyn Store,
    session_id: &Uuid,
    content: &str,
    tool_name: &str,
    tool_args_json: String,
    tool_call_id: Option<&str>,
) -> Result<()> {
    let id = Uuid::new_v4();
    store
        .append_chat_message(&ChatMessage {
            id,
            session_id: *session_id,
            role: ChatRole::Tool,
            content: content.to_string(),
            ts: Utc::now(),
            tool_name: Some(tool_name.to_string()),
            tool_calls_json: Some(tool_args_json),
            tool_call_id: tool_call_id.map(str::to_string),
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        })
        .await?;
    Ok(())
}

/// Persist an assistant reply that contains native tool calls.
pub(crate) async fn persist_native_assistant_tool_call_step(
    store: &dyn Store,
    session_id: &Uuid,
    step: &ChatAgentStep,
) -> Result<Uuid> {
    let calls: Vec<LlmToolCall> = step
        .tool_calls
        .iter()
        .map(|call| LlmToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.args.clone(),
        })
        .collect();
    let tool_calls_json = serde_json::to_string(&calls)?;
    let id = Uuid::new_v4();
    store
        .append_chat_message(&ChatMessage {
            id,
            session_id: *session_id,
            role: ChatRole::Assistant,
            content: step.message.clone(),
            ts: Utc::now(),
            tool_name: None,
            tool_calls_json: Some(tool_calls_json),
            tool_call_id: None,
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        })
        .await?;
    Ok(id)
}

fn chat_limit_reached(max: u32, used: u32) -> bool {
    max > 0 && used >= max
}

fn chat_duration_exceeded(max_secs: u64, started: Instant) -> bool {
    max_secs > 0 && started.elapsed().as_secs() >= max_secs
}

const MAX_CONTEXT_PRESSURE_RETRIES: u32 = 3;

/// After context overflow or empty tools-turn: force-compact history and ask the
/// caller to retry the LLM step instead of aborting the turn.
///
/// Returns `Ok(true)` when messages were compacted and the turn loop should
/// `continue`. Returns `Ok(false)` when the error is not recoverable this way
/// (or retries are exhausted) so the caller can propagate the original error.
#[allow(clippy::too_many_arguments)]
async fn try_compact_after_llm_pressure(
    err: &CoworkerError,
    pressure_retries: &mut u32,
    llm_messages: &mut Vec<LlmTurnMessage>,
    llm_rounds: &mut u32,
    message_budget: u32,
    history_llm: &LlmClient,
    history_summary_min_tokens: u32,
    compaction: crate::agent::context::CompactionStrategy,
    user_task: &str,
    progress: &Option<broadcast::Sender<AppEvent>>,
    store: &dyn Store,
    session_id: &Uuid,
    token_budget: &TokenBudget,
    discovery: &Arc<Mutex<ChatDiscoveryState>>,
    tool_mode: ChatToolMode,
    runtime_panel: Option<(&str, u64)>,
    reasoning_originals: &HashMap<String, String>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<bool> {
    if !crate::llm::should_compact_and_retry_llm_error(err) {
        return Ok(false);
    }
    if *pressure_retries >= MAX_CONTEXT_PRESSURE_RETRIES {
        tracing::warn!(
            "LLM context pressure persisted after {MAX_CONTEXT_PRESSURE_RETRIES} compact retries; aborting turn"
        );
        return Ok(false);
    }
    *pressure_retries += 1;
    let attempt = *pressure_retries;
    let before = crate::agent::context::estimate_messages_tokens(llm_messages);
    let target = crate::llm::context_overflow_compact_target(before, attempt, err)
        .min(message_budget.saturating_mul(85).saturating_div(100));

    let kind = if crate::llm::is_context_overflow_llm_error(err) {
        "Prompt exceeded model context"
    } else {
        "Model returned empty content (context likely too large)"
    };
    tracing::warn!(
        "{kind} ({err}); compacting messages ~{before} → ≤{target} tokens (retry {attempt}/{MAX_CONTEXT_PRESSURE_RETRIES})"
    );
    emit_progress(
        progress,
        ChatProgress::HarnessNudge {
            retry: attempt,
            preview: format!(
                "{kind} — compacting history and retrying ({attempt}/{MAX_CONTEXT_PRESSURE_RETRIES})"
            ),
        },
    );

    race_chat_cancel(
        cancel.clone(),
        trim_llm_messages_with_llm(
            llm_messages,
            target,
            history_llm,
            // Always allow LLM summarizer on pressure recovery — the cheap local
            // trim alone often cannot reclaim enough tokens when the estimator
            // undercounted.
            true,
            history_summary_min_tokens,
            compaction,
            &cancel,
        ),
    )
    .await?;
    ensure_current_user_task(llm_messages, user_task);
    // Do not charge this failed pressure attempt against the turn budget.
    *llm_rounds = llm_rounds.saturating_sub(1);

    let after = crate::agent::context::estimate_messages_tokens(llm_messages);
    tracing::info!("context pressure compact: ~{before} → ~{after} message tokens");
    emit_context_snapshot(
        progress,
        llm_messages,
        *llm_rounds,
        token_budget,
        discovery,
        tool_mode,
        runtime_panel,
        Some((store, *session_id)),
        reasoning_originals,
    )
    .await;
    Ok(true)
}

fn chat_llm_step_timeout(max_secs: u64) -> Option<Duration> {
    if max_secs == 0 {
        None
    } else {
        Some(Duration::from_secs(max_secs))
    }
}

#[derive(Debug, Clone, Copy)]
enum ChatStopReason {
    Duration { secs: u64 },
    LlmSteps { max: u32 },
    HarnessCorrections { max: u32 },
}

fn chat_stop_reason(max_duration_secs: u64, max_turns: u32, started: Instant) -> ChatStopReason {
    if chat_duration_exceeded(max_duration_secs, started) {
        ChatStopReason::Duration {
            secs: max_duration_secs,
        }
    } else {
        ChatStopReason::LlmSteps { max: max_turns }
    }
}

fn synthesize_turn_exhausted_reply(
    tool_calls: &[ToolCallSummary],
    user_message: &str,
    reason: ChatStopReason,
) -> String {
    let header = match reason {
        ChatStopReason::Duration { secs } => {
            format!("Reached the {secs}s time limit while working on: \"{user_message}\"")
        }
        ChatStopReason::LlmSteps { max } => {
            format!("Reached the {max} LLM step limit while working on: \"{user_message}\"")
        }
        ChatStopReason::HarnessCorrections { max } => format!(
            "Stopped after {max} harness corrections — the model could not produce a valid tool call for: \"{user_message}\""
        ),
    };
    if tool_calls.is_empty() {
        return format!(
            "{header}. Try a narrower question or raise chat.max_duration_secs / chat.max_turns in config."
        );
    }
    let mut parts = vec![format!(
        "{header}. If you have partial results, summarize them for the user."
    )];
    for tc in tool_calls {
        parts.push(String::new());
        parts.push(format!("**{}**", tc.tool_name));
        parts.push(tc.preview(800));
    }
    parts.join("\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ToolExecRecord {
    pub(crate) succeeded: bool,
    pub(crate) fail_count: u32,
}

/// MCP may return tool errors as plain text; treat them as failures for dedup / retry.
///
/// Only inspects the header / first line. Large payloads such as `pr_get_diff` often
/// contain error-like substrings inside added lines in the unified diff.
pub(crate) fn tool_output_indicates_failure(tool_name: &str, output: &str) -> bool {
    if tool_name == "pr_get_diff"
        && crate::agent::context::pr_get_diff_raw_output_is_success(output)
    {
        return false;
    }
    if tool_name == bash_tool::BASH_RUN_TOOL && bash_tool::output_indicates_failure(output) {
        return true;
    }
    if tool_name == python_tool::PYTHON_RUN_TOOL && python_tool::output_indicates_failure(output) {
        return true;
    }
    crate::agent::context::tool_body_header_indicates_failure(output)
}

#[cfg(test)]
fn rehydrate_tool_output_succeeded(tool_name: &str, content: &str) -> bool {
    if content.contains("Approval denied") || content.starts_with("tool_error(") {
        return false;
    }
    let ok_header = content.starts_with("tool_result(")
        || content.contains("Approved:")
        || content.contains("Auto-approved");
    if !ok_header {
        return false;
    }
    if (tool_name == python_tool::PYTHON_RUN_TOOL || tool_name == bash_tool::BASH_RUN_TOOL)
        && content.contains("review: APPROVE")
        && (content.contains("exit: 0") || content.contains("Approved:"))
    {
        return true;
    }
    !tool_output_indicates_failure(tool_name, content)
}

#[cfg(test)]
fn rehydrate_tool_exec_records_from_messages(
    messages: &[ChatMessage],
) -> HashMap<String, ToolExecRecord> {
    let mut records = HashMap::new();
    for msg in messages {
        if msg.role != ChatRole::Tool {
            continue;
        }
        let tool_name = match msg.tool_name.as_deref() {
            Some(name) => name,
            None => continue,
        };
        let args_json = match msg.tool_calls_json.as_deref() {
            Some(json) => json,
            None => continue,
        };
        let args: Value = match serde_json::from_str(args_json) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let fingerprint = tool_call_fingerprint(tool_name, &args);
        if msg.content.contains("Approval denied") || msg.content.starts_with("tool_error(") {
            let entry = records.entry(fingerprint).or_insert(ToolExecRecord {
                succeeded: false,
                fail_count: 0,
            });
            entry.fail_count = entry.fail_count.saturating_add(1);
            continue;
        }
        if rehydrate_tool_output_succeeded(tool_name, &msg.content) {
            records.insert(
                fingerprint,
                ToolExecRecord {
                    succeeded: true,
                    fail_count: 0,
                },
            );
        } else if msg.content.starts_with("tool_result(")
            || msg.content.contains("tool_approval_pending(")
        {
            let entry = records.entry(fingerprint).or_insert(ToolExecRecord {
                succeeded: false,
                fail_count: 0,
            });
            entry.fail_count = entry.fail_count.saturating_add(1);
        }
    }
    records
}

pub(crate) fn ci_analyze_lacks_runs(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    if lower.contains("no failing") {
        return true;
    }
    if parse_failing_runs(output).is_empty()
        && (lower.contains("pending") || lower.contains("0 failing run"))
    {
        return true;
    }
    false
}

async fn persist_reasoning_summary(
    store: &dyn Store,
    session_id: &Uuid,
    progress: &Option<broadcast::Sender<AppEvent>>,
    content: &str,
    original: Option<&str>,
) -> Result<()> {
    append_message(
        store,
        session_id,
        ChatRole::Reasoning,
        content,
        None,
        None,
        original,
    )
    .await?;
    let body = crate::agent::context::strip_reasoning_summary_marker(content);
    let preview = body
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(body);
    emit_progress(
        progress,
        ChatProgress::ReasoningSummary {
            preview: crate::agent::context::truncate_chars(preview, 120),
            body: body.to_string(),
            original: original.map(str::to_string),
        },
    );
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) args: Value,
    pub(crate) fingerprint: String,
}

pub(crate) struct ToolRoundState<'a> {
    pub(crate) harness_corrections: &'a mut u32,
    pub(crate) progress: &'a Option<broadcast::Sender<AppEvent>>,
    pub(crate) store: &'a dyn Store,
    pub(crate) session_id: &'a Uuid,
    pub(crate) workspace: &'a Path,
    pub(crate) llm_messages: &'a mut Vec<LlmTurnMessage>,
    pub(crate) duplicate_tool_nudges: &'a mut HashMap<String, u32>,
    pub(crate) duplicate_ui_shown: &'a mut HashSet<String>,
    pub(crate) duplicate_forced_reply_nudged: &'a mut bool,
    pub(crate) tool_calls: &'a mut Vec<ToolCallSummary>,
    pub(crate) tool_exec_records: &'a mut HashMap<String, ToolExecRecord>,
    pub(crate) tool_catalog: &'a crate::agent::tool_catalog::ToolCatalog,
    pub(crate) user_task: &'a str,
    pub(crate) discovery: Arc<Mutex<ChatDiscoveryState>>,
}

fn prepare_tool_call(call: &ResolvedToolCall, user_task: &str) -> PreparedToolCall {
    let mut args = call.args.clone();
    normalize_model_tool_args(&call.name, &mut args);
    finalize_tool_args(&call.name, &mut args, user_task);
    let fingerprint = tool_call_fingerprint(&call.name, &args);
    PreparedToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        args,
        fingerprint,
    }
}

fn validate_prepared_tool_calls(
    calls: &[PreparedToolCall],
    tool_catalog: &crate::agent::tool_catalog::ToolCatalog,
) -> Option<String> {
    for call in calls {
        if !crate::llm::chat::is_plausible_tool_name(&call.name) {
            return Some(tool_catalog.format_invalid_tool_nudge(&call.name));
        }
        if !tool_catalog.is_known_chat_tool(&call.name) {
            return Some(tool_catalog.format_unknown_tool_nudge(&call.name));
        }
    }
    None
}

pub(crate) fn push_native_assistant_tool_calls(
    messages: &mut Vec<LlmTurnMessage>,
    step: &ChatAgentStep,
) {
    let calls: Vec<LlmToolCall> = step
        .tool_calls
        .iter()
        .map(|call| LlmToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.args.clone(),
        })
        .collect();
    messages.push(LlmTurnMessage::assistant_tool_call(
        step.message.clone(),
        calls,
    ));
}

/// Drop sibling tool_calls from the last assistant message, keeping only `keep_id`.
/// Used when `ask_user` must run alone but the model batched other tools.
pub(crate) fn retain_only_tool_call_on_last_assistant(
    messages: &mut [LlmTurnMessage],
    keep_id: &str,
) {
    let Some(last) = messages.last_mut() else {
        return;
    };
    if last.role != "assistant" {
        return;
    }
    if let Some(calls) = &mut last.tool_calls {
        calls.retain(|c| c.id == keep_id);
    }
}

pub(crate) fn record_session_file_edit(
    session: &mut crate::store::ChatSession,
    tool_name: &str,
    tool_args: &Value,
    detail: &str,
) {
    let path = tool_args
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("?");
    let summary = if detail.contains(path) {
        detail.to_string()
    } else {
        file_tools::format_edit_summary(
            std::path::Path::new(&session.runtime_state.workspace_path),
            path,
            tool_name,
            detail,
        )
    };
    session.runtime_state.recent_edits.push(summary);
    const MAX_EDITS: usize = 8;
    if session.runtime_state.recent_edits.len() > MAX_EDITS {
        let drain = session.runtime_state.recent_edits.len() - MAX_EDITS;
        session.runtime_state.recent_edits.drain(0..drain);
    }
}

pub(crate) async fn store_update_session_runtime(
    store: &dyn Store,
    session: &crate::store::ChatSession,
) -> Result<()> {
    store.update_chat_session(session).await
}

#[allow(clippy::too_many_arguments)]
async fn handle_llm_review_rejection(
    store: &dyn Store,
    session_id: &Uuid,
    workspace: &std::path::Path,
    config: &Config,
    store_arc: &Arc<dyn Store>,
    mcp: &Arc<McpPool>,
    progress: &Option<broadcast::Sender<AppEvent>>,
    llm_messages: &mut Vec<LlmTurnMessage>,
    tool_calls: &mut Vec<ToolCallSummary>,
    step: &ChatAgentStep,
    persisted_assistant: &mut bool,
    call_id: &str,
    tool_name: &str,
    tool_args: &Value,
    review: &crate::agent::bash_tool::BashCommandReview,
) -> Result<LlmReviewRejectionOutcome> {
    if !crate::agent::review_gate::is_review_gated_tool(tool_name) {
        return Err(CoworkerError::Workflow(format!(
            "LLM review rejected unknown tool: {tool_name}"
        )));
    }
    let queued =
        queue_review_fallback_approval(store, workspace, tool_name, tool_args, review).await?;
    if let Some(detail) =
        maybe_auto_approve_mutations(config, store_arc, mcp, tool_name, &queued).await?
    {
        emit_progress(
            progress,
            ChatProgress::ApprovalResolved {
                approval_id: queued.id,
                tool_name: queued.tool_name.clone(),
                approved: true,
                detail: detail.clone(),
            },
        );
        emit_approval_tool_done(progress, tool_name, tool_args, true, &detail);
        tool_calls.push(ToolCallSummary {
            tool_name: format!("approval:{}", queued.tool_name),
            output: detail.clone(),
        });
        let body = format_tool_context_message(
            tool_name,
            tool_args,
            true,
            &format!("Auto-approved after LLM reject: {detail}"),
        );
        llm_messages.push(LlmTurnMessage::tool_result_with_id(
            Some(call_id.to_string()),
            tool_name,
            body.clone(),
        ));
        append_tool_result_message(
            store,
            session_id,
            &body,
            tool_name,
            tool_args.to_string(),
            Some(call_id),
        )
        .await?;
        push_harness_nudge(
            llm_messages,
            format!(
                "Tool `{tool_name}` auto-approved and completed. \
                 Do not repeat the same call — continue or reply to the user."
            ),
        );
        return Ok(LlmReviewRejectionOutcome::AutoApproved { detail });
    }
    if !*persisted_assistant {
        persist_native_assistant_tool_call_step(store, session_id, step).await?;
        *persisted_assistant = true;
    }
    emit_progress(
        progress,
        ChatProgress::ApprovalQueued {
            approval_id: queued.id,
            session_id: *session_id,
            tool_name: queued.tool_name.clone(),
            tool_args_json: queued.tool_args_json.clone(),
            description: queued.description.clone(),
            tool_call_id: call_id.to_string(),
        },
    );
    tool_calls.push(ToolCallSummary {
        tool_name: format!("approval:{}", queued.tool_name),
        output: queued.summary.clone(),
    });
    let reject_detail = llm_review_reject_detail(tool_name, tool_args, review);
    let pending_body = format!(
        "LLM safety review rejected this action; awaiting human approval. {}\n\n{reject_detail}",
        queued.summary
    );
    let body = format_tool_approval_pending_message(tool_name, tool_args, queued.id, &pending_body);
    append_tool_result_message(
        store,
        session_id,
        &body,
        tool_name,
        tool_args.to_string(),
        Some(call_id),
    )
    .await?;
    llm_messages.push(LlmTurnMessage::tool_result_with_id(
        Some(call_id.to_string()),
        tool_name,
        body,
    ));
    Ok(LlmReviewRejectionOutcome::AwaitingApproval)
}

fn llm_review_reject_detail(
    tool_name: &str,
    tool_args: &Value,
    review: &crate::agent::bash_tool::BashCommandReview,
) -> String {
    use crate::agent::bash_tool::BASH_RUN_TOOL;
    use crate::agent::file_tools::{EDIT_FILE, WRITE_FILE};
    use crate::agent::harness_errors::{
        bash_safety_reject_envelope, file_edit_safety_reject_envelope,
        python_safety_reject_envelope,
    };
    use crate::agent::python_tool::PYTHON_RUN_TOOL;

    match tool_name {
        BASH_RUN_TOOL => {
            let command = tool_args
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            bash_safety_reject_envelope(command, review).format_harness_nudge()
        }
        PYTHON_RUN_TOOL => {
            let code = tool_args
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            python_safety_reject_envelope(code, review).format_harness_nudge()
        }
        EDIT_FILE | WRITE_FILE => {
            file_edit_safety_reject_envelope(tool_name, tool_args, review).format_harness_nudge()
        }
        _ => format!("verdict={}, reason={}", review.verdict, review.reason_code),
    }
}

enum LlmReviewRejectionOutcome {
    AutoApproved { detail: String },
    AwaitingApproval,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::chat_resume::ensure_assistant_tool_call_carrier;
    use crate::agent::chat_tool_args::normalize_pr_tool_args;
    use crate::agent::context::repair_native_tool_call_pairs;
    use serde_json::json;

    #[test]
    fn cap_long_tool_output() {
        use crate::agent::context::cap_tool_result;
        let long = "x".repeat(7000);
        let capped = cap_tool_result("store_list_pending_approvals", &long);
        assert!(capped.len() < 7000);
        assert!(capped.contains("truncated"));
    }

    #[test]
    fn tool_summary_preview_truncates() {
        let long = "x".repeat(200);
        let tc = ToolCallSummary {
            tool_name: "read_file".into(),
            output: long,
        };
        assert_eq!(tc.preview(120).chars().count(), 121); // 120 + ellipsis
        assert!(tc.preview(120).ends_with('…'));
    }

    #[test]
    fn mutating_tools_list() {
        assert!(!is_mutating_tool("write_file"));
        assert!(!is_mutating_tool("edit_file"));
        assert!(!is_mutating_tool("read_file"));
        assert!(!is_mutating_tool("bash_run"));
    }

    #[test]
    fn tool_failure_nudge_uses_schema_when_args_incomplete() {
        let catalog = tool_catalog::ToolCatalog::new();
        let args = json!({});
        let msg = catalog.format_tool_failure_nudge("read_file", &args, "failed to read file");
        assert!(msg.contains("path"));
        assert!(msg.contains("[Harness]"));
    }

    #[test]
    fn tool_call_normalization_preserves_nested_args() {
        let mut args = json!({
            "name": "read_file",
            "args": { "path": "src/lib.rs" }
        });
        normalize_model_tool_args("tool_call", &mut args);
        assert_eq!(args["name"], json!("read_file"));
        assert_eq!(args["args"]["path"], json!("src/lib.rs"));
    }

    #[test]
    fn tool_call_normalization_moves_loose_target_args_under_args() {
        let mut args = json!({
            "name": "read_file",
            "path": "src/lib.rs"
        });
        normalize_model_tool_args("tool_call", &mut args);
        assert!(args.get("path").is_none());
        assert_eq!(args["args"]["path"], json!("src/lib.rs"));
    }

    #[test]
    fn write_file_normalizes_new_string_to_content() {
        let mut args = json!({
            "path": "tmp/app.py",
            "new_string": "print('hi')\n"
        });
        normalize_model_tool_args("write_file", &mut args);
        assert_eq!(args["content"], json!("print('hi')\n"));
    }

    #[test]
    fn format_tool_args_short_includes_fields() {
        let args = json!({
            "repo": "acme/widget",
            "pr": 42,
            "extra": "x"
        });
        let short = format_tool_args_short(&args);
        assert!(short.contains("repo=acme/widget"));
        assert!(short.contains("pr=42"));
        assert!(short.contains("extra=x"));
    }

    #[test]
    fn chat_limit_zero_means_unlimited() {
        assert!(!chat_limit_reached(0, 100));
        assert!(chat_limit_reached(8, 8));
        assert!(!chat_limit_reached(8, 7));
    }

    #[test]
    fn turn_exhausted_reply_includes_tool_summaries() {
        let msg = synthesize_turn_exhausted_reply(
            &[ToolCallSummary {
                tool_name: "ci_analyze_pr_failures".into(),
                output: "2 failing runs".into(),
            }],
            "why CI fails",
            ChatStopReason::Duration { secs: 900 },
        );
        assert!(msg.contains("900s"));
        assert!(msg.contains("ci_analyze_pr_failures"));
    }

    #[test]
    fn build_context_snapshot_includes_tool_call_body() {
        use crate::llm::chat::LlmToolCall;
        let budget = TokenBudget::from_config(64_000);
        let msgs = vec![
            LlmTurnMessage::new("user", "check PR"),
            LlmTurnMessage::assistant_tool_call(
                "",
                vec![LlmToolCall {
                    id: "call_1".into(),
                    name: "ci_get_failed_logs".into(),
                    arguments: json!({"repo": "acme/widget", "run_id": 99}),
                }],
            ),
        ];
        let snap = build_context_snapshot(
            &msgs,
            1,
            &budget,
            &[],
            &[],
            None,
            crate::agent::context::ContextPanelSources::default(),
        );
        let assistant = snap.messages.last().expect("assistant line");
        assert_eq!(assistant.display_role, "assistant");
        assert!(assistant.content.contains("tool_call: ci_get_failed_logs"));
        assert!(assistant.tokens > 0);
    }

    #[test]
    fn build_context_snapshot_includes_final_assistant_reply() {
        use crate::llm::LlmTurnMessage;
        let budget = TokenBudget::from_config(64_000);
        let msgs = vec![
            LlmTurnMessage::new("user", "What failed in CI?"),
            LlmTurnMessage::new("assistant", "Run 123 failed due to a DB auth error."),
        ];
        let snap = build_context_snapshot(
            &msgs,
            3,
            &budget,
            &[],
            &[],
            None,
            crate::agent::context::ContextPanelSources::default(),
        );
        let last = snap.messages.last().expect("assistant reply");
        assert_eq!(last.display_role, "assistant");
        assert!(last.content.contains("DB auth error"));
    }

    #[test]
    fn build_context_snapshot_counts_messages() {
        use crate::llm::LlmTurnMessage;
        let budget = TokenBudget::from_config(64_000);
        let msgs = vec![
            LlmTurnMessage::new("system", "You are helpful."),
            LlmTurnMessage::tool_result("pr_list_open", "#1 title"),
        ];
        let snap = build_context_snapshot(
            &msgs,
            2,
            &budget,
            &[],
            &[],
            None,
            crate::agent::context::ContextPanelSources::default(),
        );
        assert_eq!(snap.message_count, 2);
        assert_eq!(snap.messages.len(), 2);
        assert_eq!(snap.turn, 2);
        assert_eq!(snap.context_limit, 64_000);
        assert_eq!(
            snap.input_budget,
            TokenBudget::from_config(64_000).input_budget()
        );
        assert!(snap.message_tokens > 0);
        assert_eq!(snap.messages[0].display_role, "system");
        assert_eq!(snap.messages[1].display_role, "tool");
        assert!(snap.messages[1].content.contains("#1 title"));
        assert!(snap.messages[1].tokens > 0);
    }

    #[test]
    fn build_context_snapshot_includes_tools_tokens() {
        let budget = TokenBudget::from_config(64_000);
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "pr_get_overview",
                "description": "PR snapshot",
                "parameters": { "type": "object" }
            }
        })];
        let snap = build_context_snapshot(
            &[LlmTurnMessage::new("user", "hi")],
            1,
            &budget,
            &tools,
            &[],
            None,
            crate::agent::context::ContextPanelSources::default(),
        );
        assert!(snap.tools_tokens > 0);
        assert!(snap.tools_body.contains("pr_get_overview"));
        assert_eq!(snap.tool_names, vec!["pr_get_overview".to_string()]);
        assert!(snap.total_tokens() > snap.message_tokens);
    }

    #[test]
    fn build_context_snapshot_lists_loaded_skills() {
        use crate::engine::SkillSpec;
        let budget = TokenBudget::from_config(64_000);
        let skills = vec![SkillSpec {
            name: "ci-triage".into(),
            description: "Classify CI failures".into(),
            body: "## Rules\n- classify CI".into(),
            skill_refs: vec!["gh-cli".into()],
            tool_refs: vec!["pr_get_ci_snapshot".into()],
            always_load: true,
            ..Default::default()
        }];
        let system = "Agent body\n\n## Techniques\nhidden\n\n## Context\nrepos: x";
        let snap = build_context_snapshot(
            &[LlmTurnMessage::new("system", system)],
            1,
            &budget,
            &[],
            &skills,
            None,
            crate::agent::context::ContextPanelSources::default(),
        );
        assert_eq!(snap.skill_blocks.len(), 1);
        assert!(snap.skill_blocks[0].body.contains("classify CI"));
        // Frontmatter metadata is surfaced for the context-panel preview.
        assert_eq!(snap.skill_blocks[0].description, "Classify CI failures");
        assert!(snap.skill_blocks[0].always);
        assert_eq!(snap.skill_blocks[0].skills, vec!["gh-cli"]);
        assert_eq!(snap.skill_blocks[0].tools, vec!["pr_get_ci_snapshot"]);
        assert!(snap.messages[0].content.contains("Agent body"));
        assert!(!snap.messages[0].content.contains("Techniques"));
        assert!(snap.skills_tokens > 0);
    }

    #[test]
    fn build_context_snapshot_preserves_long_system_body() {
        use crate::llm::LlmTurnMessage;
        let budget = TokenBudget::from_config(64_000);
        let body = "x".repeat(20_000);
        let msgs = vec![LlmTurnMessage::new("system", body.clone())];
        let snap = build_context_snapshot(
            &msgs,
            1,
            &budget,
            &[],
            &[],
            None,
            crate::agent::context::ContextPanelSources::default(),
        );
        assert_eq!(snap.messages[0].content.len(), body.len());
        assert_eq!(snap.messages[0].content, body);
    }

    #[test]
    fn build_context_snapshot_includes_trim_metadata() {
        use crate::llm::LlmTurnMessage;
        let budget = TokenBudget::from_config(64_000);
        let msgs = vec![
            LlmTurnMessage::new("system", "sys"),
            LlmTurnMessage::new("user", "[earlier context summary]\n- user asked about CI"),
            LlmTurnMessage::new("user", "latest question"),
        ];
        let snap = build_context_snapshot(
            &msgs,
            2,
            &budget,
            &[],
            &[],
            None,
            crate::agent::context::ContextPanelSources::default(),
        );
        assert_eq!(snap.context_trimmed_turns, 0);
        assert_eq!(
            snap.context_summary_note.as_deref(),
            Some("earlier turns summarized")
        );
    }

    #[test]
    fn build_context_snapshot_panel_shows_full_runtime_not_llm_delta() {
        use crate::engine::format_session_context_message;
        use crate::llm::LlmTurnMessage;
        let budget = TokenBudget::from_config(64_000);
        let delta = "(runtime context revision 2)\n## Store updates\n+ Pending approvals: 2";
        let full = "## Configured repos\no/r\n\n## Local store snapshot\nPending approvals: 2";
        let msgs = vec![LlmTurnMessage::new(
            "user",
            format_session_context_message(delta),
        )];
        let snap = build_context_snapshot(
            &msgs,
            1,
            &budget,
            &[],
            &[],
            Some((full, 2)),
            crate::agent::context::ContextPanelSources::default(),
        );
        assert_eq!(snap.runtime_context_revision, Some(2));
        assert!(snap.messages[0].content.contains("Local store snapshot"));
        assert!(!snap.messages[0].content.contains("Store updates"));
    }

    #[test]
    fn build_context_snapshot_attaches_reasoning_original() {
        use crate::llm::LlmTurnMessage;
        let budget = TokenBudget::from_config(64_000);
        let content = "[agent reasoning summary]\n\n- bullet summary";
        let msgs = vec![LlmTurnMessage::new("user", content)];
        let mut originals = HashMap::new();
        originals.insert(content.to_string(), "full raw thinking trace".into());
        let snap = build_context_snapshot(
            &msgs,
            1,
            &budget,
            &[],
            &[],
            None,
            crate::agent::context::ContextPanelSources {
                reasoning_originals: Some(&originals),
                ..Default::default()
            },
        );
        assert_eq!(snap.messages[0].display_role, "reasoning");
        assert_eq!(snap.messages[0].content, "- bullet summary");
        assert_eq!(
            snap.messages[0].reasoning_original.as_deref(),
            Some("full raw thinking trace")
        );
    }

    #[test]
    fn context_display_role_labels_tool_and_harness() {
        assert_eq!(context_display_role("tool", "#1 title"), "tool");
        assert_eq!(
            context_display_role("user", "tool_result(pr_list_open):\n#1"),
            "tool"
        );
        assert_eq!(
            context_display_role("user", "Identical `pr_list_open` with the same args"),
            "harness"
        );
        assert_eq!(context_display_role("system", "You are helpful"), "system");
        assert_eq!(
            context_display_role("user", "[session context]\nrepos: x"),
            "context"
        );
        assert_eq!(
            context_display_role("user", "[current user task]\nfix CI"),
            "context"
        );
        assert_eq!(
            context_display_role(
                "user",
                "[session history summary — archival, not a new user request]\n- goal"
            ),
            "harness"
        );
        assert_eq!(context_display_role("user", "list open PRs"), "user");
    }

    #[test]
    fn flow_activity_tools_are_transient() {
        assert!(!is_flow_activity_tool("skill_load"));
        assert!(is_flow_activity_tool("tool_call"));
        assert!(!is_flow_activity_tool("pr_get_overview"));
    }

    #[test]
    fn format_skill_bootstrap_lists_warm_tools() {
        use crate::engine::SkillSpec;
        let text = format_skill_bootstrap_flow(&[SkillSpec {
            name: "ci-triage".into(),
            description: String::new(),
            body: String::new(),
            skill_refs: vec![],
            tool_refs: vec!["pr_get_ci_snapshot".into()],
            always_load: false,
            ..Default::default()
        }]);
        assert!(text.contains("ci-triage"));
        assert!(text.contains("pr_get_ci_snapshot"));
    }

    #[test]
    fn format_flow_tool_call_shows_inner_name() {
        let args = json!({
            "name": "pr_get_overview",
            "args": {"repo": "o/r", "pr_number": 1}
        });
        let text = format_flow_tool_start("tool_call", &args);
        assert!(text.contains("tool_call → pr_get_overview"));
    }

    #[test]
    fn chat_progress_display_lines() {
        let start = ChatProgress::ToolStart {
            name: "pr_get_overview".into(),
            args_short: "repo=acme/widget, pr=1".into(),
            tool_args_json: r#"{"repo":"acme/widget","pr":1}"#.into(),
            tool_call_id: "call_1".into(),
        };
        assert_eq!(
            start.display_line(),
            "  → pr_get_overview(repo=acme/widget, pr=1)"
        );
        let done = ChatProgress::ToolDone {
            name: "pr_get_overview".into(),
            args_short: "repo=acme/widget, pr=1".into(),
            ok: true,
            elapsed_ms: 820,
            output_preview: String::new(),
            tool_call_id: "call_1".into(),
        };
        assert_eq!(
            done.display_line(),
            "  ✓ pr_get_overview(repo=acme/widget, pr=1) (820ms)"
        );
        let dup = ChatProgress::DuplicateToolBlocked {
            tool_name: "pr_get_overview".into(),
            args_short: "repo=acme/widget, pr=19235".into(),
            attempt: 2,
        };
        assert_eq!(
            dup.display_line(),
            "  ⚠ duplicate pr_get_overview(repo=acme/widget, pr=19235) (attempt 2)"
        );
        assert_eq!(
            dup.status_text(),
            "chat: duplicate pr_get_overview (attempt 2)"
        );
        let reasoning = ChatProgress::ReasoningSummary {
            preview: "Checked CI on PR #42".into(),
            body: "Checked CI on PR #42".into(),
            original: None,
        };
        assert_eq!(
            reasoning.display_line(),
            "  … reasoning: Checked CI on PR #42"
        );
    }

    #[test]
    fn duplicate_tool_block_after_success_or_two_failures() {
        let ok = ToolExecRecord {
            succeeded: true,
            fail_count: 0,
        };
        assert_eq!(
            duplicate_tool_block_reason(Some(&ok)),
            Some(DuplicateToolBlock::AlreadySucceeded)
        );

        let one_fail = ToolExecRecord {
            succeeded: false,
            fail_count: 1,
        };
        assert_eq!(duplicate_tool_block_reason(Some(&one_fail)), None);

        let two_fail = ToolExecRecord {
            succeeded: false,
            fail_count: 2,
        };
        assert_eq!(
            duplicate_tool_block_reason(Some(&two_fail)),
            Some(DuplicateToolBlock::FailedTooMany)
        );
    }

    #[test]
    fn failed_tool_output_allows_identical_retry() {
        let fp = tool_call_fingerprint("pr_list_open", &json!({"repo": "acme/widget"}));
        let err_text = "failed to list pull requests: GitHub returned a temporary server error (HTTP 504: 504 Gateway Timeout)";
        assert!(tool_output_indicates_failure("pr_list_open", err_text));
        let mut records = HashMap::new();
        records.insert(
            fp.clone(),
            ToolExecRecord {
                succeeded: false,
                fail_count: 1,
            },
        );
        assert_eq!(duplicate_tool_block_reason(records.get(&fp)), None);
    }

    #[test]
    fn mcp_error_body_is_not_success_output() {
        let ok = "open PR(s) in acme/widget (2):\n#1 title @x CI:passing review:none";
        assert!(!tool_output_indicates_failure("pr_list_open", ok));
    }

    #[test]
    fn pr_diff_body_may_contain_error_like_substrings() {
        let diff = "Diff for acme/widget#19278 (120 bytes):\n\n\
+++ b/spec/oauth2_spec.lua\n\
+  if status == 429 then -- rate limit exceeded\n\
+  return nil, 'HTTP 500 internal error'";
        assert!(!tool_output_indicates_failure("pr_get_diff", diff));
    }

    #[test]
    fn format_tool_args_short_truncates() {
        let args = json!({
            "repo": "acme/widget",
            "pr_number": 42,
            "extra": "x"
        });
        let short = format_tool_args_short(&args);
        assert!(short.contains("repo=acme/widget"));
        assert!(short.contains("pr_number=42"));
        assert!(short.contains("extra=x"));
    }

    #[test]
    fn tool_fingerprint_is_canonical() {
        let a = json!({"pr_number": 19264, "repo": "acme/widget"});
        let b = json!({"repo": "acme/widget", "pr_number": 19264});
        assert_eq!(
            tool_call_fingerprint("pr_list_changed_files", &a),
            tool_call_fingerprint("pr_list_changed_files", &b)
        );
    }

    #[test]
    fn tool_fingerprint_ignores_extra_keys_and_pr_alias() {
        let a = json!({"repo": "acme/widget", "pr_number": 19264});
        let b = json!({
            "repo": "acme/widget",
            "pr": 19264,
            "extra": "ignored"
        });
        let mut normalized = b.clone();
        normalize_pr_tool_args("pr_list_changed_files", &mut normalized);
        assert_eq!(
            tool_call_fingerprint("pr_list_changed_files", &a),
            tool_call_fingerprint("pr_list_changed_files", &normalized)
        );
    }

    #[test]
    fn python_run_fingerprint_normalizes_whitespace() {
        let a = json!({"code": "import os\n\nprint(1)"});
        let b = json!({"code": "import os\nprint(1)\n"});
        assert_eq!(
            tool_call_fingerprint("python_run", &a),
            tool_call_fingerprint("python_run", &b)
        );
    }

    #[test]
    fn pr_fetch_tools_allow_repeat_even_when_record_succeeded() {
        let args = json!({"repo": "acme/widget", "pr_number": 42});
        let fp = tool_call_fingerprint("pr_get_diff", &args);
        let mut records = HashMap::new();
        records.insert(
            fp,
            ToolExecRecord {
                succeeded: true,
                fail_count: 0,
            },
        );
        assert!(tool_allows_repeat_fetch("pr_get_diff"));
        assert!(!tool_allows_repeat_fetch("python_run"));
    }

    #[test]
    fn turn_start_tool_exec_records_are_empty_not_rehydrated() {
        let args = json!({"code": "print('ok')"});
        let msg = ChatMessage {
            id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            role: ChatRole::Tool,
            content: "tool_result(python_run):\nreview: APPROVE (HUMAN_APPROVE)\nexit: 0 (56ms)\nstdout:\nok"
                .into(),
            ts: Utc::now(),
            tool_name: Some("python_run".into()),
            tool_calls_json: Some(args.to_string()),
            tool_call_id: None,
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        };
        let from_history = rehydrate_tool_exec_records_from_messages(&[msg]);
        let fp = tool_call_fingerprint("python_run", &args);
        assert_eq!(
            duplicate_tool_block_reason(from_history.get(&fp)),
            Some(DuplicateToolBlock::AlreadySucceeded)
        );
        let turn_start: HashMap<String, ToolExecRecord> = HashMap::new();
        assert_eq!(duplicate_tool_block_reason(turn_start.get(&fp)), None);
    }

    #[test]
    fn rehydrate_tool_exec_records_from_successful_python_run() {
        let args = json!({"code": "print('ok')"});
        let msg = ChatMessage {
            id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            role: ChatRole::Tool,
            content: "tool_result(python_run):\nreview: APPROVE (HUMAN_APPROVE)\nexit: 0 (56ms)\nstdout:\nok"
                .into(),
            ts: Utc::now(),
            tool_name: Some("python_run".into()),
            tool_calls_json: Some(args.to_string()),
            tool_call_id: None,
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        };
        let records = rehydrate_tool_exec_records_from_messages(&[msg]);
        let fp = tool_call_fingerprint("python_run", &args);
        assert_eq!(
            duplicate_tool_block_reason(records.get(&fp)),
            Some(DuplicateToolBlock::AlreadySucceeded)
        );
    }

    #[test]
    fn approval_deny_resume_injects_carrier_when_assistant_tool_calls_missing() {
        // Mirrors the bug: review-gate pause stored only the tool row, so pack
        // demoted it / resume pushed role:tool without tool_call_id → HTTP 400.
        let call_id = "call_00_deny_resume";
        let args = json!({"command": "git push --force origin main"});
        let pending = format_tool_approval_pending_message(
            "bash_run",
            &args,
            Uuid::nil(),
            "LLM safety review rejected this action; awaiting human approval.",
        );
        let mut messages = vec![
            LlmTurnMessage::new("user", "run force push"),
            LlmTurnMessage::tool_result_with_id(Some(call_id.into()), "bash_run", pending),
        ];
        ensure_assistant_tool_call_carrier(&mut messages, call_id, "bash_run", &args);
        let denied =
            format_tool_context_message("bash_run", &args, false, "Approval denied: denied");
        if let Some(msg) = messages.iter_mut().rev().find(|m| m.role == "tool") {
            msg.content = denied;
        }
        repair_native_tool_call_pairs(&mut messages);

        let api = crate::llm::chat::llm_messages_to_openai_api_value(&messages);
        let tool_msgs: Vec<_> = api
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .collect();
        assert_eq!(tool_msgs.len(), 1);
        assert_eq!(tool_msgs[0]["tool_call_id"], call_id);
        assert!(
            api.as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "assistant" && m.get("tool_calls").is_some()),
            "assistant tool_calls carrier required after deny resume"
        );
    }
}
