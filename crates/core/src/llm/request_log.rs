//! Per-request LLM audit log — one JSON line per HTTP call, appended to
//! `.coworker/data/logs/llm.jsonl`. Metadata only (model, timing, token usage,
//! error class); message contents are never written here.

use std::io::Write as _;
use std::path::PathBuf;

use serde::Serialize;

const LOG_REL_PATH: &str = ".coworker/data/logs/llm.jsonl";
/// Rotate to `llm.jsonl.1` (overwriting) past this size.
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct LlmRequestLog {
    /// `chat_tools` (streaming tool loop) or `chat_plain` (summaries, classify).
    pub kind: &'static str,
    pub model: String,
    pub duration_ms: u128,
    pub ok: bool,
    /// Redacted error text on failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// chars/4 estimate of the outgoing messages payload — calibration input
    /// for the estimator once real `usage` arrives from the server.
    pub est_prompt_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u32>,
    pub content_chars: usize,
    pub reasoning_chars: usize,
    pub tool_calls: usize,
}

#[derive(Serialize)]
struct LogLine<'a> {
    ts: String,
    #[serde(flatten)]
    entry: &'a LlmRequestLog,
}

/// Estimate prompt tokens from the serialized messages payload (chars/4).
pub fn estimate_prompt_tokens(messages: &serde_json::Value) -> u32 {
    let chars = serde_json::to_string(messages)
        .map(|s| s.len())
        .unwrap_or_default();
    (chars / 4).min(u32::MAX as usize) as u32
}

/// Parse OpenAI-style `usage` (`prompt_tokens` / `completion_tokens`).
pub fn parse_usage(usage: &serde_json::Value) -> (Option<u32>, Option<u32>) {
    let get = |key: &str| {
        usage
            .get(key)
            .and_then(|v| v.as_u64())
            .map(|n| n.min(u32::MAX as u64) as u32)
    };
    (get("prompt_tokens"), get("completion_tokens"))
}

pub fn log_llm_request(entry: &LlmRequestLog) {
    if let Err(e) = try_log_llm_request(entry) {
        tracing::debug!("llm request log write failed: {e}");
    }
}

fn try_log_llm_request(entry: &LlmRequestLog) -> std::io::Result<()> {
    let path = log_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_LOG_BYTES {
        let rotated = path.with_extension("jsonl.1");
        let _ = std::fs::rename(&path, rotated);
    }
    let line = LogLine {
        ts: chrono::Local::now().to_rfc3339(),
        entry,
    };
    let mut buf = serde_json::to_vec(&line)?;
    buf.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(&buf)
}

fn log_path() -> PathBuf {
    PathBuf::from(LOG_REL_PATH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_usage_reads_openai_fields() {
        let (p, c) = parse_usage(&serde_json::json!({
            "prompt_tokens": 123,
            "completion_tokens": 45,
            "total_tokens": 168,
        }));
        assert_eq!(p, Some(123));
        assert_eq!(c, Some(45));
        assert_eq!(parse_usage(&serde_json::json!({})), (None, None));
    }

    #[test]
    fn estimate_prompt_tokens_scales_with_chars() {
        let msgs = serde_json::json!([{ "role": "user", "content": "x".repeat(400) }]);
        let est = estimate_prompt_tokens(&msgs);
        assert!((100..=140).contains(&est), "est={est}");
    }

    #[test]
    fn log_line_serializes_without_none_fields() {
        let entry = LlmRequestLog {
            kind: "chat_tools",
            model: "m".into(),
            duration_ms: 12,
            ok: true,
            error: None,
            est_prompt_tokens: 10,
            prompt_tokens: None,
            completion_tokens: None,
            content_chars: 5,
            reasoning_chars: 0,
            tool_calls: 1,
        };
        let line = LogLine {
            ts: "2026-08-13T00:00:00+08:00".into(),
            entry: &entry,
        };
        let s = serde_json::to_string(&line).expect("serialize");
        let v: serde_json::Value = serde_json::from_str(&s).expect("parse");
        assert_eq!(v.get("kind").and_then(|k| k.as_str()), Some("chat_tools"));
        assert!(v.get("prompt_tokens").is_none());
        assert!(v.get("completion_tokens").is_none());
        assert!(v.get("error").is_none());
        assert!(v.get("est_prompt_tokens").is_some());
    }
}
