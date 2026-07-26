//! Spill large tool outputs into the configured store backend.
//!
//! - **JSON store**: files under `{storage}/chat/tool-outputs/{session}/{call}.txt`
//! - **SQLite store**: rows in `chat_tool_outputs` (same logical path in transcripts)
//!
//! The LLM transcript keeps a head/tail preview + that path; `read_file` / `grep`
//! resolve it via the store when the path matches.

use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::agent::context::truncate_chars_head_tail;
use crate::config::{Config, StorageBackend};
use crate::store::Store;

/// Above this size, body is written to the store and replaced with a head/tail preview + pointer.
pub const INLINE_THRESHOLD_CHARS: usize = 8_000;

/// Max chars kept in the spill payload (hard cap).
pub const DISK_HARD_CAP_CHARS: usize = 512_000;

/// Directory / logical prefix (next to `chat/messages`).
pub const TOOL_OUTPUTS_DIR: &str = "chat/tool-outputs";

const PREVIEW_HEAD_CHARS: usize = 3_500;
const PREVIEW_TAIL_CHARS: usize = 3_500;

const SPILL_MARKER_PREFIX: &str = "[… ";
const SPILL_MARKER_MID: &str = " chars omitted — full output at ";
const SPILL_MARKER_SUFFIX: &str = " — use read_file / grep …]";

#[derive(Debug, Clone)]
pub struct SpillResult {
    /// Body to put in the LLM tool_result transcript.
    pub body_for_llm: String,
    /// Path shown to the model (store-relative or workspace-relative).
    pub path_rel: Option<String>,
    pub spilled: bool,
}

/// Data root for JSON store path, or parent of the SQLite db file.
pub fn storage_data_root(cfg: &Config) -> PathBuf {
    data_root_for_storage(cfg.storage.backend, &cfg.storage_path())
}

/// Resolve the directory that holds JSON `chat/messages` / `chat/tool-outputs`.
pub fn data_root_for_storage(backend: StorageBackend, storage_path: &Path) -> PathBuf {
    match backend {
        StorageBackend::Sqlite => storage_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        StorageBackend::Json => storage_path.to_path_buf(),
    }
}

pub fn sanitize_call_id(tool_call_id: &str) -> String {
    let trimmed = tool_call_id.trim();
    if trimmed.is_empty() {
        return Uuid::new_v4().to_string();
    }
    trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Store-relative path: `chat/tool-outputs/{session}/{call}.txt`.
pub fn spill_store_rel_path(session_id: &Uuid, tool_call_id: &str) -> String {
    let safe_id = sanitize_call_id(tool_call_id);
    format!("{TOOL_OUTPUTS_DIR}/{session_id}/{safe_id}.txt")
}

fn looks_like_spill_path(path: &str) -> bool {
    path.contains("chat/tool-outputs/") || path.contains(".coworker/tool-outputs/")
}

/// Parse `chat/tool-outputs/{session_uuid}/{call_id}.txt` from a path (any prefix).
pub fn parse_spill_ids(path: &str) -> Option<(Uuid, String)> {
    let marker = "chat/tool-outputs/";
    let idx = path.find(marker)?;
    let rest = &path[idx + marker.len()..];
    let mut parts = rest.split('/');
    let sid = Uuid::parse_str(parts.next()?.trim()).ok()?;
    let file = parts.next()?.trim();
    let call = file.strip_suffix(".txt").unwrap_or(file);
    if call.is_empty() {
        return None;
    }
    Some((sid, sanitize_call_id(call)))
}

/// Path shown in the transcript: prefer a workspace-relative file path when the
/// JSON spill file exists under the workspace; otherwise the stable store-relative path.
fn path_for_llm(workspace: &Path, store_rel: &str) -> String {
    let nested = workspace.join(".coworker/data").join(store_rel);
    if nested.is_file() {
        return format!(".coworker/data/{store_rel}").replace('\\', "/");
    }
    let direct = workspace.join(store_rel);
    if direct.is_file() {
        return store_rel.replace('\\', "/");
    }
    store_rel.replace('\\', "/")
}

/// If `full_body` exceeds [`INLINE_THRESHOLD_CHARS`], persist via [`Store`] and
/// return a head/tail preview with a pointer. Otherwise return the body unchanged.
pub async fn maybe_spill_tool_output(
    store: &dyn Store,
    workspace: &Path,
    session_id: &Uuid,
    tool_call_id: &str,
    full_body: &str,
) -> SpillResult {
    let char_count = full_body.chars().count();
    if char_count <= INLINE_THRESHOLD_CHARS {
        return SpillResult {
            body_for_llm: full_body.to_string(),
            path_rel: None,
            spilled: false,
        };
    }

    let (disk_body, disk_truncated) = if char_count > DISK_HARD_CAP_CHARS {
        (
            truncate_chars_head_tail(full_body, DISK_HARD_CAP_CHARS),
            true,
        )
    } else {
        (full_body.to_string(), false)
    };

    let mut file_body = disk_body;
    if disk_truncated {
        file_body.push_str(&format!(
            "\n\n[disk truncated — original {} chars, kept {}]",
            char_count, DISK_HARD_CAP_CHARS
        ));
    }

    let store_rel = match store
        .put_tool_output(session_id, tool_call_id, &file_body)
        .await
    {
        Ok(rel) => rel,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "tool output spill: store put failed; keeping full body inline"
            );
            return SpillResult {
                body_for_llm: full_body.to_string(),
                path_rel: None,
                spilled: false,
            };
        }
    };

    let path_for_model = path_for_llm(workspace, &store_rel);
    let omitted = char_count.saturating_sub(PREVIEW_HEAD_CHARS + PREVIEW_TAIL_CHARS);
    let preview = format_spill_preview(full_body, &path_for_model, omitted.max(1));
    SpillResult {
        body_for_llm: preview,
        path_rel: Some(path_for_model),
        spilled: true,
    }
}

fn format_spill_preview(full_body: &str, path_rel: &str, omitted: usize) -> String {
    let head: String = full_body.chars().take(PREVIEW_HEAD_CHARS).collect();
    let total = full_body.chars().count();
    let tail_start = total.saturating_sub(PREVIEW_TAIL_CHARS);
    let tail: String = full_body.chars().skip(tail_start).collect();
    format!(
        "{head}\n\n{SPILL_MARKER_PREFIX}{omitted}{SPILL_MARKER_MID}{path_rel}{SPILL_MARKER_SUFFIX}\n\n{tail}"
    )
}

/// True when a tool transcript already references a spill file.
pub fn is_spilled_tool_transcript(content: &str) -> bool {
    looks_like_spill_path(content)
        && (content.contains(SPILL_MARKER_MID) || content.contains("full output at "))
}

/// Extract spill path from a spilled transcript, if present.
pub fn spill_path_from_transcript(content: &str) -> Option<String> {
    if let Some(start) = content.find(SPILL_MARKER_MID) {
        let rest = &content[start + SPILL_MARKER_MID.len()..];
        if let Some(end) = rest.find(SPILL_MARKER_SUFFIX) {
            let path = rest[..end].trim();
            if looks_like_spill_path(path) {
                return Some(path.to_string());
            }
        }
    }
    const STUB: &str = "full output at ";
    let start = content.find(STUB)? + STUB.len();
    let rest = &content[start..];
    let end = rest
        .find(SPILL_MARKER_SUFFIX)
        .or_else(|| rest.find('\n'))
        .unwrap_or(rest.len());
    let path = rest[..end].trim();
    if looks_like_spill_path(path) {
        Some(path.to_string())
    } else {
        None
    }
}

/// Compact stub for context trim: keep exit/status lines + spill pointer.
pub fn spill_stub_for_compaction(content: &str) -> Option<String> {
    let path = spill_path_from_transcript(content)?;
    let mut keep = Vec::new();
    for line in content.lines().take(12) {
        let t = line.trim();
        if t.starts_with("exit:")
            || t.starts_with("cwd:")
            || t.starts_with("review:")
            || t.starts_with("status:")
            || t.starts_with("web_fetch:")
            || t.starts_with("command:")
            || t.starts_with("bash_run")
            || t.starts_with("python_run")
            || t.starts_with("tool_result(")
            || t.starts_with("tool_error(")
        {
            keep.push(t.to_string());
        }
    }
    let mut out = if keep.is_empty() {
        String::from("[spilled tool_result]")
    } else {
        keep.join("\n")
    };
    out.push_str(&format!(
        "\n{SPILL_MARKER_PREFIX}full output at {path}{SPILL_MARKER_SUFFIX}"
    ));
    Some(out)
}

/// Load spilled body from the store when `path` is a tool-output spill path.
pub async fn load_spill_body(
    store: &dyn Store,
    path: &str,
) -> crate::error::Result<Option<String>> {
    let Some((sid, call_id)) = parse_spill_ids(path) else {
        return Ok(None);
    };
    store.get_tool_output(&sid, &call_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::json::JsonStore;
    use crate::store::sqlite::SqliteStore;
    use tempfile::tempdir;

    #[tokio::test]
    async fn small_body_stays_inline() {
        let dir = tempdir().unwrap();
        let store = JsonStore::open(dir.path().to_path_buf()).unwrap();
        let sid = Uuid::new_v4();
        let r = maybe_spill_tool_output(&store, dir.path(), &sid, "call1", "hello").await;
        assert!(!r.spilled);
        assert_eq!(r.body_for_llm, "hello");
    }

    #[tokio::test]
    async fn json_store_spills_to_file() {
        let dir = tempdir().unwrap();
        let store = JsonStore::open(dir.path().to_path_buf()).unwrap();
        let sid = Uuid::new_v4();
        let body = format!("HEAD-{}\n{}", "A".repeat(5_000), "Z".repeat(5_000));
        let r = maybe_spill_tool_output(&store, dir.path(), &sid, "call-abc", &body).await;
        assert!(r.spilled);
        let path = r.path_rel.unwrap();
        assert!(path.contains("chat/tool-outputs/"));
        let loaded = store
            .get_tool_output(&sid, "call-abc")
            .await
            .unwrap()
            .expect("file body");
        assert!(loaded.contains("HEAD-"));
        assert!(dir
            .path()
            .join(&spill_store_rel_path(&sid, "call-abc"))
            .is_file());
    }

    #[tokio::test]
    async fn sqlite_store_spills_to_table() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("coworker.db");
        let store = SqliteStore::open(db, false).unwrap();
        let sid = Uuid::new_v4();
        let body = "X".repeat(10_000);
        let r = maybe_spill_tool_output(&store, dir.path(), &sid, "t1", &body).await;
        assert!(r.spilled);
        // Should not create a tool-outputs file tree for sqlite.
        assert!(!dir.path().join(TOOL_OUTPUTS_DIR).exists());
        let loaded = store.get_tool_output(&sid, "t1").await.unwrap().unwrap();
        assert_eq!(loaded.chars().count(), body.chars().count());
        assert!(parse_spill_ids(r.path_rel.as_deref().unwrap()).is_some());
    }

    #[test]
    fn parse_spill_ids_from_prefixed_path() {
        let sid = Uuid::new_v4();
        let p = format!(".coworker/data/chat/tool-outputs/{sid}/my_call.txt");
        let (got_sid, call) = parse_spill_ids(&p).unwrap();
        assert_eq!(got_sid, sid);
        assert_eq!(call, "my_call");
    }

    #[test]
    fn storage_data_root_helpers() {
        assert_eq!(
            data_root_for_storage(StorageBackend::Sqlite, Path::new("/tmp/foo/coworker.db")),
            PathBuf::from("/tmp/foo")
        );
        assert_eq!(
            data_root_for_storage(StorageBackend::Json, Path::new("/tmp/bar/data")),
            PathBuf::from("/tmp/bar/data")
        );
    }
}
