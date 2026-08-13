use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use crate::config::StorageBackend;
use crate::error::{CoworkerError, Result};
use crate::store::{Approval, AuditEntry};

use super::json::JsonStore;
use super::sqlite::SqliteStore;

#[derive(Debug, Clone)]
pub struct CompactOptions {
    pub audit_days: u32,
    /// When true, count what would be pruned but do not delete anything.
    pub dry_run: bool,
    /// Run SQLite VACUUM / incremental_vacuum after deletes.
    pub vacuum: bool,
    /// Prune decided approvals older than N days (`approvals/history.jsonl` or sqlite rows).
    pub approval_history_days: u32,
    /// Remove tool-output files/rows whose session no longer exists.
    pub prune_orphan_tool_outputs: bool,
}

impl Default for CompactOptions {
    fn default() -> Self {
        Self {
            audit_days: 90,
            dry_run: false,
            vacuum: true,
            approval_history_days: 90,
            prune_orphan_tool_outputs: true,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CompactStats {
    pub audit_entries_removed: u32,
    pub audit_files_removed: u32,
    /// Legacy digest / PR snapshot / triage transcript files removed.
    pub legacy_artifacts_removed: u32,
    /// Legacy batch-workflow run files/rows removed from older stores.
    pub legacy_workflow_runs_removed: u32,
    pub approval_history_removed: u32,
    pub orphan_tool_outputs_removed: u32,
    pub vacuum_ran: bool,
}

pub fn compact(
    backend: StorageBackend,
    path: PathBuf,
    wal: bool,
    opts: &CompactOptions,
) -> Result<CompactStats> {
    match backend {
        StorageBackend::Json => compact_json(&path, opts),
        StorageBackend::Sqlite => compact_sqlite(&path, wal, opts),
    }
}

pub fn compact_json(root: &Path, opts: &CompactOptions) -> Result<CompactStats> {
    if !root.is_dir() {
        return Err(CoworkerError::Store(format!(
            "json store not found: {}",
            root.display()
        )));
    }
    let _ = JsonStore::open(root.to_path_buf())?;
    let (audit_entries_removed, audit_files_removed) =
        prune_json_audit(root, opts.audit_days, opts.dry_run)?;
    let approval_history_removed =
        prune_json_approval_history(root, opts.approval_history_days, opts.dry_run)?;
    let orphan_tool_outputs_removed = if opts.prune_orphan_tool_outputs {
        prune_json_orphan_tool_outputs(root, opts.dry_run)?
    } else {
        0
    };
    let _ = dedupe_json_chat_messages(root, opts.dry_run)?;
    Ok(CompactStats {
        audit_entries_removed,
        audit_files_removed,
        legacy_artifacts_removed: purge_json_legacy_artifacts(root, opts.dry_run)?,
        legacy_workflow_runs_removed: purge_json_workflow_runs(root, opts.dry_run)?,
        approval_history_removed,
        orphan_tool_outputs_removed,
        vacuum_ran: false,
    })
}

pub fn compact_sqlite(path: &Path, wal: bool, opts: &CompactOptions) -> Result<CompactStats> {
    if !path.is_file() {
        return Err(CoworkerError::Store(format!(
            "sqlite store not found: {}",
            path.display()
        )));
    }
    let store = SqliteStore::open(path.to_path_buf(), wal)?;
    let audit_entries_removed = prune_sqlite_audit(&store, opts.audit_days, opts.dry_run)?;
    let legacy_artifacts_removed = purge_sqlite_legacy_artifacts(&store, opts.dry_run)?;
    let legacy_workflow_runs_removed = purge_sqlite_workflow_runs(&store, opts.dry_run)?;
    let approval_history_removed =
        prune_sqlite_approval_history(&store, opts.approval_history_days, opts.dry_run)?;
    let orphan_tool_outputs_removed = if opts.prune_orphan_tool_outputs {
        prune_sqlite_orphan_tool_outputs(&store, opts.dry_run)?
    } else {
        0
    };
    let deleted = audit_entries_removed
        + legacy_artifacts_removed
        + legacy_workflow_runs_removed
        + approval_history_removed
        + orphan_tool_outputs_removed;
    let vacuum_ran = if opts.vacuum && !opts.dry_run && deleted > 0 {
        vacuum_sqlite(&store)?;
        true
    } else {
        false
    };
    Ok(CompactStats {
        audit_entries_removed,
        audit_files_removed: 0,
        legacy_artifacts_removed,
        legacy_workflow_runs_removed,
        approval_history_removed,
        orphan_tool_outputs_removed,
        vacuum_ran,
    })
}

fn audit_cutoff(days: u32) -> DateTime<Utc> {
    Utc::now() - Duration::days(i64::from(days))
}

fn approval_timestamp(item: &Approval) -> DateTime<Utc> {
    item.decided_at.unwrap_or(item.created_at)
}

fn prune_json_audit(root: &Path, audit_days: u32, dry_run: bool) -> Result<(u32, u32)> {
    let dir = root.join("audit");
    if !dir.is_dir() {
        return Ok((0, 0));
    }
    let cutoff = audit_cutoff(audit_days);
    let mut removed = 0u32;
    let mut files_removed = 0u32;
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let raw = fs::read_to_string(&path)?;
        let mut kept = Vec::new();
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str::<AuditEntry>(line) {
                Ok(entry) if entry.ts >= cutoff => kept.push(line.to_string()),
                Ok(_) => removed += 1,
                Err(_) => kept.push(line.to_string()),
            }
        }
        if kept.is_empty() {
            files_removed += 1;
            if !dry_run {
                fs::remove_file(&path)?;
            }
        } else if !dry_run {
            let mut out = kept.join("\n");
            out.push('\n');
            fs::write(&path, out)?;
        }
    }
    Ok((removed, files_removed))
}

fn prune_json_approval_history(root: &Path, days: u32, dry_run: bool) -> Result<u32> {
    let path = root.join("approvals/history.jsonl");
    if !path.is_file() {
        return Ok(0);
    }
    let cutoff = audit_cutoff(days);
    let raw = fs::read_to_string(&path)?;
    let mut kept = Vec::new();
    let mut removed = 0u32;
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str::<Approval>(line) {
            Ok(item) if approval_timestamp(&item) >= cutoff => kept.push(line.to_string()),
            Ok(_) => removed += 1,
            Err(_) => kept.push(line.to_string()),
        }
    }
    if !dry_run {
        if kept.is_empty() {
            fs::remove_file(&path)?;
        } else {
            let mut out = kept.join("\n");
            out.push('\n');
            fs::write(&path, out)?;
        }
    }
    Ok(removed)
}

fn json_session_ids(root: &Path) -> Result<HashSet<Uuid>> {
    let dir = root.join("chat/sessions");
    if !dir.is_dir() {
        return Ok(HashSet::new());
    }
    let mut ids = HashSet::new();
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "json") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if let Ok(id) = Uuid::parse_str(stem) {
                    ids.insert(id);
                }
            }
        }
    }
    Ok(ids)
}

fn prune_json_orphan_tool_outputs(root: &Path, dry_run: bool) -> Result<u32> {
    use crate::agent::tool_output_spill::TOOL_OUTPUTS_DIR;

    let dir = root.join(TOOL_OUTPUTS_DIR);
    if !dir.is_dir() {
        return Ok(0);
    }
    let session_ids = json_session_ids(root)?;
    let mut removed = 0u32;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let session_path = entry.path();
        if !session_path.is_dir() {
            if session_path.is_file() {
                removed += 1;
                if !dry_run {
                    fs::remove_file(&session_path)?;
                }
            }
            continue;
        }
        let Some(name) = session_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(session_id) = Uuid::parse_str(name) else {
            removed += count_path_tree(&session_path)?;
            if !dry_run {
                fs::remove_dir_all(&session_path)?;
            }
            continue;
        };
        if session_ids.contains(&session_id) {
            continue;
        }
        removed += count_path_tree(&session_path)?;
        if !dry_run {
            fs::remove_dir_all(&session_path)?;
        }
    }
    Ok(removed)
}

/// Rewrite chat message jsonl files so duplicate ids collapse to last-wins.
fn dedupe_json_chat_messages(root: &Path, dry_run: bool) -> Result<u32> {
    use crate::store::json::collapse_chat_messages_last_wins;
    use crate::store::ChatMessage;

    let dir = root.join("chat/messages");
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut removed = 0u32;
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let raw = fs::read_to_string(&path)?;
        let rows: Vec<ChatMessage> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let collapsed = collapse_chat_messages_last_wins(rows.iter().cloned());
        let dropped = rows.len().saturating_sub(collapsed.len()) as u32;
        if dropped == 0 {
            continue;
        }
        removed += dropped;
        if !dry_run {
            let mut out = String::new();
            for msg in &collapsed {
                out.push_str(&serde_json::to_string(msg)?);
                out.push('\n');
            }
            fs::write(&path, out)?;
        }
    }
    Ok(removed)
}

fn count_path_tree(path: &Path) -> Result<u32> {
    if path.is_file() {
        return Ok(1);
    }
    if !path.is_dir() {
        return Ok(0);
    }
    let mut n = 0u32;
    for entry in fs::read_dir(path)? {
        n += count_path_tree(&entry?.path())?;
    }
    Ok(n)
}

fn purge_json_legacy_artifacts(root: &Path, dry_run: bool) -> Result<u32> {
    let mut removed = 0u32;
    for sub in ["digests", "pr_snapshots", "transcripts"] {
        let dir = root.join(sub);
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_file() {
                removed += 1;
                if !dry_run {
                    fs::remove_file(path)?;
                }
            }
        }
        if !dry_run {
            let _ = fs::remove_dir(&dir);
        }
    }
    Ok(removed)
}

/// Remove legacy `workflow_runs/*.json` left from pre-3.0 batch workflows.
fn purge_json_workflow_runs(root: &Path, dry_run: bool) -> Result<u32> {
    let dir = root.join("workflow_runs");
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut removed = 0u32;
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        removed += 1;
        if !dry_run {
            fs::remove_file(path)?;
        }
    }
    if removed > 0 && !dry_run {
        let _ = fs::remove_dir(&dir);
    }
    Ok(removed)
}

fn prune_sqlite_audit(store: &SqliteStore, audit_days: u32, dry_run: bool) -> Result<u32> {
    let cutoff = audit_cutoff(audit_days).to_rfc3339();
    store.with_conn(|conn| {
        if dry_run {
            let n: i64 = conn.query_row(
                "SELECT COUNT(*) FROM audit_log WHERE ts < ?1",
                [&cutoff],
                |row| row.get(0),
            )?;
            return Ok(n as u32);
        }
        let n = conn.execute("DELETE FROM audit_log WHERE ts < ?1", [&cutoff])?;
        Ok(n as u32)
    })
}

fn prune_sqlite_approval_history(store: &SqliteStore, days: u32, dry_run: bool) -> Result<u32> {
    let cutoff = audit_cutoff(days);
    store.with_conn(|conn| {
        let mut stmt =
            conn.prepare("SELECT id, payload_json FROM approvals WHERE status != 'pending'")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut to_delete = Vec::new();
        for row in rows {
            let (id, payload) = row?;
            let item: Approval = match serde_json::from_str(&payload) {
                Ok(item) => item,
                Err(_) => continue,
            };
            if approval_timestamp(&item) < cutoff {
                to_delete.push(id);
            }
        }
        if dry_run {
            return Ok(to_delete.len() as u32);
        }
        let mut removed = 0u32;
        for id in to_delete {
            removed += conn.execute("DELETE FROM approvals WHERE id = ?1", [id])? as u32;
        }
        Ok(removed)
    })
}

fn prune_sqlite_orphan_tool_outputs(store: &SqliteStore, dry_run: bool) -> Result<u32> {
    store.with_conn(|conn| {
        if dry_run {
            let n: i64 = conn.query_row(
                "SELECT COUNT(*) FROM chat_tool_outputs
                 WHERE session_id NOT IN (SELECT id FROM chat_sessions)",
                [],
                |row| row.get(0),
            )?;
            return Ok(n as u32);
        }
        let n = conn.execute(
            "DELETE FROM chat_tool_outputs
             WHERE session_id NOT IN (SELECT id FROM chat_sessions)",
            [],
        )?;
        Ok(n as u32)
    })
}

fn vacuum_sqlite(store: &SqliteStore) -> Result<()> {
    store.with_conn(|conn| {
        // incremental_vacuum is a no-op unless auto_vacuum=INCREMENTAL; VACUUM always reclaims.
        let _ = conn.execute_batch("PRAGMA incremental_vacuum; VACUUM;");
        Ok(())
    })
}

fn purge_sqlite_legacy_artifacts(store: &SqliteStore, dry_run: bool) -> Result<u32> {
    store.with_conn(|conn| {
        let mut total = 0u32;
        for table in ["digests", "pr_snapshots", "transcripts"] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            if exists == 0 {
                continue;
            }
            if dry_run {
                let n: i64 =
                    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                        row.get(0)
                    })?;
                total += n as u32;
            } else {
                let n = conn.execute(&format!("DELETE FROM {table}"), [])?;
                total += n as u32;
            }
        }
        Ok(total)
    })
}

fn purge_sqlite_workflow_runs(store: &SqliteStore, dry_run: bool) -> Result<u32> {
    store.with_conn(|conn| {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='workflow_runs'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if exists == 0 {
            return Ok(0);
        }
        if dry_run {
            let n: i64 =
                conn.query_row("SELECT COUNT(*) FROM workflow_runs", [], |row| row.get(0))?;
            return Ok(n as u32);
        }
        let n = conn.execute("DELETE FROM workflow_runs", [])?;
        Ok(n as u32)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ApprovalKind, ApprovalStatus};
    use chrono::NaiveDate;
    use std::fs::File;
    use std::io::Write;

    fn write_json(path: &Path, value: &impl serde::Serialize) {
        let f = File::create(path).unwrap();
        serde_json::to_writer_pretty(f, value).unwrap();
    }

    fn default_opts() -> CompactOptions {
        CompactOptions::default()
    }

    #[test]
    fn json_compact_prunes_audit_and_legacy_artifacts() {
        let root = tempfile::tempdir().unwrap();
        JsonStore::open(root.path().to_path_buf()).unwrap();
        let old = audit_cutoff(90) - Duration::days(1);
        let audit_path = root.path().join("audit/2024-01.jsonl");
        fs::create_dir_all(audit_path.parent().unwrap()).unwrap();
        let mut f = File::create(&audit_path).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::to_string(&AuditEntry {
                id: uuid::Uuid::new_v4(),
                ts: old,
                level: "info".into(),
                event: "old".into(),
                message: "stale".into(),
            })
            .unwrap()
        )
        .unwrap();

        fs::create_dir_all(root.path().join("digests")).unwrap();
        for i in 0..3 {
            let date = NaiveDate::from_ymd_opt(2024, 1, i + 1).unwrap();
            write_json(
                &root.path().join(format!("digests/{date}.json")),
                &serde_json::json!({"id": uuid::Uuid::new_v4(), "date": date.to_string()}),
            );
        }

        let stats = compact_json(
            root.path(),
            &CompactOptions {
                audit_days: 90,
                dry_run: false,
                ..default_opts()
            },
        )
        .unwrap();
        assert!(stats.audit_entries_removed >= 1);
        assert_eq!(stats.legacy_artifacts_removed, 3);
        assert!(!root.path().join("digests").exists());
    }

    #[test]
    fn json_compact_prunes_approval_history_and_orphan_tool_outputs() {
        let root = tempfile::tempdir().unwrap();
        JsonStore::open(root.path().to_path_buf()).unwrap();
        let live_session = Uuid::new_v4();
        let dead_session = Uuid::new_v4();
        write_json(
            &root
                .path()
                .join(format!("chat/sessions/{live_session}.json")),
            &serde_json::json!({"id": live_session, "title": "live"}),
        );

        let history_path = root.path().join("approvals/history.jsonl");
        let old = audit_cutoff(30) - Duration::days(1);
        let recent = Utc::now();
        for (ts, label) in [(old, "stale"), (recent, "fresh")] {
            let item = Approval {
                id: Uuid::new_v4(),
                kind: ApprovalKind::BashRun,
                repo: "/workspace".into(),
                pr_number: None,
                run_id: None,
                target_branch: None,
                incident_id: None,
                description: label.into(),
                status: ApprovalStatus::Denied,
                created_at: ts,
                decided_at: Some(ts),
                decision_reason: None,
                comment_body: None,
                issue_number: None,
                label: None,
            };
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&history_path)
                .unwrap();
            writeln!(f, "{}", serde_json::to_string(&item).unwrap()).unwrap();
        }

        let tool_root = root.path().join("chat/tool-outputs");
        fs::create_dir_all(tool_root.join(dead_session.to_string())).unwrap();
        fs::write(
            tool_root.join(format!("{}/call_a.txt", dead_session)),
            "orphan",
        )
        .unwrap();
        fs::create_dir_all(tool_root.join(live_session.to_string())).unwrap();
        fs::write(
            tool_root.join(format!("{}/call_b.txt", live_session)),
            "keep",
        )
        .unwrap();

        let stats = compact_json(
            root.path(),
            &CompactOptions {
                approval_history_days: 30,
                dry_run: false,
                ..default_opts()
            },
        )
        .unwrap();
        assert_eq!(stats.approval_history_removed, 1);
        assert_eq!(stats.orphan_tool_outputs_removed, 1);
        assert!(tool_root.join(dead_session.to_string()).exists() == false);
        assert!(tool_root.join(live_session.to_string()).exists());
        let kept = fs::read_to_string(&history_path).unwrap();
        assert!(kept.contains("fresh"));
        assert!(!kept.contains("stale"));
    }

    #[test]
    fn sqlite_compact_prunes_approval_history_orphans_and_vacuums() {
        use rusqlite::params;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        let store = SqliteStore::open(db.clone(), false).unwrap();
        let live_session = Uuid::new_v4();
        let dead_session = Uuid::new_v4();
        let stale = Approval {
            id: Uuid::new_v4(),
            kind: ApprovalKind::BashRun,
            repo: "/workspace".into(),
            pr_number: None,
            run_id: None,
            target_branch: None,
            incident_id: None,
            description: "stale".into(),
            status: ApprovalStatus::Denied,
            created_at: audit_cutoff(30) - Duration::days(1),
            decided_at: Some(audit_cutoff(30) - Duration::days(1)),
            decision_reason: None,
            comment_body: None,
            issue_number: None,
            label: None,
        };
        let fresh = Approval {
            id: Uuid::new_v4(),
            kind: ApprovalKind::BashRun,
            repo: "/workspace".into(),
            pr_number: None,
            run_id: None,
            target_branch: None,
            incident_id: None,
            description: "fresh".into(),
            status: ApprovalStatus::Approved,
            created_at: Utc::now(),
            decided_at: Some(Utc::now()),
            decision_reason: None,
            comment_body: None,
            issue_number: None,
            label: None,
        };
        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO chat_sessions (id, payload_json) VALUES (?1, ?2)",
                    params![live_session.to_string(), r#"{"id":"x"}"#],
                )?;
                conn.execute(
                    "INSERT INTO chat_tool_outputs (session_id, tool_call_id, body, created_at)
                     VALUES (?1, 'a', 'orphan', '2024-01-01T00:00:00Z'),
                            (?2, 'b', 'keep', '2024-01-01T00:00:00Z')",
                    params![dead_session.to_string(), live_session.to_string()],
                )?;
                conn.execute(
                    "INSERT INTO approvals (id, payload_json, status) VALUES (?1, ?2, 'denied')",
                    params![stale.id.to_string(), serde_json::to_string(&stale)?],
                )?;
                conn.execute(
                    "INSERT INTO approvals (id, payload_json, status) VALUES (?1, ?2, 'approved')",
                    params![fresh.id.to_string(), serde_json::to_string(&fresh)?],
                )?;
                Ok(())
            })
            .unwrap();

        let stats = compact_sqlite(
            &db,
            false,
            &CompactOptions {
                approval_history_days: 30,
                dry_run: false,
                vacuum: true,
                ..default_opts()
            },
        )
        .unwrap();
        assert_eq!(stats.approval_history_removed, 1);
        assert_eq!(stats.orphan_tool_outputs_removed, 1);
        assert!(stats.vacuum_ran);

        store
            .with_conn(|conn| {
                let history: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM approvals WHERE status != 'pending'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(history, 1);
                let orphans: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM chat_tool_outputs
                     WHERE session_id NOT IN (SELECT id FROM chat_sessions)",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(orphans, 0);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn compact_dry_run_counts_without_deleting() {
        let root = tempfile::tempdir().unwrap();
        JsonStore::open(root.path().to_path_buf()).unwrap();
        let dead_session = Uuid::new_v4();
        fs::create_dir_all(
            root.path()
                .join(format!("chat/tool-outputs/{dead_session}")),
        )
        .unwrap();
        fs::write(
            root.path()
                .join(format!("chat/tool-outputs/{dead_session}/x.txt")),
            "x",
        )
        .unwrap();

        let stats = compact_json(
            root.path(),
            &CompactOptions {
                dry_run: true,
                ..default_opts()
            },
        )
        .unwrap();
        assert_eq!(stats.orphan_tool_outputs_removed, 1);
        assert!(root
            .path()
            .join(format!("chat/tool-outputs/{dead_session}/x.txt"))
            .exists());
    }
}
