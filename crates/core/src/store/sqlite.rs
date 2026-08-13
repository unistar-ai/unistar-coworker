//! SQLite store backend.

use std::path::PathBuf;

use async_trait::async_trait;
use chrono::Utc;
use rusqlite::{params, Connection};
use uuid::Uuid;

use crate::agent::context::harness_nudge_base;
use crate::error::{CoworkerError, Result};
use crate::store::{
    Approval, ApprovalStatus, AuditEntry, BackportQueueItem, ChatMessage, ChatRole,
    ChatRuntimeState, ChatSession, Store,
};

pub struct SqliteStore {
    // A single reusable connection (rusqlite Connection is Send but not Sync,
    // so we guard it with a Mutex and run each op under the lock). Reopening a
    // connection per call was the previous behavior — with a hot chat loop that
    // meant a file open + PRAGMA + lock dance on every message write.
    conn: std::sync::Mutex<rusqlite::Connection>,
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::store::{ApprovalKind, ApprovalStatus};

    #[tokio::test]
    async fn approval_decision_persists_timestamp_and_reason() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("store.db"), false).unwrap();
        let approval = Approval {
            id: Uuid::new_v4(),
            kind: ApprovalKind::BashRun,
            repo: "/workspace".into(),
            pr_number: None,
            run_id: None,
            target_branch: None,
            incident_id: None,
            description: "run command".into(),
            status: ApprovalStatus::Pending,
            created_at: Utc::now(),
            decided_at: None,
            decision_reason: None,
            comment_body: Some(r#"{"command":"echo ok"}"#.into()),
            issue_number: None,
            label: None,
        };
        store.push_approval(&approval).await.unwrap();
        store
            .decide_approval(&approval.id, false, Some("wrong target"))
            .await
            .unwrap();

        let history = store.list_approval_history(10).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].status, ApprovalStatus::Denied);
        assert!(history[0].decided_at.is_some());
        assert!(history[0].decided_at.unwrap() >= history[0].created_at);
        assert_eq!(history[0].decision_reason.as_deref(), Some("wrong target"));

        // Blank / whitespace reasons must not be persisted.
        let other = Approval {
            id: Uuid::new_v4(),
            kind: ApprovalKind::PythonRun,
            repo: "/workspace".into(),
            pr_number: None,
            run_id: None,
            target_branch: None,
            incident_id: None,
            description: "run py".into(),
            status: ApprovalStatus::Pending,
            created_at: Utc::now(),
            decided_at: None,
            decision_reason: None,
            comment_body: Some(r#"{"code":"print(1)"}"#.into()),
            issue_number: None,
            label: None,
        };
        store.push_approval(&other).await.unwrap();
        store
            .decide_approval(&other.id, false, Some("   "))
            .await
            .unwrap();
        let history = store.list_approval_history(10).await.unwrap();
        let blank = history.iter().find(|a| a.id == other.id).unwrap();
        assert!(blank.decision_reason.is_none());
        assert!(blank.decided_at.is_some());
    }
}

impl SqliteStore {
    pub fn open(path: PathBuf, wal: bool) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&path)?;
        if wal {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        migrate(&conn)?;
        Ok(Self {
            conn: std::sync::Mutex::new(conn),
        })
    }

    pub(crate) fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&guard)
    }
}

fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS approvals (
            id TEXT PRIMARY KEY,
            payload_json TEXT NOT NULL,
            status TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS audit_log (
            id TEXT PRIMARY KEY,
            ts TEXT NOT NULL,
            level TEXT NOT NULL,
            event TEXT NOT NULL,
            message TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS backport_queue (
            id TEXT PRIMARY KEY,
            payload_json TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS chat_sessions (
            id TEXT PRIMARY KEY,
            payload_json TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS chat_messages (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            ts TEXT NOT NULL,
            payload_json TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_chat_messages_session ON chat_messages(session_id, ts);
        CREATE TABLE IF NOT EXISTS chat_tool_outputs (
            session_id TEXT NOT NULL,
            tool_call_id TEXT NOT NULL,
            body TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (session_id, tool_call_id)
        );
        ",
    )?;
    Ok(())
}

#[async_trait]
impl Store for SqliteStore {
    async fn push_approval(&self, item: &Approval) -> Result<()> {
        let item = item.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO approvals (id, payload_json, status) VALUES (?1,?2,?3)",
                params![
                    item.id.to_string(),
                    serde_json::to_string(&item)?,
                    "pending",
                ],
            )?;
            Ok(())
        })
    }

    async fn import_approval(&self, item: &Approval) -> Result<()> {
        let item = item.clone();
        let status = match item.status {
            ApprovalStatus::Pending => "pending",
            ApprovalStatus::Approved => "approved",
            ApprovalStatus::Denied => "denied",
        };
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO approvals (id, payload_json, status) VALUES (?1,?2,?3)",
                params![item.id.to_string(), serde_json::to_string(&item)?, status,],
            )?;
            Ok(())
        })
    }

    async fn get_pending_approval(&self, id: &Uuid) -> Result<Approval> {
        let id = *id;
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT payload_json FROM approvals WHERE id = ?1 AND status = 'pending'",
            )?;
            let mut rows = stmt.query([id.to_string()])?;
            if let Some(row) = rows.next()? {
                Ok(serde_json::from_str(&row.get::<_, String>(0)?)?)
            } else {
                Err(CoworkerError::Store(format!("approval {id} not found")))
            }
        })
    }

    async fn decide_approval(
        &self,
        id: &Uuid,
        approve: bool,
        decision_reason: Option<&str>,
    ) -> Result<()> {
        let id = *id;
        let decision_reason = decision_reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_string);
        self.with_conn(move |conn| {
            let status = if approve { "approved" } else { "denied" };
            let payload: String = conn
                .query_row(
                    "SELECT payload_json FROM approvals WHERE id = ?1 AND status = 'pending'",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .map_err(|_| CoworkerError::Store(format!("approval {id} not found")))?;
            let mut item: Approval = serde_json::from_str(&payload)?;
            item.status = if approve {
                ApprovalStatus::Approved
            } else {
                ApprovalStatus::Denied
            };
            item.decided_at = Some(Utc::now());
            item.decision_reason = decision_reason;
            conn.execute(
                "UPDATE approvals SET payload_json = ?1, status = ?2 WHERE id = ?3",
                params![serde_json::to_string(&item)?, status, id.to_string()],
            )?;
            Ok(())
        })
    }

    async fn list_pending_approvals(&self) -> Result<Vec<Approval>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT payload_json FROM approvals WHERE status = 'pending'")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.map(|r| Ok(serde_json::from_str(&r?)?))
                .collect::<Result<Vec<_>>>()
        })
    }

    async fn list_approval_history(&self, limit: usize) -> Result<Vec<Approval>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare("SELECT payload_json, status FROM approvals WHERE status != 'pending'")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut list = Vec::new();
            for row in rows {
                let (payload, status_str) = row?;
                let mut item: Approval = serde_json::from_str(&payload)?;
                item.status = match status_str.as_str() {
                    "approved" => ApprovalStatus::Approved,
                    "denied" => ApprovalStatus::Denied,
                    _ => continue,
                };
                list.push(item);
            }
            list.sort_by_key(|a| std::cmp::Reverse(a.decided_at.unwrap_or(a.created_at)));
            list.truncate(limit);
            Ok(list)
        })
    }

    async fn append_audit(&self, entry: &AuditEntry) -> Result<()> {
        let entry = entry.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO audit_log (id, ts, level, event, message) VALUES (?1,?2,?3,?4,?5)",
                params![
                    entry.id.to_string(),
                    entry.ts.to_rfc3339(),
                    entry.level,
                    entry.event,
                    entry.message,
                ],
            )?;
            Ok(())
        })
    }

    async fn list_audit(&self, limit: usize) -> Result<Vec<AuditEntry>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare("SELECT id, ts, level, event, message FROM audit_log ORDER BY ts DESC")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?;
            let mut entries = Vec::new();
            for row in rows {
                let (id, ts, level, event, message) = row?;
                let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&ts) else {
                    continue;
                };
                entries.push(AuditEntry {
                    id: Uuid::parse_str(&id).unwrap_or_else(|_| uuid::Uuid::nil()),
                    ts: ts.with_timezone(&Utc),
                    level,
                    event,
                    message,
                });
            }
            entries.truncate(limit);
            Ok(entries)
        })
    }

    async fn upsert_backport_queue(&self, item: &BackportQueueItem) -> Result<()> {
        let item = item.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO backport_queue (id, payload_json) VALUES (?1,?2)",
                params![item.id.to_string(), serde_json::to_string(&item)?],
            )?;
            Ok(())
        })
    }

    async fn list_backport_queue(&self, repo: Option<&str>) -> Result<Vec<BackportQueueItem>> {
        let repo = repo.map(str::to_string);
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare("SELECT payload_json FROM backport_queue")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut list: Vec<BackportQueueItem> = rows
                .filter_map(|r| r.ok())
                .filter_map(|j| serde_json::from_str(&j).ok())
                .filter(|i: &BackportQueueItem| repo.as_ref().is_none_or(|r| &i.repo == r))
                .collect();
            list.sort_by_key(|b| std::cmp::Reverse(b.created_at));
            Ok(list)
        })
    }

    async fn create_chat_session(
        &self,
        title: Option<&str>,
        repo_scope: Option<&str>,
    ) -> Result<ChatSession> {
        let session = ChatSession {
            id: Uuid::new_v4(),
            created_at: Utc::now(),
            title: title.unwrap_or("Chat").to_string(),
            repo_scope: repo_scope.map(str::to_string),
            runtime_state: ChatRuntimeState::default(),
            active_leaf_message_id: None,
        };
        self.upsert_chat_session(&session).await?;
        Ok(session)
    }

    async fn upsert_chat_session(&self, session: &ChatSession) -> Result<()> {
        let payload = serde_json::to_string(session)?;
        let id = session.id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO chat_sessions (id, payload_json) VALUES (?1,?2)",
                params![id, payload],
            )?;
            Ok(())
        })
    }

    async fn get_chat_session(&self, id: &Uuid) -> Result<Option<ChatSession>> {
        let sid = id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare("SELECT payload_json FROM chat_sessions WHERE id = ?1")?;
            let mut rows = stmt.query([&sid])?;
            if let Some(row) = rows.next()? {
                let json: String = row.get(0)?;
                return Ok(Some(serde_json::from_str(&json)?));
            }
            Ok(None)
        })
    }

    async fn update_chat_session(&self, session: &ChatSession) -> Result<()> {
        let payload = serde_json::to_string(session)?;
        let id = session.id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE chat_sessions SET payload_json = ?1 WHERE id = ?2",
                params![payload, id],
            )?;
            Ok(())
        })
    }

    async fn delete_chat_session(&self, id: &Uuid) -> Result<()> {
        let sid = id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM chat_messages WHERE session_id = ?1",
                params![&sid],
            )?;
            let sessions =
                conn.execute("DELETE FROM chat_sessions WHERE id = ?1", params![&sid])?;
            if sessions == 0 {
                return Err(CoworkerError::Store(format!("chat session {id} not found")));
            }
            Ok(())
        })
    }

    async fn append_chat_message(&self, msg: &ChatMessage) -> Result<()> {
        if msg.role == ChatRole::Harness {
            let sid = msg.session_id.to_string();
            let payload = serde_json::to_string(msg)?;
            let new_base = harness_nudge_base(&msg.content).to_string();
            return self.with_conn(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, payload_json FROM chat_messages WHERE session_id = ?1 ORDER BY ts DESC LIMIT 1",
                )?;
                let mut rows = stmt.query([&sid])?;
                if let Some(row) = rows.next()? {
                    let id: String = row.get(0)?;
                    let prev_json: String = row.get(1)?;
                    if let Ok(prev) = serde_json::from_str::<ChatMessage>(&prev_json) {
                        if prev.role == ChatRole::Harness
                            && harness_nudge_base(&prev.content) == new_base
                        {
                            conn.execute(
                                "UPDATE chat_messages SET payload_json = ?1, ts = ?2 WHERE id = ?3",
                                params![payload, msg.ts.to_rfc3339(), id],
                            )?;
                            return Ok(());
                        }
                    }
                }
                conn.execute(
                    "INSERT INTO chat_messages (id, session_id, ts, payload_json) VALUES (?1,?2,?3,?4)",
                    params![
                        msg.id.to_string(),
                        sid,
                        msg.ts.to_rfc3339(),
                        payload
                    ],
                )?;
                Ok(())
            });
        }

        let payload = serde_json::to_string(msg)?;
        let id = msg.id;
        let session_id = msg.session_id;
        let ts = msg.ts.to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO chat_messages (id, session_id, ts, payload_json) VALUES (?1,?2,?3,?4)",
                params![id.to_string(), session_id.to_string(), ts, payload],
            )?;
            Ok(())
        })
    }

    async fn update_chat_message(&self, msg: &ChatMessage) -> Result<()> {
        let payload = serde_json::to_string(msg)?;
        let id = msg.id.to_string();
        let ts = msg.ts.to_rfc3339();
        self.with_conn(move |conn| {
            let updated = conn.execute(
                "UPDATE chat_messages SET payload_json = ?1, ts = ?2 WHERE id = ?3",
                params![payload, ts, id],
            )?;
            if updated == 0 {
                return Err(rusqlite::Error::QueryReturnedNoRows.into());
            }
            Ok(())
        })
        .map_err(|e| CoworkerError::Store(format!("update chat message: {e}")))
    }

    async fn list_chat_messages(
        &self,
        session_id: &Uuid,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        let sid = session_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT payload_json FROM chat_messages WHERE session_id = ?1 ORDER BY ts ASC",
            )?;
            let rows = stmt.query_map([&sid], |row| row.get::<_, String>(0))?;
            let mut msgs = Vec::new();
            for row in rows {
                msgs.push(serde_json::from_str(&row?)?);
            }
            if msgs.len() > limit {
                msgs = msgs.split_off(msgs.len() - limit);
            }
            Ok(msgs)
        })
    }

    async fn truncate_chat_messages_from(
        &self,
        session_id: &Uuid,
        from_message_id: Uuid,
    ) -> Result<()> {
        let sid = session_id.to_string();
        let from_id = from_message_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id FROM chat_messages WHERE session_id = ?1 ORDER BY ts ASC, id ASC",
            )?;
            let ids: Vec<String> = stmt
                .query_map([&sid], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let Some(cut) = ids.iter().position(|id| id == &from_id) else {
                return Err(CoworkerError::Store(format!(
                    "chat message {from_message_id} not found"
                )));
            };
            for id in &ids[cut..] {
                conn.execute("DELETE FROM chat_messages WHERE id = ?1", [id])?;
            }
            Ok(())
        })
    }

    async fn list_chat_sessions(&self, limit: usize) -> Result<Vec<ChatSession>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare("SELECT payload_json FROM chat_sessions ORDER BY rowid DESC LIMIT ?1")?;
            let rows = stmt.query_map([limit as i64], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(serde_json::from_str(&row?)?);
            }
            Ok(out)
        })
    }

    async fn put_tool_output(
        &self,
        session_id: &Uuid,
        tool_call_id: &str,
        body: &str,
    ) -> Result<String> {
        use crate::agent::tool_output_spill::{sanitize_call_id, spill_store_rel_path};
        let sid = *session_id;
        let call_id = sanitize_call_id(tool_call_id);
        let body = body.to_string();
        let rel = spill_store_rel_path(session_id, &call_id);
        let created = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO chat_tool_outputs (session_id, tool_call_id, body, created_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id, tool_call_id) DO UPDATE SET
                   body = excluded.body,
                   created_at = excluded.created_at",
                params![sid.to_string(), call_id, body, created],
            )?;
            Ok(())
        })?;
        Ok(rel)
    }

    async fn get_tool_output(
        &self,
        session_id: &Uuid,
        tool_call_id: &str,
    ) -> Result<Option<String>> {
        use crate::agent::tool_output_spill::sanitize_call_id;
        let sid = *session_id;
        let call_id = sanitize_call_id(tool_call_id);
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT body FROM chat_tool_outputs WHERE session_id = ?1 AND tool_call_id = ?2",
            )?;
            let mut rows = stmt.query(params![sid.to_string(), call_id])?;
            if let Some(row) = rows.next()? {
                Ok(Some(row.get::<_, String>(0)?))
            } else {
                Ok(None)
            }
        })
    }

    async fn list_tool_outputs(&self) -> Result<Vec<(Uuid, String, String)>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT session_id, tool_call_id, body FROM chat_tool_outputs")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (sid, call, body) = row?;
                let Some(sid) = Uuid::parse_str(&sid).ok() else {
                    continue;
                };
                out.push((sid, call, body));
            }
            Ok(out)
        })
    }
}
