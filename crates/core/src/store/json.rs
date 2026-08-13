use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::Utc;
use uuid::Uuid;

use crate::agent::context::harness_nudge_base;
use crate::error::{CoworkerError, Result};
use crate::store::{
    Approval, ApprovalStatus, AuditEntry, BackportQueueItem, ChatMessage, ChatRole,
    ChatRuntimeState, ChatSession, Store,
};
use async_trait::async_trait;

/// Collapse jsonl rows so the last occurrence of each message id wins, preserving
/// first-seen order (append-only updates).
pub(crate) fn collapse_chat_messages_last_wins<I>(rows: I) -> Vec<ChatMessage>
where
    I: IntoIterator<Item = ChatMessage>,
{
    let mut order: Vec<Uuid> = Vec::new();
    let mut by_id: HashMap<Uuid, ChatMessage> = HashMap::new();
    for msg in rows {
        if by_id.insert(msg.id, msg.clone()).is_none() {
            order.push(msg.id);
        }
    }
    order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect()
}

#[derive(Debug)]
pub struct JsonStore {
    root: PathBuf,
}

impl JsonStore {
    pub fn open(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root)?;
        fs::create_dir_all(root.join("approvals"))?;
        fs::create_dir_all(root.join("audit"))?;
        fs::create_dir_all(root.join("backport_queue"))?;
        fs::create_dir_all(root.join("chat/sessions"))?;
        fs::create_dir_all(root.join("chat/messages"))?;
        fs::create_dir_all(root.join("chat/tool-outputs"))?;

        Ok(Self { root })
    }

    fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
        let tmp = path.with_extension("tmp");
        let data = serde_json::to_vec_pretty(value)?;
        fs::write(&tmp, data)?;
        fs::rename(tmp, path).map_err(CoworkerError::Io)?;
        Ok(())
    }

    fn append_jsonl<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
        let mut line = serde_json::to_string(value)?;
        line.push('\n');
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(line.as_bytes())?;
        Ok(())
    }

    /// Replace the trailing harness row when the base nudge is unchanged (retry counter only).
    /// Prefer append + last-wins on read; only rewrite when collapsing a matching trailing harness.
    fn append_or_replace_harness_jsonl(path: &Path, msg: &ChatMessage) -> Result<()> {
        if path.exists() {
            let raw = fs::read_to_string(path)?;
            let last = raw.lines().rev().find(|l| !l.trim().is_empty());
            if let Some(last) = last {
                if let Ok(prev) = serde_json::from_str::<ChatMessage>(last) {
                    if prev.role == ChatRole::Harness
                        && harness_nudge_base(&prev.content) == harness_nudge_base(&msg.content)
                    {
                        // Same nudge base: append updated row; list uses last-wins.
                        return Self::append_jsonl(path, msg);
                    }
                }
            }
        }
        Self::append_jsonl(path, msg)
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let data = fs::read_to_string(path)?;
    Ok(serde_json::from_str(&data)?)
}

#[async_trait]
impl Store for JsonStore {
    async fn push_approval(&self, item: &Approval) -> Result<()> {
        let path = self.root.join("approvals/pending.json");
        let mut pending: Vec<Approval> = if path.exists() {
            read_json(&path)?
        } else {
            vec![]
        };
        pending.push(item.clone());
        Self::write_json(&path, &pending)
    }

    async fn import_approval(&self, item: &Approval) -> Result<()> {
        if item.status == ApprovalStatus::Pending {
            self.push_approval(item).await
        } else {
            Self::append_jsonl(&self.root.join("approvals/history.jsonl"), item)
        }
    }

    async fn get_pending_approval(&self, id: &Uuid) -> Result<Approval> {
        let pending = self.list_pending_approvals().await?;
        pending
            .into_iter()
            .find(|a| &a.id == id)
            .ok_or_else(|| CoworkerError::Store(format!("approval {id} not found")))
    }

    async fn decide_approval(
        &self,
        id: &Uuid,
        approve: bool,
        decision_reason: Option<&str>,
    ) -> Result<()> {
        let pending_path = self.root.join("approvals/pending.json");
        let mut pending: Vec<Approval> = if pending_path.exists() {
            read_json(&pending_path)?
        } else {
            return Err(CoworkerError::Store("no pending approvals".into()));
        };
        let idx = pending
            .iter()
            .position(|a| &a.id == id)
            .ok_or_else(|| CoworkerError::Store(format!("approval {id} not found")))?;
        let mut item = pending.remove(idx);
        item.status = if approve {
            ApprovalStatus::Approved
        } else {
            ApprovalStatus::Denied
        };
        item.decided_at = Some(Utc::now());
        item.decision_reason = decision_reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_string);
        Self::write_json(&pending_path, &pending)?;
        Self::append_jsonl(&self.root.join("approvals/history.jsonl"), &item)
    }

    async fn list_pending_approvals(&self) -> Result<Vec<Approval>> {
        let path = self.root.join("approvals/pending.json");
        if !path.exists() {
            return Ok(vec![]);
        }
        Ok(read_json(&path)?)
    }

    async fn list_approval_history(&self, limit: usize) -> Result<Vec<Approval>> {
        let path = self.root.join("approvals/history.jsonl");
        if !path.exists() {
            return Ok(vec![]);
        }
        let raw = fs::read_to_string(&path)?;
        let mut list: Vec<Approval> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.decided_at.unwrap_or(a.created_at)));
        list.truncate(limit);
        Ok(list)
    }

    async fn append_audit(&self, entry: &AuditEntry) -> Result<()> {
        let month = entry.ts.format("%Y-%m").to_string();
        let path = self.root.join(format!("audit/{month}.jsonl"));
        Self::append_jsonl(&path, entry)
    }

    async fn list_audit(&self, limit: usize) -> Result<Vec<AuditEntry>> {
        let dir = self.root.join("audit");
        if !dir.is_dir() {
            return Ok(vec![]);
        }
        let mut entries = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|x| x == "jsonl") {
                if let Ok(raw) = fs::read_to_string(entry.path()) {
                    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
                        if let Ok(a) = serde_json::from_str::<AuditEntry>(line) {
                            entries.push(a);
                        }
                    }
                }
            }
        }
        entries.sort_by_key(|a| std::cmp::Reverse(a.ts));
        entries.truncate(limit);
        Ok(entries)
    }

    async fn upsert_backport_queue(&self, item: &BackportQueueItem) -> Result<()> {
        let path = self.root.join("backport_queue/items.json");
        let mut items: HashMap<String, BackportQueueItem> = if path.exists() {
            read_json(&path)?
        } else {
            HashMap::new()
        };
        items.insert(item.id.to_string(), item.clone());
        Self::write_json(&path, &items)
    }

    async fn list_backport_queue(&self, repo: Option<&str>) -> Result<Vec<BackportQueueItem>> {
        let path = self.root.join("backport_queue/items.json");
        if !path.exists() {
            return Ok(vec![]);
        }
        let items: HashMap<String, BackportQueueItem> = read_json(&path)?;
        let mut list: Vec<_> = items
            .into_values()
            .filter(|i| repo.is_none_or(|r| i.repo == r))
            .collect();
        list.sort_by_key(|b| std::cmp::Reverse(b.created_at));
        Ok(list)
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
        let path = self
            .root
            .join("chat/sessions")
            .join(format!("{}.json", session.id));
        Self::write_json(&path, session)
    }

    async fn get_chat_session(&self, id: &Uuid) -> Result<Option<ChatSession>> {
        let path = self.root.join("chat/sessions").join(format!("{id}.json"));
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(read_json(&path)?))
    }

    async fn update_chat_session(&self, session: &ChatSession) -> Result<()> {
        let path = self
            .root
            .join("chat/sessions")
            .join(format!("{}.json", session.id));
        Self::write_json(&path, session)
    }

    async fn delete_chat_session(&self, id: &Uuid) -> Result<()> {
        let path = self.root.join("chat/sessions").join(format!("{id}.json"));
        if !path.exists() {
            return Err(CoworkerError::Store(format!("chat session {id} not found")));
        }
        fs::remove_file(&path)?;
        let msg_path = self.root.join("chat/messages").join(format!("{id}.jsonl"));
        if msg_path.exists() {
            fs::remove_file(&msg_path)?;
        }
        Ok(())
    }

    async fn append_chat_message(&self, msg: &ChatMessage) -> Result<()> {
        if msg.role == ChatRole::Harness {
            let path = self
                .root
                .join("chat/messages")
                .join(format!("{}.jsonl", msg.session_id));
            Self::append_or_replace_harness_jsonl(&path, msg)
        } else {
            let path = self
                .root
                .join("chat/messages")
                .join(format!("{}.jsonl", msg.session_id));
            Self::append_jsonl(&path, msg)
        }
    }

    async fn update_chat_message(&self, msg: &ChatMessage) -> Result<()> {
        let path = self
            .root
            .join("chat/messages")
            .join(format!("{}.jsonl", msg.session_id));
        if !path.exists() {
            return Err(CoworkerError::Store(format!(
                "chat message file missing for session {}",
                msg.session_id
            )));
        }
        let raw = fs::read_to_string(&path)?;
        let found = raw.lines().filter(|l| !l.trim().is_empty()).any(|line| {
            serde_json::from_str::<ChatMessage>(line)
                .ok()
                .is_some_and(|prev| prev.id == msg.id)
        });
        if !found {
            return Err(CoworkerError::Store(format!(
                "chat message {} not found",
                msg.id
            )));
        }
        // Append update; list_chat_messages applies last-wins by id.
        Self::append_jsonl(&path, msg)
    }

    async fn list_chat_messages(
        &self,
        session_id: &Uuid,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        let path = self
            .root
            .join("chat/messages")
            .join(format!("{session_id}.jsonl"));
        if !path.exists() {
            return Ok(vec![]);
        }
        let raw = fs::read_to_string(&path)?;
        let msgs = collapse_chat_messages_last_wins(
            raw.lines()
                .filter(|l| !l.trim().is_empty())
                .filter_map(|l| serde_json::from_str(l).ok()),
        );
        if msgs.len() > limit {
            Ok(msgs[msgs.len() - limit..].to_vec())
        } else {
            Ok(msgs)
        }
    }

    async fn truncate_chat_messages_from(
        &self,
        session_id: &Uuid,
        from_message_id: Uuid,
    ) -> Result<()> {
        let path = self
            .root
            .join("chat/messages")
            .join(format!("{session_id}.jsonl"));
        if !path.exists() {
            return Err(CoworkerError::Store(format!(
                "chat message {from_message_id} not found"
            )));
        }
        let raw = fs::read_to_string(&path)?;
        let mut msgs = collapse_chat_messages_last_wins(
            raw.lines()
                .filter(|l| !l.trim().is_empty())
                .filter_map(|l| serde_json::from_str(l).ok()),
        );
        let Some(idx) = msgs.iter().position(|m| m.id == from_message_id) else {
            return Err(CoworkerError::Store(format!(
                "chat message {from_message_id} not found"
            )));
        };
        msgs.truncate(idx);
        let mut out = msgs
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        fs::write(&path, out)?;
        Ok(())
    }

    async fn list_chat_sessions(&self, limit: usize) -> Result<Vec<ChatSession>> {
        let dir = self.root.join("chat/sessions");
        if !dir.exists() {
            return Ok(vec![]);
        }
        let mut sessions = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|x| x == "json") {
                if let Ok(s) = read_json::<ChatSession>(&entry.path()) {
                    sessions.push(s);
                }
            }
        }
        sessions.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        sessions.truncate(limit);
        Ok(sessions)
    }

    async fn put_tool_output(
        &self,
        session_id: &Uuid,
        tool_call_id: &str,
        body: &str,
    ) -> Result<String> {
        use crate::agent::tool_output_spill::{
            sanitize_call_id, spill_store_rel_path, TOOL_OUTPUTS_DIR,
        };
        let rel = spill_store_rel_path(session_id, tool_call_id);
        let abs = self.root.join(&rel);
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent)?;
        } else {
            fs::create_dir_all(self.root.join(TOOL_OUTPUTS_DIR))?;
        }
        let _ = sanitize_call_id(tool_call_id);
        fs::write(&abs, body)?;
        Ok(rel)
    }

    async fn get_tool_output(
        &self,
        session_id: &Uuid,
        tool_call_id: &str,
    ) -> Result<Option<String>> {
        use crate::agent::tool_output_spill::spill_store_rel_path;
        let abs = self
            .root
            .join(spill_store_rel_path(session_id, tool_call_id));
        if !abs.is_file() {
            return Ok(None);
        }
        Ok(Some(fs::read_to_string(abs)?))
    }

    async fn list_tool_outputs(&self) -> Result<Vec<(Uuid, String, String)>> {
        use crate::agent::tool_output_spill::TOOL_OUTPUTS_DIR;
        let dir = self.root.join(TOOL_OUTPUTS_DIR);
        if !dir.is_dir() {
            return Ok(vec![]);
        }
        let mut out = Vec::new();
        for session_entry in fs::read_dir(&dir)? {
            let session_entry = session_entry?;
            let session_path = session_entry.path();
            if !session_path.is_dir() {
                continue;
            }
            let Some(session_id) = session_path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| Uuid::parse_str(n).ok())
            else {
                continue;
            };
            for call_entry in fs::read_dir(&session_path)? {
                let call_entry = call_entry?;
                let call_path = call_entry.path();
                let call = call_path
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
                    .unwrap_or_default();
                if call.is_empty() {
                    continue;
                }
                let body = fs::read_to_string(&call_path)?;
                out.push((session_id, call, body));
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[tokio::test]
    async fn approval_history_lists_decided_recent_first() {
        use crate::store::{ApprovalKind, ApprovalStatus};

        let dir = tempfile::tempdir().unwrap();
        let store = JsonStore::open(dir.path().to_path_buf()).unwrap();
        let older = Approval {
            id: Uuid::new_v4(),
            kind: ApprovalKind::BashRun,
            repo: "acme/widget".into(),
            pr_number: None,
            run_id: None,
            target_branch: None,
            incident_id: None,
            description: "older".into(),
            status: ApprovalStatus::Pending,
            created_at: Utc::now() - chrono::Duration::hours(2),
            decided_at: None,
            decision_reason: None,
            comment_body: Some(r#"{"command":"ls"}"#.into()),
            issue_number: None,
            label: None,
        };
        let newer = Approval {
            id: Uuid::new_v4(),
            kind: ApprovalKind::WriteFile,
            repo: "acme/widget".into(),
            pr_number: None,
            run_id: None,
            target_branch: None,
            incident_id: None,
            description: "newer".into(),
            status: ApprovalStatus::Pending,
            created_at: Utc::now(),
            decided_at: None,
            decision_reason: None,
            comment_body: Some(r#"{"path":"a.txt","content":"x"}"#.into()),
            issue_number: None,
            label: None,
        };
        store.push_approval(&older).await.unwrap();
        store.push_approval(&newer).await.unwrap();
        store
            .decide_approval(&older.id, false, Some("not needed"))
            .await
            .unwrap();
        store.decide_approval(&newer.id, true, None).await.unwrap();

        let history = store.list_approval_history(10).await.unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].id, newer.id);
        assert_eq!(history[0].status, ApprovalStatus::Approved);
        assert_eq!(history[1].id, older.id);
        assert_eq!(history[1].status, ApprovalStatus::Denied);
        assert_eq!(history[1].decision_reason.as_deref(), Some("not needed"));
    }

    #[tokio::test]
    async fn delete_chat_session_removes_session_and_messages() {
        use crate::store::{ChatMessage, ChatRole};
        let dir = tempfile::tempdir().unwrap();
        let store = JsonStore::open(dir.path().to_path_buf()).unwrap();
        let session = store.create_chat_session(Some("bye"), None).await.unwrap();
        let sid = session.id;
        store
            .append_chat_message(&ChatMessage {
                id: Uuid::new_v4(),
                session_id: sid,
                role: ChatRole::User,
                content: "hello".into(),
                ts: Utc::now(),
                tool_name: None,
                tool_calls_json: None,
                tool_call_id: None,
                reasoning_original: None,
                parent_message_id: None,
                branch_index: None,
            })
            .await
            .unwrap();

        store.delete_chat_session(&sid).await.unwrap();
        assert!(store.get_chat_session(&sid).await.unwrap().is_none());
        assert!(store.list_chat_messages(&sid, 10).await.unwrap().is_empty());

        let missing = Uuid::new_v4();
        assert!(store.delete_chat_session(&missing).await.is_err());
    }

    #[tokio::test]
    async fn update_chat_message_appends_and_list_uses_last_wins() {
        use crate::store::{ChatMessage, ChatRole};
        let dir = tempfile::tempdir().unwrap();
        let store = JsonStore::open(dir.path().to_path_buf()).unwrap();
        let session = store.create_chat_session(Some("upd"), None).await.unwrap();
        let sid = session.id;
        let id = Uuid::new_v4();
        let mut msg = ChatMessage {
            id,
            session_id: sid,
            role: ChatRole::Assistant,
            content: "v1".into(),
            ts: Utc::now(),
            tool_name: None,
            tool_calls_json: None,
            tool_call_id: None,
            reasoning_original: None,
            parent_message_id: None,
            branch_index: None,
        };
        store.append_chat_message(&msg).await.unwrap();
        msg.content = "v2".into();
        store.update_chat_message(&msg).await.unwrap();

        let path = dir.path().join(format!("chat/messages/{sid}.jsonl"));
        let raw = fs::read_to_string(&path).unwrap();
        assert_eq!(raw.lines().filter(|l| !l.trim().is_empty()).count(), 2);

        let listed = store.list_chat_messages(&sid, 10).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].content, "v2");
    }
}
