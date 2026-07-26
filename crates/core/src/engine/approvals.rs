use std::sync::Arc;

use uuid::Uuid;

use crate::agent::bash_tool;
use crate::agent::bash_tool::BASH_RUN_TOOL;
use crate::agent::file_tools;
use crate::agent::python_tool;
use crate::app::append_audit;
use crate::config::Config;
use crate::error::{CoworkerError, Result};
use crate::mcp::McpPool;
use crate::store::{ApprovalKind, BackportStatus, Store};

const GITHUB_HARNESS_REMOVED: &str = "GitHub harness removed; use gh-cli skill via bash_run";

pub async fn process_decision(
    store: Arc<dyn Store>,
    mcp: Arc<McpPool>,
    config: &Config,
    id: &Uuid,
    approve: bool,
    decision_reason: Option<&str>,
) -> Result<String> {
    let item = store.get_pending_approval(id).await?;

    if !approve {
        store.decide_approval(id, false, decision_reason).await?;
        append_audit(
            store.as_ref(),
            "info",
            "approval",
            &format!("denied {:?} {}", item.kind, item.description),
        )
        .await;
        if item.kind == ApprovalKind::Backport {
            mark_backport_status(store.as_ref(), &item, BackportStatus::Skipped).await?;
        }
        return Ok(
            match decision_reason
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
            {
                Some(reason) => format!("denied: {reason}"),
                None => "denied".into(),
            },
        );
    }

    let exec_result = match item.kind {
        ApprovalKind::RerunFlaky
        | ApprovalKind::Backport
        | ApprovalKind::PostComment
        | ApprovalKind::IssueAddLabel => {
            Err(CoworkerError::Workflow(GITHUB_HARNESS_REMOVED.into()))
        }
        ApprovalKind::WriteFile => execute_file_mutation(&item, file_tools::WRITE_FILE).await,
        ApprovalKind::EditFile => execute_file_mutation(&item, file_tools::EDIT_FILE).await,
        ApprovalKind::BashRun => execute_bash_run_approval(&item, config).await,
        ApprovalKind::PythonRun => execute_python_run_approval(&item, config).await,
        ApprovalKind::McpTool => execute_mcp_tool(mcp.as_ref(), &item).await,
    };

    match exec_result {
        Ok(detail) => {
            store.decide_approval(id, true, None).await?;
            if item.kind == ApprovalKind::Backport {
                mark_backport_status(store.as_ref(), &item, BackportStatus::Created).await?;
            }
            append_audit(
                store.as_ref(),
                "info",
                "approval",
                &format!("approved {:?}: {detail}", item.kind),
            )
            .await;
            Ok(detail)
        }
        Err(e) => {
            if item.kind == ApprovalKind::Backport {
                let _ = mark_backport_status(store.as_ref(), &item, BackportStatus::Failed).await;
            }
            append_audit(
                store.as_ref(),
                "error",
                "approval",
                &format!("failed {:?}: {e}", item.kind),
            )
            .await;
            Err(e)
        }
    }
}

async fn execute_mcp_tool(mcp: &McpPool, item: &crate::store::Approval) -> Result<String> {
    let payload = item
        .comment_body
        .as_deref()
        .ok_or_else(|| CoworkerError::Workflow("mcp tool approval missing args payload".into()))?;
    let parsed: serde_json::Value = serde_json::from_str(payload).map_err(|e| {
        CoworkerError::Workflow(format!("mcp tool approval args invalid JSON: {e}"))
    })?;
    let tool_name = parsed
        .get("tool_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| CoworkerError::Workflow("mcp tool approval missing tool_name".into()))?;
    let args = parsed
        .get("args")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let output = mcp.call_global_tool_approved(tool_name, args).await?;
    Ok(format!("{tool_name} approved: {output}"))
}

async fn execute_file_mutation(item: &crate::store::Approval, tool_name: &str) -> Result<String> {
    let payload = item.comment_body.as_deref().ok_or_else(|| {
        CoworkerError::Workflow(format!("{tool_name} approval missing args payload"))
    })?;
    let mut args: serde_json::Value = serde_json::from_str(payload).map_err(|e| {
        CoworkerError::Workflow(format!("{tool_name} approval args invalid JSON: {e}"))
    })?;
    strip_review_raw_debug_field(&mut args);
    let workspace = std::path::PathBuf::from(&item.repo);
    let output = file_tools::execute_mutating_file_tool(&workspace, tool_name, &args)?;
    Ok(format!("{tool_name} approved: {output}"))
}

async fn execute_bash_run_approval(
    item: &crate::store::Approval,
    config: &Config,
) -> Result<String> {
    let args = approval_args_json(item, BASH_RUN_TOOL)?;
    let workspace = std::path::PathBuf::from(&item.repo);
    let output = bash_tool::execute_bash_approved(&config.chat.bash, &workspace, &args).await?;
    Ok(format!("bash_run approved: {output}"))
}

async fn execute_python_run_approval(
    item: &crate::store::Approval,
    config: &Config,
) -> Result<String> {
    let args = approval_args_json(item, python_tool::PYTHON_RUN_TOOL)?;
    let workspace = std::path::PathBuf::from(&item.repo);
    let output =
        python_tool::execute_python_approved(&config.chat.python, &workspace, &args).await?;
    Ok(format!("python_run approved: {output}"))
}

fn approval_args_json(item: &crate::store::Approval, tool_name: &str) -> Result<serde_json::Value> {
    let payload = item.comment_body.as_deref().ok_or_else(|| {
        CoworkerError::Workflow(format!("{tool_name} approval missing args payload"))
    })?;
    let mut args: serde_json::Value = serde_json::from_str(payload).map_err(|e| {
        CoworkerError::Workflow(format!("{tool_name} approval args invalid JSON: {e}"))
    })?;
    strip_review_raw_debug_field(&mut args);
    Ok(args)
}

/// `_review_raw` is debug-only metadata attached when LLM review JSON was unparseable.
fn strip_review_raw_debug_field(args: &mut serde_json::Value) {
    if let Some(obj) = args.as_object_mut() {
        obj.remove("_review_raw");
    }
}

async fn mark_backport_status(
    store: &dyn Store,
    item: &crate::store::Approval,
    status: BackportStatus,
) -> Result<()> {
    let pr_number = match item.pr_number {
        Some(n) => n,
        None => return Ok(()),
    };
    let target_branch = match &item.target_branch {
        Some(b) => b.clone(),
        None => return Ok(()),
    };
    let queue = store.list_backport_queue(Some(&item.repo)).await?;
    if let Some(mut entry) = queue
        .into_iter()
        .find(|q| q.pr_number == pr_number && q.target_branch == target_branch)
    {
        entry.status = status;
        entry.updated_at = chrono::Utc::now();
        store.upsert_backport_queue(&entry).await?;
    }
    Ok(())
}
