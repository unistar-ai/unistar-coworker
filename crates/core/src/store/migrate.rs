use std::path::{Path, PathBuf};

use crate::config::StorageBackend;
use crate::error::{CoworkerError, Result};

use super::json::JsonStore;
use super::sqlite::SqliteStore;
use super::Store;

#[derive(Debug, Default, Clone)]
pub struct MigrateStats {
    pub approvals: u32,
    pub approval_history: u32,
    pub backport_items: u32,
    pub chat_sessions: u32,
    pub chat_messages: u32,
    pub audit_entries: u32,
    pub tool_outputs: u32,
}

pub async fn migrate(
    from: StorageBackend,
    to: StorageBackend,
    source_path: PathBuf,
    dest_path: PathBuf,
    wal: bool,
) -> Result<MigrateStats> {
    match (from, to) {
        (StorageBackend::Json, StorageBackend::Sqlite) => {
            migrate_json_to_sqlite(&source_path, &dest_path, wal).await
        }
        (StorageBackend::Sqlite, StorageBackend::Json) => {
            migrate_sqlite_to_json(&source_path, &dest_path, wal).await
        }
        (a, b) if std::mem::discriminant(&a) == std::mem::discriminant(&b) => {
            Err(CoworkerError::Store(format!(
                "source and destination are both {a:?}; pick json→sqlite or sqlite→json"
            )))
        }
        _ => Err(CoworkerError::Store("unsupported migrate direction".into())),
    }
}

async fn migrate_json_to_sqlite(
    json_root: &Path,
    sqlite_path: &Path,
    wal: bool,
) -> Result<MigrateStats> {
    if !json_root.is_dir() {
        return Err(CoworkerError::Store(format!(
            "json source not found: {}",
            json_root.display()
        )));
    }
    if sqlite_path.exists() {
        return Err(CoworkerError::Store(format!(
            "destination sqlite file already exists: {}",
            sqlite_path.display()
        )));
    }
    let src = JsonStore::open(json_root.to_path_buf())?;
    let dst = SqliteStore::open(sqlite_path.to_path_buf(), wal)?;
    copy_store(&src, &dst).await
}

async fn migrate_sqlite_to_json(
    sqlite_path: &Path,
    json_root: &Path,
    wal: bool,
) -> Result<MigrateStats> {
    if !sqlite_path.is_file() {
        return Err(CoworkerError::Store(format!(
            "sqlite source not found: {}",
            sqlite_path.display()
        )));
    }
    if json_root.exists() && dir_not_empty(json_root)? {
        return Err(CoworkerError::Store(format!(
            "destination json directory is not empty: {}",
            json_root.display()
        )));
    }
    let src = SqliteStore::open(sqlite_path.to_path_buf(), wal)?;
    let dst = JsonStore::open(json_root.to_path_buf())?;
    copy_store(&src, &dst).await
}

/// Copy every persisted entity from one store backend to another, preserving
/// IDs and statuses. Keeps `chat_sessions` keys stable so the target sessions
/// list matches the source exactly.
async fn copy_store(src: &dyn Store, dst: &dyn Store) -> Result<MigrateStats> {
    let mut stats = MigrateStats::default();

    // Approvals: pending queue + decided history, keeping statuses.
    for item in src.list_pending_approvals().await? {
        dst.import_approval(&item).await?;
        stats.approvals += 1;
    }
    for item in src.list_approval_history(usize::MAX).await? {
        dst.import_approval(&item).await?;
        stats.approval_history += 1;
    }

    // Backport queue.
    for item in src.list_backport_queue(None).await? {
        dst.upsert_backport_queue(&item).await?;
        stats.backport_items += 1;
    }

    // Chat sessions (before messages so session ids exist).
    let sessions = src.list_chat_sessions(usize::MAX).await?;
    for session in &sessions {
        dst.upsert_chat_session(session).await?;
        stats.chat_sessions += 1;
    }

    // Chat messages per session (linear transcripts).
    for session in &sessions {
        for msg in src.list_chat_messages(&session.id, usize::MAX).await? {
            dst.append_chat_message(&msg).await?;
            stats.chat_messages += 1;
        }
    }

    // Audit log.
    for entry in src.list_audit(usize::MAX).await? {
        dst.append_audit(&entry).await?;
        stats.audit_entries += 1;
    }

    // Spilled tool outputs.
    for (session_id, call_id, body) in src.list_tool_outputs().await? {
        dst.put_tool_output(&session_id, &call_id, &body).await?;
        stats.tool_outputs += 1;
    }

    Ok(stats)
}

fn dir_not_empty(path: &Path) -> Result<bool> {
    if !path.is_dir() {
        return Ok(false);
    }
    Ok(std::fs::read_dir(path)?.next().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        Approval, ApprovalKind, ApprovalStatus, AuditEntry, ChatMessage, ChatRole, ChatSession,
    };
    use chrono::{Duration, Utc};

    fn make_approval(description: &str, status: ApprovalStatus) -> Approval {
        Approval {
            id: uuid::Uuid::new_v4(),
            kind: ApprovalKind::WriteFile,
            repo: "acme/widget".into(),
            pr_number: None,
            run_id: None,
            target_branch: None,
            incident_id: None,
            description: description.into(),
            status,
            created_at: Utc::now(),
            decided_at: if status == ApprovalStatus::Pending {
                None
            } else {
                Some(Utc::now() - Duration::minutes(5))
            },
            decision_reason: Some("nope".into()),
            comment_body: Some(r#"{"path":"a.txt"}"#.into()),
            issue_number: None,
            label: None,
        }
    }

    /// Seed the JSON store (source of truth) with every entity type.
    async fn seed_json(json_root: &Path) -> anyhow::Result<ChatSession> {
        let json = JsonStore::open(json_root.to_path_buf())?;
        let session = json
            .create_chat_session(Some("t"), Some("acme/widget"))
            .await?;

        json.import_approval(&make_approval("pending", ApprovalStatus::Pending))
            .await?;
        json.import_approval(&make_approval("decided", ApprovalStatus::Denied))
            .await?;
        json.upsert_backport_queue(&crate::store::BackportQueueItem {
            id: uuid::Uuid::new_v4(),
            repo: "acme/widget".into(),
            pr_number: 42,
            pr_title: "fix".into(),
            target_branch: "main".into(),
            status: crate::store::BackportStatus::Queued,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await?;

        let msg1 = ChatMessage {
            id: uuid::Uuid::new_v4(),
            session_id: session.id,
            role: ChatRole::User,
            content: "hi".into(),
            ts: Utc::now(),
            tool_name: None,
            tool_calls_json: None,
            tool_call_id: None,
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        };
        let mut msg2 = msg1.clone();
        msg2.id = uuid::Uuid::new_v4();
        msg2.role = ChatRole::Assistant;
        msg2.content = "hello".into();
        msg2.ts = Utc::now() + Duration::seconds(1);
        json.append_chat_message(&msg1).await?;
        json.append_chat_message(&msg2).await?;

        json.append_audit(&AuditEntry {
            id: uuid::Uuid::new_v4(),
            ts: Utc::now(),
            level: "info".into(),
            event: "test".into(),
            message: "migrate".into(),
        })
        .await?;
        json.put_tool_output(&session.id, "call-x", "BODY-A")
            .await?;
        Ok(session)
    }

    #[tokio::test]
    async fn json_to_sqlite_preserves_sessions_and_messages() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let json_root = dir.path().join("data");
        let db = dir.path().join("coworker.db");
        seed_json(&json_root).await?;

        let stats = migrate(
            StorageBackend::Json,
            StorageBackend::Sqlite,
            json_root.clone(),
            db.clone(),
            false,
        )
        .await?;

        assert_eq!(stats.approvals, 1);
        assert_eq!(stats.approval_history, 1);
        assert_eq!(stats.backport_items, 1);
        assert_eq!(stats.chat_sessions, 1);
        assert_eq!(stats.chat_messages, 2);
        assert_eq!(stats.audit_entries, 1);
        assert_eq!(stats.tool_outputs, 1);

        // The original bug: sqlite ends up with an EMPTY sessions list.
        let sqlite = SqliteStore::open(db.clone(), false)?;
        let sessions = sqlite.list_chat_sessions(10).await?;
        assert_eq!(sessions.len(), 1, "sqlite must preserve chat sessions");
        let sid = sessions[0].id;
        assert_eq!(
            sqlite.list_chat_messages(&sid, 10).await?.len(),
            2,
            "sqlite must carry messages"
        );
        assert_eq!(sqlite.list_approval_history(10).await?.len(), 1);
        assert_eq!(sqlite.list_pending_approvals().await?.len(), 1);
        assert_eq!(
            sqlite.get_tool_output(&sid, "call-x").await?.as_deref(),
            Some("BODY-A")
        );
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_to_json_preserves_everything() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let json_root = dir.path().join("data");
        let db = dir.path().join("coworker.db");
        let json2_root = dir.path().join("data2");
        let seed_session = seed_json(&json_root).await?;

        // Seed the sqlite source directly with the same entities so the
        // sqlite→json direction is exercised on its own.
        let sqlite = SqliteStore::open(db.clone(), false)?;
        sqlite
            .upsert_chat_session(&ChatSession {
                id: seed_session.id,
                created_at: seed_session.created_at,
                title: seed_session.title.clone(),
                repo_scope: seed_session.repo_scope.clone(),
                runtime_state: seed_session.runtime_state.clone(),
                active_leaf_message_id: None,
            })
            .await?;
        for msg in JsonStore::open(json_root.clone())?
            .list_chat_messages(&seed_session.id, usize::MAX)
            .await?
        {
            sqlite.append_chat_message(&msg).await?;
        }
        sqlite
            .import_approval(&make_approval("pending", ApprovalStatus::Pending))
            .await?;
        sqlite
            .import_approval(&make_approval("decided", ApprovalStatus::Approved))
            .await?;
        sqlite
            .upsert_backport_queue(&crate::store::BackportQueueItem {
                id: uuid::Uuid::new_v4(),
                repo: "acme/widget".into(),
                pr_number: 7,
                pr_title: "bp".into(),
                target_branch: "main".into(),
                status: crate::store::BackportStatus::Queued,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await?;
        sqlite
            .append_audit(&AuditEntry {
                id: uuid::Uuid::new_v4(),
                ts: Utc::now(),
                level: "info".into(),
                event: "test".into(),
                message: "migrate".into(),
            })
            .await?;
        sqlite
            .put_tool_output(&seed_session.id, "call-x", "BODY-A")
            .await?;
        drop(sqlite);

        let stats = migrate(
            StorageBackend::Sqlite,
            StorageBackend::Json,
            db.clone(),
            json2_root.clone(),
            false,
        )
        .await?;

        // The original bug: sqlite→json dropped ALL chat.
        assert_eq!(stats.chat_sessions, 1, "json must preserve sessions");
        assert_eq!(stats.chat_messages, 2, "json must preserve messages");
        assert_eq!(stats.approvals, 1);
        assert_eq!(stats.approval_history, 1);
        assert_eq!(stats.backport_items, 1);
        assert_eq!(stats.audit_entries, 1);
        assert_eq!(stats.tool_outputs, 1);

        let json2 = JsonStore::open(json2_root.clone())?;
        let sessions2 = json2.list_chat_sessions(10).await?;
        assert_eq!(sessions2.len(), 1);
        assert_eq!(sessions2[0].id, seed_session.id, "session ids must survive");
        assert_eq!(
            json2.list_chat_messages(&sessions2[0].id, 10).await?.len(),
            2
        );
        assert_eq!(json2.list_approval_history(10).await?.len(), 1);
        assert_eq!(json2.list_pending_approvals().await?.len(), 1);
        assert_eq!(
            json2
                .get_tool_output(&sessions2[0].id, "call-x")
                .await?
                .as_deref(),
            Some("BODY-A")
        );
        assert_eq!(json2.list_tool_outputs().await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn migrate_requires_empty_json_dest_and_missing_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let json_root = dir.path().join("data");
        let db = dir.path().join("coworker.db");
        seed_json(&json_root).await.unwrap();

        // sqlite→json with non-empty dest must fail.
        let res = migrate(
            StorageBackend::Sqlite,
            StorageBackend::Json,
            db.clone(),
            json_root.clone(),
            false,
        )
        .await;
        assert!(res.is_err(), "non-empty json dest must error");

        // json→sqlite with existing sqlite file must fail.
        SqliteStore::open(db.clone(), false).unwrap();
        let res = migrate(
            StorageBackend::Json,
            StorageBackend::Sqlite,
            json_root.clone(),
            db.clone(),
            false,
        )
        .await;
        assert!(res.is_err(), "existing sqlite dest must error");
    }
}
