//! Pure tool-call argument normalization and fingerprinting for the chat loop.
//! Extracted from `chat_loop.rs` — no I/O, no async, no session state.

use serde_json::{json, Value};

use crate::agent::{bash_tool, python_tool, tool_catalog};

const MUTATING_TOOLS: &[&str] = &[];

pub(crate) fn is_mutating_tool(name: &str) -> bool {
    MUTATING_TOOLS.contains(&name)
}

fn autofill_repo_from_task(user_task: &str, tool_name: &str, tool_args: &mut Value) {
    if !tool_catalog::tool_accepts_repo(tool_name) {
        return;
    }
    let Some(map) = tool_args.as_object_mut() else {
        return;
    };
    let empty = map
        .get("repo")
        .and_then(|v| v.as_str())
        .is_none_or(|s| s.trim().is_empty());
    if !empty {
        return;
    }
    if let Some((repo, _)) = crate::agent::chat_discovery::extract_github_pr_link(user_task) {
        map.insert("repo".to_string(), json!(repo));
    }
}

fn autofill_pr_from_task(user_task: &str, tool_name: &str, tool_args: &mut Value) {
    if !tool_catalog::tool_accepts_pr_number(tool_name) {
        return;
    }
    let Some(map) = tool_args.as_object_mut() else {
        return;
    };
    if map.get("pr_number").is_some() || map.get("pr").is_some() {
        return;
    }
    let lower = user_task.to_ascii_lowercase();
    if let Some(pr) = crate::agent::chat_discovery::extract_pr_number_for_autofill(&lower) {
        map.insert("pr_number".to_string(), json!(pr));
    }
}

/// Normalize/coerce business tool args (direct call or nested under `tool_call`).
pub(crate) fn finalize_tool_args(tool_name: &str, tool_args: &mut Value, user_task: &str) {
    if tool_name == "tool_call" {
        if let Some(inner) = tool_args
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string)
        {
            if !tool_args.get("args").map(Value::is_object).unwrap_or(false) {
                tool_args["args"] = json!({});
            }
            if let Some(inner_args) = tool_args.get_mut("args") {
                finalize_tool_args_inner(&inner, inner_args, user_task);
            }
        }
        return;
    }
    finalize_tool_args_inner(tool_name, tool_args, user_task);
}

fn finalize_tool_args_inner(tool_name: &str, tool_args: &mut Value, user_task: &str) {
    coerce_numeric_tool_args(tool_name, tool_args);
    normalize_pr_tool_args(tool_name, tool_args);
    fill_default_diff_max_bytes(tool_name, tool_args);
    autofill_repo_from_task(user_task, tool_name, tool_args);
    autofill_pr_from_task(user_task, tool_name, tool_args);
    normalize_pr_tool_args(tool_name, tool_args);
}

fn fill_default_diff_max_bytes(tool_name: &str, tool_args: &mut Value) {
    if tool_name == "pr_get_diff" && tool_args.get("max_bytes").is_none() {
        let has_path = tool_args
            .get("path")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        tool_args["max_bytes"] = json!(if has_path { 64_000 } else { 48_000 });
    }
}

fn tool_arg_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(tool_arg_u64_from_value)
}

fn tool_arg_u64_from_value(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        .or_else(|| v.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
        .or_else(|| {
            v.as_f64()
                .filter(|n| n.is_finite() && n.fract() == 0.0 && *n >= 0.0)
                .map(|n| n as u64)
        })
}

/// Normalize PR-tool args so fingerprint / fill / fetched tracking agree (`pr` alias, trimmed repo).
pub(crate) fn normalize_pr_tool_args(tool_name: &str, tool_args: &mut Value) {
    let Some(map) = tool_args.as_object_mut() else {
        return;
    };
    if tool_requires_pr_number(tool_name) {
        if map.get("pr_number").is_none() {
            if let Some(n) = map.get("pr").and_then(tool_arg_u64_from_value) {
                map.insert("pr_number".to_string(), json!(n));
            }
        }
        map.remove("pr");
        if let Some(n) = map.get("pr_number").and_then(tool_arg_u64_from_value) {
            map.insert("pr_number".to_string(), json!(n));
        }
    }
    if let Some(Value::String(repo)) = map.get_mut("repo") {
        *repo = sanitize_repo_string(repo);
    }
}

/// Strip display-style prefixes the model sometimes copies (`repo=owner/name`).
pub fn sanitize_repo_string(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if let Some(rest) = s.strip_prefix("repo=") {
        s = rest.trim().to_string();
    } else if let Some(rest) = s.strip_prefix("repo = ") {
        s = rest.trim().to_string();
    }
    if let Some(slug) = crate::agent::chat_discovery::extract_github_repo_slug(&s) {
        return slug;
    }
    if s.ends_with(".git") {
        s.truncate(s.len() - 4);
    }
    s
}

fn normalized_pr_number(tool_args: &Value) -> Option<u32> {
    tool_arg_u64(tool_args, "pr_number").map(|n| n as u32)
}

fn coerce_numeric_tool_args(tool_name: &str, tool_args: &mut Value) {
    if tool_requires_pr_number(tool_name) {
        if let Some(n) = tool_arg_u64(tool_args, "pr_number") {
            tool_args["pr_number"] = json!(n);
        }
    }
    if matches!(
        tool_name,
        "ci_get_run_summary"
            | "ci_get_failed_logs"
            | "ci_rerun_workflow"
            | "ci_failure_fingerprint"
    ) {
        if let Some(v) = tool_args.get("run_id") {
            if let Some(n) = v.as_i64() {
                tool_args["run_id"] = json!(n);
            } else if let Some(s) = v.as_str().and_then(|s| s.trim().parse::<i64>().ok()) {
                tool_args["run_id"] = json!(s);
            }
        }
    }
    if tool_name == "ci_compare_runs" {
        for key in ["run_id_a", "run_id_b"] {
            if let Some(v) = tool_args.get(key) {
                if let Some(n) = v.as_i64() {
                    tool_args[key] = json!(n);
                } else if let Some(s) = v.as_str().and_then(|s| s.trim().parse::<i64>().ok()) {
                    tool_args[key] = json!(s);
                }
            }
        }
    }
}

pub(crate) fn normalize_model_tool_args(tool_name: &str, tool_args: &mut Value) {
    if tool_name == "tool_call" {
        normalize_meta_tool_call_args(tool_args);
    } else {
        crate::llm::chat::flatten_tool_args(tool_args);
        if tool_name == "write_file" {
            normalize_write_file_args(tool_args);
        }
    }
}

/// Models sometimes pass edit_file's `new_string` to write_file.
fn normalize_write_file_args(tool_args: &mut Value) {
    let Some(map) = tool_args.as_object_mut() else {
        return;
    };
    let has_content = map
        .get("content")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if has_content {
        return;
    }
    if let Some(ns) = map
        .get("new_string")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        map.insert("content".to_string(), Value::String(ns.to_string()));
    }
}

fn parse_stringified_json_arg(value: &mut Value) {
    while let Some(s) = value.as_str() {
        let trimmed = s.trim();
        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
            break;
        };
        *value = parsed;
    }
}

fn normalize_meta_tool_call_args(tool_args: &mut Value) {
    parse_stringified_json_arg(tool_args);
    let Some(map) = tool_args.as_object_mut() else {
        return;
    };

    let mut target_args = serde_json::Map::new();
    for key in ["params", "parameters"] {
        if let Some(mut value) = map.remove(key) {
            parse_stringified_json_arg(&mut value);
            if let Some(src) = value.as_object() {
                for (k, v) in src {
                    target_args.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
    }

    let loose_keys: Vec<String> = map
        .keys()
        .filter(|key| !matches!(key.as_str(), "name" | "args"))
        .cloned()
        .collect();
    for key in loose_keys {
        if let Some(value) = map.remove(&key) {
            if !value.is_null() {
                target_args.entry(key).or_insert(value);
            }
        }
    }

    if let Some(args) = map.get_mut("args") {
        parse_stringified_json_arg(args);
    }
    if !target_args.is_empty() {
        let args = map
            .entry("args".to_string())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(dst) = args.as_object_mut() {
            for (key, value) in target_args {
                dst.entry(key).or_insert(value);
            }
        }
    }
}

fn tool_requires_pr_number(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "pr_get_overview"
            | "pr_get_status"
            | "pr_get_merge_blockers"
            | "pr_list_changed_files"
            | "pr_get_diff"
            | "ci_analyze_pr_failures"
    )
}

/// Live GitHub/CI reads can go stale; always execute fresh instead of replaying cache.
pub(crate) fn tool_allows_repeat_fetch(tool_name: &str) -> bool {
    !is_mutating_tool(tool_name) && tool_requires_pr_number(tool_name)
}

pub(crate) fn tool_call_fingerprint(tool_name: &str, tool_args: &Value) -> String {
    if let Some(semantic) = semantic_tool_fingerprint(tool_name, tool_args) {
        return semantic;
    }
    format!("{tool_name}:{}", canonical_tool_args(tool_args))
}

fn semantic_tool_fingerprint(tool_name: &str, tool_args: &Value) -> Option<String> {
    if tool_name == python_tool::PYTHON_RUN_TOOL {
        let code = tool_args
            .get("code")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        return Some(format!(
            "python_run:code={}",
            normalize_python_fingerprint(code)
        ));
    }
    if tool_name == bash_tool::BASH_RUN_TOOL {
        let command = tool_args
            .get("command")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        return Some(format!(
            "bash_run:command={}",
            normalize_bash_fingerprint(command)
        ));
    }
    if !tool_requires_pr_number(tool_name) {
        return None;
    }
    let repo = tool_args
        .get("repo")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let pr = normalized_pr_number(tool_args)?;
    if tool_name == "pr_get_diff" {
        if let Some(path) = tool_args
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(format!(
                "{tool_name}:repo={repo},pr_number={pr},path={path}"
            ));
        }
    }
    Some(format!("{tool_name}:repo={repo},pr_number={pr}"))
}

pub(crate) fn canonical_tool_args(value: &Value) -> String {
    let Some(map) = value.as_object() else {
        return value.to_string();
    };
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys.into_iter()
        .filter_map(|key| {
            let val = &map[key];
            if val.is_null() {
                return None;
            }
            Some(format!("{key}={}", canonical_arg_value(val)))
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn canonical_arg_value(value: &Value) -> String {
    match value {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Array(items) => items
            .iter()
            .map(canonical_arg_value)
            .collect::<Vec<_>>()
            .join("|"),
        Value::Object(_) => canonical_tool_args(value),
        _ => value.to_string(),
    }
}

fn normalize_python_fingerprint(code: &str) -> String {
    code.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize_bash_fingerprint(command: &str) -> String {
    command
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
