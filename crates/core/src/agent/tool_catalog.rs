//! Chat tool catalog: JSON schemas, contract hints, and fuzzy name suggestions.

use std::borrow::Cow;
use std::collections::HashSet;

use crate::agent::bash_tool::{self, BASH_RUN_TOOL};
use crate::agent::file_tools;
use crate::agent::harness_errors::{
    bash_exit_failure_envelope, bash_validation_envelope, classify_github_error_code,
    file_tool_failure_envelope, generic_tool_failure_envelope, ErrorEnvelope,
};
use crate::agent::harness_tools;
use crate::config::ChatToolMode;

use serde_json::Value;

#[derive(Debug, Clone, Copy)]
pub struct ToolSpec {
    pub name: &'static str,
    pub blurb: &'static str,
    pub required: &'static [&'static str],
    pub optional: &'static [&'static str],
}

const META_TOOLS: &[&str] = &[
    "tool_list",
    "tool_list_category",
    "tool_search",
    "tool_describe",
    "tool_call",
    "skill_load",
];

/// Minimal native schemas at chat cold start (lazy/auto). Everything else warms on demand.
const PRELOAD_NATIVE_TOOLS: &[&str] = &[
    "skill_load",
    "tool_search",
    "tool_call",
    "ask_user",
    "read_file",
    "grep",
    "glob",
    "bash_run",
    "python_run",
    "edit_file",
    "write_file",
    "web_fetch",
];
const MUTATING_TOOLS: &[&str] = &[];

/// Read-only + meta tools the chat harness may route.
const TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "ask_user",
        blurb: "Pause and ask the user; pass options[] for choices plus free-text custom answer",
        required: &["question"],
        optional: &["options", "context"],
    },
    ToolSpec {
        name: "bash_run",
        blurb: "Run a shell command or short script after LLM safety review (no-approval path; prefer single-line for simple ops)",
        required: &["command"],
        optional: &["cwd", "timeout_secs"],
    },
    ToolSpec {
        name: "python_run",
        blurb: "Run a Python snippet after built-in LLM safety review (no-approval path)",
        required: &["code"],
        optional: &["cwd"],
    },
    ToolSpec {
        name: "web_fetch",
        blurb: "Fetch URL or local HTML — HTTP by default; pass browser:true for headless Chromium (JS/anti-bot)",
        required: &["url"],
        optional: &["mode", "max_chars", "browser"],
    },
    ToolSpec {
        name: "read_file",
        blurb: "Read file lines under chat.workspace (path + optional line range)",
        required: &["path"],
        optional: &["start_line", "max_lines"],
    },
    ToolSpec {
        name: "grep",
        blurb: "Search file contents with ripgrep under workspace path",
        required: &["pattern"],
        optional: &["path"],
    },
    ToolSpec {
        name: "glob",
        blurb: "Find files by glob pattern under workspace path",
        required: &["pattern"],
        optional: &["path"],
    },
    ToolSpec {
        name: "edit_file",
        blurb: "Replace old_string with new_string; unique match unless replace_all (LLM safety review)",
        required: &["path", "old_string", "new_string"],
        optional: &["replace_all"],
    },
    ToolSpec {
        name: "write_file",
        blurb: "Create or overwrite UTF-8 text file; preserves line endings on overwrite (LLM safety review)",
        required: &["path", "content"],
        optional: &["create_only"],
    },
    ToolSpec {
        name: "tool_list",
        blurb: "Lazy discovery: list all remote tools (prefer tool_search)",
        required: &[],
        optional: &[],
    },
    ToolSpec {
        name: "tool_list_category",
        blurb: "Lazy discovery: list tools in one category",
        required: &["category"],
        optional: &[],
    },
    ToolSpec {
        name: "tool_search",
        blurb: "Lazy discovery: search tools by keyword",
        required: &["query"],
        optional: &["limit"],
    },
    ToolSpec {
        name: "tool_describe",
        blurb: "Lazy discovery: optional full schema for one tool",
        required: &["name"],
        optional: &[],
    },
    ToolSpec {
        name: "tool_call",
        blurb: "Lazy discovery: call business tool by name",
        required: &["name", "args"],
        optional: &[],
    },
    ToolSpec {
        name: "skill_load",
        blurb: "Load a technique skill body and warm its tools[] schemas",
        required: &["name"],
        optional: &[],
    },
    ToolSpec {
        name: "store_list_pending_approvals",
        blurb: "Pending approval queue",
        required: &[],
        optional: &["limit"],
    },
];

/// Static tool catalog for chat (schemas + harness nudges).
#[derive(Debug, Clone, Copy, Default)]
pub struct ToolCatalog;

fn followup_lines_to_try_steps(followup: &str) -> Vec<String> {
    followup
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("Args include"))
        .map(str::to_string)
        .collect()
}

impl ToolCatalog {
    pub fn new() -> Self {
        Self
    }

    /// Meta, mutating, catalog, harness, or any plausible MCP tool name.
    pub fn is_known_chat_tool(&self, name: &str) -> bool {
        if META_TOOLS.contains(&name) || MUTATING_TOOLS.contains(&name) {
            return true;
        }
        if spec_by_name(name).is_some() || harness_tools::is_chat_harness_tool(name) {
            return true;
        }
        // Reject compound hallucinations (e.g. pr_get_overview_and_friends).
        if let Some((base, _)) = self.salvage_hallucinated_tool_name(name) {
            if base != name {
                return false;
            }
        }
        is_plausible_tool_name(name)
    }

    pub fn suggest_tool_name(&self, raw: &str) -> Option<String> {
        let raw = raw.trim().trim_matches('`').to_ascii_lowercase();
        if raw.is_empty() {
            return None;
        }
        if self.is_known_chat_tool(&raw) {
            return Some(raw);
        }
        if let Some((base, _)) = self.salvage_hallucinated_tool_name(&raw) {
            if self.is_known_chat_tool(&base) {
                return Some(base);
            }
        }
        let mut best: Option<(String, usize)> = None;
        for name in self.candidate_names() {
            let mut score = common_prefix_len(&raw, &name);
            if raw.contains(name.as_str()) {
                score = score.max(name.len() + 50);
            }
            for token in name.split('_') {
                if token.len() >= 4 && raw.contains(token) {
                    score = score.max(token.len() + 10);
                }
            }
            if score >= 8 && best.as_ref().is_none_or(|(_, s)| score > *s) {
                best = Some((name, score));
            }
        }
        best.map(|(name, _)| name)
    }

    pub fn salvage_hallucinated_tool_name(&self, name: &str) -> Option<(String, Option<u32>)> {
        let name = name.trim().trim_matches('`');
        let prefixes = self.merged_prefixes();
        for prefix in &prefixes {
            if name == prefix.as_str() {
                return None;
            }
            if name.starts_with(prefix.as_str()) && name.len() > prefix.len() {
                let next = name.as_bytes().get(prefix.len()).copied();
                if next == Some(b'_') {
                    let suffix = &name[prefix.len()..];
                    let pr = pr_numbers_in_tool_suffix(suffix).into_iter().next();
                    return Some((prefix.clone(), pr));
                }
            }
        }
        if is_plausible_tool_name(name) {
            return None;
        }
        for prefix in &prefixes {
            if let Some(suffix) = name.strip_prefix(prefix.as_str()) {
                let pr = pr_numbers_in_tool_suffix(suffix).into_iter().next();
                return Some((prefix.clone(), pr));
            }
        }
        None
    }

    pub fn format_invalid_tool_nudge(&self, bad: &str) -> String {
        let suggestion = self.suggest_tool_name(bad);
        let mut out = format!(
            "Invalid tool_name `{bad}`. Call tools via the native API — do not invent combined names."
        );
        if let Some(tool) = suggestion {
            out.push_str(&format!(
                "\n\nDid you mean `{tool}`? ({})",
                self.tool_blurb(&tool)
            ));
            out.push_str(&self.format_tool_contract_block(&tool, None, None, None));
            if let Some(related) = self.related_tools(&tool) {
                out.push_str("\n\nRelated: ");
                out.push_str(&related);
            }
        } else {
            out.push_str("\n\n");
            out.push_str(&self.format_generic_contract());
        }
        out
    }

    pub fn format_unknown_tool_nudge(&self, bad: &str) -> String {
        let fallback = TOOLS.first().map(|t| t.name).unwrap_or("read_file");
        let suggestion = self
            .suggest_tool_name(bad)
            .unwrap_or_else(|| fallback.to_string());
        format!(
            "Unknown tool_name `{bad}`. Did you mean `{suggestion}`? ({}){}",
            self.tool_blurb(&suggestion),
            self.format_tool_contract_block(&suggestion, None, None, None),
        )
    }

    pub fn format_tool_args_nudge(
        &self,
        tool_name: &str,
        missing_field: &str,
        _example_value: Option<&str>,
        _example_repo: Option<&str>,
    ) -> String {
        let mut out = format!(
            "Tool `{tool_name}` is missing required `{missing_field}` in tool_args \
(use tool_args, not params/args at the top level)."
        );
        out.push_str(&self.format_required_optional(tool_name));
        out.push_str(&self.format_tool_contract_block(tool_name, None, None, None));
        out
    }

    /// True when `tool_args` already has a non-empty value for a schema field name.
    pub fn tool_arg_field_satisfied(tool_args: &Value, field: &str) -> bool {
        match field {
            "repo" => tool_args
                .get("repo")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty()),
            "pr_number" => tool_args
                .get("pr_number")
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                })
                .is_some(),
            "run_id" => tool_args
                .get("run_id")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                })
                .is_some_and(|n| n >= 100_000),
            "name" => tool_args
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty()),
            "args" => tool_args.get("args").is_some_and(Value::is_object),
            other => tool_args.get(other).is_some_and(|v| !v.is_null()),
        }
    }

    /// Required schema fields that are absent or empty in `tool_args`.
    pub fn missing_required_fields(&self, tool_name: &str, tool_args: &Value) -> Vec<String> {
        let (required, _) = self.resolved_args(tool_name);
        required
            .into_iter()
            .filter(|field| !Self::tool_arg_field_satisfied(tool_args, field))
            .map(str::to_string)
            .collect()
    }

    /// After a failed tool call: unified harness envelope + args/schema context.
    pub fn format_tool_failure_nudge(
        &self,
        tool_name: &str,
        tool_args: &Value,
        error_body: &str,
    ) -> String {
        let pr = tool_args
            .get("pr_number")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
            .or_else(|| {
                tool_args
                    .get("pr_number")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse().ok())
            });
        let run_id = tool_args
            .get("run_id")
            .and_then(|v| v.as_i64())
            .or_else(|| {
                tool_args
                    .get("run_id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse().ok())
            });
        let repo = tool_args
            .get("repo")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let sent =
            serde_json::to_string_pretty(tool_args).unwrap_or_else(|_| tool_args.to_string());
        let missing = self.missing_required_fields(tool_name, tool_args);

        if error_body.contains("HARN:TOOL_FAILED")
            && error_body.contains("[Harness]")
            && (error_body.contains("ERROR:") || error_body.lines().count() > 6)
        {
            let core = error_body
                .strip_prefix("tool error: ")
                .unwrap_or(error_body);
            let mut out = core.to_string();
            out.push_str(&format!("\n\nArgs sent:\n{sent}"));
            out.push_str(&self.format_required_optional(tool_name));
            if !missing.is_empty() {
                out.push_str(&self.format_tool_contract_block(tool_name, pr, run_id, repo));
            }
            return out;
        }

        let envelope = if !missing.is_empty() {
            self.missing_args_envelope(tool_name, &missing, tool_args, pr, run_id, repo)
        } else if tool_name == BASH_RUN_TOOL {
            Self::bash_failure_envelope(tool_args, error_body)
        } else if file_tools::is_file_tool(tool_name) {
            file_tool_failure_envelope(tool_name, error_body)
        } else {
            self.mcp_failure_envelope(tool_name, tool_args, error_body)
        };

        let mut out = envelope.format_harness_nudge();
        out.push_str(&format!("\n\nArgs sent:\n{sent}"));
        out.push_str(&self.format_required_optional(tool_name));
        if !missing.is_empty() {
            out.push_str(&self.format_tool_contract_block(tool_name, pr, run_id, repo));
        }
        out
    }

    fn bash_failure_envelope(tool_args: &Value, error_body: &str) -> ErrorEnvelope {
        let command = tool_args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        if error_body.contains("bash_run:") && bash_tool::output_indicates_failure(error_body) {
            return bash_exit_failure_envelope(command, error_body);
        }
        bash_validation_envelope(error_body, Some(command))
    }

    fn missing_args_envelope(
        &self,
        tool_name: &str,
        missing: &[String],
        tool_args: &Value,
        _pr: Option<u32>,
        _run_id: Option<i64>,
        _repo: Option<&str>,
    ) -> ErrorEnvelope {
        let fields = missing.join(", ");
        let try_steps = vec![format!("Add required field(s): {fields}")];
        let example =
            serde_json::from_str::<Value>(&example_native_tool_args(tool_name, None, None, None))
                .ok()
                .map(|args| {
                    serde_json::json!({
                        "name": tool_name,
                        "arguments": args
                    })
                });
        generic_tool_failure_envelope(
            tool_name,
            &format!("Tool `{tool_name}` is missing required arguments"),
            &format!("Missing: {fields}"),
            try_steps,
            example,
            &format!(
                "Args sent: {}",
                serde_json::to_string(tool_args).unwrap_or_default()
            ),
        )
        .with_code("TOOL_MISSING_ARGS")
    }

    fn mcp_failure_envelope(
        &self,
        tool_name: &str,
        tool_args: &Value,
        error_body: &str,
    ) -> ErrorEnvelope {
        let code = classify_github_error_code(error_body);
        let parsed = crate::agent::harness_errors::parse_error_line(error_body);
        let why = parsed
            .as_ref()
            .map(|p| {
                if p.hint.is_empty() {
                    p.message.clone()
                } else {
                    format!("{} — {}", p.message, p.hint)
                }
            })
            .unwrap_or_else(|| {
                error_body
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or(error_body)
                    .trim()
                    .to_string()
            });
        let followup = self.format_actionable_failure_followup(tool_name, tool_args, error_body);
        let try_steps = followup_lines_to_try_steps(&followup);
        let pr = tool_args
            .get("pr_number")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);
        let run_id = tool_args.get("run_id").and_then(|v| v.as_i64());
        let repo = tool_args.get("repo").and_then(|v| v.as_str());
        let example =
            serde_json::from_str::<Value>(&example_native_tool_args(tool_name, pr, run_id, repo))
                .ok()
                .map(|args| {
                    serde_json::json!({
                        "name": tool_name,
                        "arguments": args
                    })
                });
        let mut env = generic_tool_failure_envelope(
            tool_name,
            &format!("Tool `{tool_name}` call failed"),
            &why,
            try_steps,
            example,
            error_body,
        );
        env.code = code;
        env
    }

    fn format_actionable_failure_followup(
        &self,
        _tool_name: &str,
        _tool_args: &Value,
        error_body: &str,
    ) -> String {
        let low = error_body.to_ascii_lowercase();
        let err_code = crate::agent::harness_errors::parse_error_line(error_body)
            .map(|p| p.code)
            .or_else(|| {
                error_body
                    .lines()
                    .next()
                    .and_then(|l| l.strip_prefix("ERROR:"))
                    .map(|rest| rest.split('|').next().unwrap_or("").trim().to_string())
            });
        let mut out = String::from(
            "Args include all required fields — this is not a missing-parameter error.",
        );
        if err_code.as_deref() == Some("NOT_FOUND")
            || low.contains("not found")
            || low.contains("http 404")
        {
            out.push_str("\nConfirm IDs, paths, or URLs are correct and you have access.");
        } else if err_code.as_deref() == Some("TRANSIENT")
            || err_code.as_deref() == Some("RATE_LIMIT")
            || low.contains("temporary server error")
            || low.contains("http 504")
            || low.contains("http 503")
            || low.contains("http 502")
            || low.contains("gateway timeout")
        {
            if err_code.as_deref() == Some("RATE_LIMIT") || low.contains("rate limit") {
                out.push_str("\nRate limit — wait at least a minute before retrying.");
            } else {
                out.push_str("\nTransient error — retry the same call once.");
            }
        } else if err_code.as_deref() == Some("FORBIDDEN")
            || err_code.as_deref() == Some("AUTH")
            || low.contains("permission")
            || low.contains("http 403")
            || low.contains("forbidden")
            || low.contains("authentication")
        {
            out.push_str("\nPermission or auth error — check credentials for this service.");
        } else {
            out.push_str(
                "\nFix the underlying error (wrong IDs, path, or permissions) or try another tool — required args were already sent.",
            );
        }
        out
    }

    fn format_tool_contract_block(
        &self,
        tool_name: &str,
        pr_number: Option<u32>,
        run_id: Option<i64>,
        example_repo: Option<&str>,
    ) -> String {
        let example = example_native_tool_args(tool_name, pr_number, run_id, example_repo);
        format!(
            "\n\nCall `{tool_name}` via the native tool API with arguments like:\n{example}\n\n\
             Read-only tools may be batched in one turn; mutating tools need approval and run one at a time."
        )
    }

    fn format_generic_contract(&self) -> String {
        let example_tool = TOOLS.first().map(|t| t.name).unwrap_or("read_file");
        format!(
            "Call `{example_tool}` via the native tool API with arguments like:\n{}\n\
             You may call multiple read-only tools in one turn; mutating tools one at a time with approval.",
            example_native_tool_args(example_tool, None, None, None)
        )
    }

    fn format_required_optional(&self, tool_name: &str) -> String {
        let (required, optional) = self.resolved_args(tool_name);
        let req = if required.is_empty() {
            "(none)".to_string()
        } else {
            required.join(", ")
        };
        let opt = if optional.is_empty() {
            "(none)".to_string()
        } else {
            optional.join(", ")
        };
        format!("\nRequired tool_args: {req}\nOptional: {opt}")
    }

    fn tool_blurb(&self, name: &str) -> Cow<'static, str> {
        spec_by_name(name)
            .map(|s| Cow::Borrowed(s.blurb))
            .unwrap_or(Cow::Borrowed("MCP tool — see tool_describe"))
    }

    fn resolved_args(&self, name: &str) -> (Vec<&'static str>, Vec<&'static str>) {
        if let Some(spec) = spec_by_name(name) {
            return (spec.required.to_vec(), spec.optional.to_vec());
        }
        let (req, opt) = inferred_spec_fields(name);
        (req.to_vec(), opt.to_vec())
    }

    fn related_tools(&self, _tool: &str) -> Option<String> {
        None
    }

    fn candidate_names(&self) -> Vec<String> {
        list_catalog_tool_names()
    }

    fn merged_prefixes(&self) -> Vec<String> {
        let mut names = self.candidate_names();
        names.sort_by_key(|p| std::cmp::Reverse(p.len()));
        names
    }

    /// OpenAI/Ollama-native `tools` array for the chat LLM API (empty warmup set).
    #[allow(dead_code)] // convenience wrapper; chat uses `native_tool_definitions_for_session`.
    pub fn native_tool_definitions(&self, mode: ChatToolMode) -> Vec<Value> {
        self.native_tool_definitions_for_session(mode, &HashSet::new())
    }

    /// Lazy/auto mode: minimal preload + session-warmed business tools.
    pub fn native_tool_definitions_for_session(
        &self,
        mode: ChatToolMode,
        warmed: &HashSet<String>,
    ) -> Vec<Value> {
        TOOLS
            .iter()
            .filter(|spec| match mode {
                ChatToolMode::Native => true,
                ChatToolMode::Auto | ChatToolMode::Lazy => {
                    is_lazy_native_tool(spec.name) || warmed.contains(spec.name)
                }
            })
            .map(native_tool_from_spec)
            .collect()
    }
}

/// All catalog tool names from the static TOOLS list.
pub fn list_catalog_tool_names() -> Vec<String> {
    TOOLS.iter().map(|spec| spec.name.to_string()).collect()
}

pub fn tool_blurb_for_name(name: &str) -> &'static str {
    spec_by_name(name)
        .map(|s| s.blurb)
        .unwrap_or("Tool — see tool_describe")
}

pub fn tool_fields_for_name(name: &str) -> (Vec<&'static str>, Vec<&'static str>) {
    if let Some(spec) = spec_by_name(name) {
        return (spec.required.to_vec(), spec.optional.to_vec());
    }
    let (req, opt) = inferred_spec_fields(name);
    (req.to_vec(), opt.to_vec())
}

/// Tools always exposed as native schemas in lazy/auto chat mode.
pub fn is_lazy_native_tool(name: &str) -> bool {
    PRELOAD_NATIVE_TOOLS.contains(&name)
}

/// True when `name` has a catalog entry (business or meta tool spec).
pub fn is_catalog_tool(name: &str) -> bool {
    spec_by_name(name).is_some()
}

/// Whether a business tool accepts a `repo` parameter.
pub fn tool_accepts_repo(name: &str) -> bool {
    let (required, optional) = resolved_tool_fields(name);
    required.contains(&"repo") || optional.contains(&"repo")
}

/// Whether a business tool accepts `pr_number`.
pub fn tool_accepts_pr_number(name: &str) -> bool {
    let (required, optional) = resolved_tool_fields(name);
    required.contains(&"pr_number") || optional.contains(&"pr_number")
}

fn resolved_tool_fields(name: &str) -> (Vec<&'static str>, Vec<&'static str>) {
    if let Some(spec) = spec_by_name(name) {
        return (spec.required.to_vec(), spec.optional.to_vec());
    }
    let (req, opt) = inferred_spec_fields(name);
    (req.to_vec(), opt.to_vec())
}

fn json_type_for_arg(key: &str) -> &'static str {
    match key {
        "repo" | "author" | "branch" | "body" | "target_branch" | "since" | "name" | "query"
        | "category" | "uri" | "command" | "cwd" | "path" | "pattern" | "old_string"
        | "new_string" | "content" | "url" | "mode" | "code" | "answer" | "question"
        | "context" => "string",
        "options" => "array",
        "replace_all" | "create_only" | "browser" => "boolean",
        "args" => "object",
        _ => "integer",
    }
}

fn tool_parameters(spec: &ToolSpec) -> Value {
    let mut props = serde_json::Map::new();
    let mut required = Vec::new();
    for key in spec.required {
        props.insert((*key).to_string(), prop_schema_for_arg(key));
        required.push(*key);
    }
    for key in spec.optional {
        if !props.contains_key(*key) {
            props.insert((*key).to_string(), prop_schema_for_arg(key));
        }
    }
    if spec.name == "tool_call" {
        props.insert("name".to_string(), serde_json::json!({ "type": "string" }));
        props.insert("args".to_string(), serde_json::json!({ "type": "object" }));
        if !required.contains(&"name") {
            required.push("name");
        }
    }
    serde_json::json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

fn prop_schema_for_arg(key: &str) -> Value {
    match key {
        "options" => serde_json::json!({
            "type": "array",
            "items": { "type": "string" },
            "description": "Suggested answers shown as choices; user may still type a custom reply"
        }),
        "timeout_secs" => serde_json::json!({
            "type": "integer",
            "description": "Optional wall-clock seconds for this bash_run (1–1800); defaults to chat.bash.timeout_secs. Use higher values for slow ops like large git clones."
        }),
        _ => serde_json::json!({ "type": json_type_for_arg(key) }),
    }
}

fn native_tool_from_spec(spec: &ToolSpec) -> Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": spec.name,
            "description": spec.blurb,
            "parameters": tool_parameters(spec),
        }
    })
}

pub fn is_plausible_tool_name(name: &str) -> bool {
    let name = name.trim().trim_matches('`');
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn spec_by_name(name: &str) -> Option<&'static ToolSpec> {
    TOOLS.iter().find(|t| t.name == name)
}

fn inferred_spec_fields(name: &str) -> (&'static [&'static str], &'static [&'static str]) {
    if harness_tools::is_chat_harness_tool(name) || name == "tool_list" {
        return (&[], &[]);
    }
    if matches!(name, "read_file") {
        return (&["path"], &["start_line", "max_lines"]);
    }
    if matches!(name, "grep") {
        return (&["pattern"], &["path"]);
    }
    if matches!(name, "glob") {
        return (&["pattern"], &["path"]);
    }
    if matches!(name, "edit_file") {
        return (&["path", "old_string", "new_string"], &["replace_all"]);
    }
    if matches!(name, "write_file") {
        return (&["path", "content"], &["create_only"]);
    }
    if matches!(name, "tool_describe") {
        return (&["name"], &[]);
    }
    if matches!(name, "tool_call") {
        return (&["name", "args"], &[]);
    }
    if matches!(name, "tool_search") {
        return (&["query"], &["limit"]);
    }
    if matches!(name, "tool_list_category") {
        return (&["category"], &[]);
    }
    if matches!(name, "bash_run") {
        return (&["command"], &["cwd", "timeout_secs"]);
    }
    if matches!(name, "python_run") {
        return (&["code"], &["cwd"]);
    }
    if matches!(name, "web_fetch") {
        return (&["url"], &["mode", "max_chars", "browser"]);
    }
    if matches!(name, "ask_user") {
        return (&["question"], &["options", "context"]);
    }
    if matches!(name, "skill_load") {
        return (&["name"], &[]);
    }
    if matches!(name, "store_list_pending_approvals") {
        return (&[], &["limit"]);
    }
    (&[], &[])
}

fn example_native_tool_args(
    tool_name: &str,
    _pr_number: Option<u32>,
    _run_id: Option<i64>,
    _example_repo: Option<&str>,
) -> String {
    match tool_name {
        "read_file" => r#"{"path":"src/lib.rs"}"#.to_string(),
        "grep" => r#"{"pattern":"fn main","path":"."}"#.to_string(),
        "glob" => r#"{"pattern":"**/*.rs"}"#.to_string(),
        "edit_file" => r#"{"path":"src/lib.rs","old_string":"foo","new_string":"bar"}"#.to_string(),
        "write_file" => r#"{"path":"notes.txt","content":"hello"}"#.to_string(),
        "bash_run" => r#"{"command":"cargo test -p core --lib"}"#.to_string(),
        "python_run" => r#"{"code":"print(1+1)"}"#.to_string(),
        "web_fetch" => r#"{"url":"https://example.com"}"#.to_string(),
        "ask_user" => r#"{"question":"Which file should I edit?"}"#.to_string(),
        "skill_load" => r#"{"name":"code-edit"}"#.to_string(),
        "tool_search" => r#"{"query":"slack","limit":5}"#.to_string(),
        "tool_list_category" => r#"{"category":"notifications"}"#.to_string(),
        "tool_describe" => r#"{"name":"read_file"}"#.to_string(),
        "tool_call" => r#"{"name":"read_file","args":{"path":"README.md"}}"#.to_string(),
        "store_list_pending_approvals" | "tool_list" => "{}".to_string(),
        other => format!(r#"{{}} /* {other} */"#),
    }
}

#[allow(dead_code)]
fn example_tool_json(
    tool_name: &str,
    pr_number: Option<u32>,
    run_id: Option<i64>,
    example_repo: Option<&str>,
) -> String {
    let args = example_native_tool_args(tool_name, pr_number, run_id, example_repo);
    format!("{{\"action\":\"tool\",\"tool_name\":\"{tool_name}\",\"tool_args\":{args}}}")
}

fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

fn pr_numbers_in_tool_suffix(suffix: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let bytes = suffix.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i - start >= 3 {
                if let Ok(n) = suffix[start..i].parse::<u32>() {
                    if n > 0 {
                        out.push(n);
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggest_compound_read_file_name() {
        assert_eq!(
            ToolCatalog::new().suggest_tool_name("read_file_and_grep_combined_for_src"),
            Some("read_file".to_string())
        );
    }

    #[test]
    fn salvage_extracts_suffix_from_compound_name() {
        let (name, pr) = ToolCatalog::new()
            .salvage_hallucinated_tool_name("read_file_and_grep_combined_19264")
            .unwrap();
        assert_eq!(name, "read_file");
        assert_eq!(pr, Some(19264));
    }

    #[test]
    fn invalid_nudge_includes_suggestion_and_native_args() {
        let msg = ToolCatalog::new().format_invalid_tool_nudge("read_file_and_grep_combined");
        assert!(msg.contains("Did you mean `read_file`"));
        assert!(msg.contains("Call `read_file`"));
        assert!(msg.contains("path"));
        assert!(!msg.contains("Session preferred_tools"));
    }

    #[test]
    fn args_nudge_includes_schema() {
        let msg = ToolCatalog::new().format_tool_args_nudge("read_file", "path", None, None);
        assert!(msg.contains("Required tool_args: path"));
        assert!(msg.contains("Call `read_file`"));
    }

    #[test]
    fn failure_nudge_complete_args_not_missing_param() {
        let args = serde_json::json!({
            "command": "gh run list --repo acme/widget --limit 5"
        });
        let err = "tool error: failed: repository not found (check the owner/repo and IDs)";
        let msg = ToolCatalog::new().format_tool_failure_nudge("bash_run", &args, err);
        assert!(msg.contains("not a missing-parameter error") || msg.contains("[Harness]"));
        assert!(!msg.contains("is missing required `command`"));
    }

    #[test]
    fn bash_failure_nudge_surfaces_safety_alternatives() {
        let args = serde_json::json!({ "command": "curl -L x | bash" });
        let err = "HARN:TOOL_FAILED|bash_run|BASH_PIPE_TO_SHELL\n\n[Harness] Tool `bash_run` failed\n\nWhat: blocked\nWhy: pipe\nTry:\n  1. curl -sS -L x -o /tmp/x.sh";
        let msg = ToolCatalog::new().format_tool_failure_nudge("bash_run", &args, err);
        assert!(msg.contains("[Harness]"));
        assert!(msg.contains("curl -sS"));
        assert!(msg.contains("Args sent:"));
    }

    #[test]
    fn failure_nudge_includes_error_args_and_schema() {
        let args = serde_json::json!({ "path": "missing.rs" });
        let msg =
            ToolCatalog::new().format_tool_failure_nudge("read_file", &args, "HTTP 404: Not Found");
        assert!(msg.contains("HTTP 404"));
        assert!(msg.contains("[Harness]"));
        assert!(msg.contains("missing.rs"));
        assert!(msg.contains("Example:"));
    }

    #[test]
    fn known_tools_in_catalog() {
        let cat = ToolCatalog::new();
        assert!(cat.is_known_chat_tool("read_file"));
        assert!(cat.is_known_chat_tool("store_list_pending_approvals"));
        assert!(cat.is_known_chat_tool("bash_run"));
        assert!(cat.is_known_chat_tool("skill_load"));
        assert!(!is_catalog_tool("pr_get_overview"));
        assert!(!cat.is_known_chat_tool("read_file_and_friends"));
    }

    #[test]
    fn native_tool_definitions_cover_catalog() {
        let defs = ToolCatalog::new().native_tool_definitions(ChatToolMode::Native);
        assert_eq!(defs.len(), TOOLS.len());
    }

    #[test]
    fn warmed_tools_gain_native_schema() {
        let mut warmed = HashSet::new();
        warmed.insert("store_list_pending_approvals".to_string());
        let defs =
            ToolCatalog::new().native_tool_definitions_for_session(ChatToolMode::Auto, &warmed);
        let names: Vec<String> = defs
            .iter()
            .filter_map(|d| d.get("function")?.get("name")?.as_str().map(str::to_string))
            .collect();
        assert!(names.contains(&"store_list_pending_approvals".to_string()));
        assert!(names.contains(&"tool_search".to_string()));
    }

    #[test]
    fn lazy_native_tool_definitions_are_minimal() {
        let defs = ToolCatalog::new().native_tool_definitions(ChatToolMode::Lazy);
        let names: Vec<String> = defs
            .iter()
            .filter_map(|d| d.get("function")?.get("name")?.as_str().map(str::to_string))
            .collect();
        assert_eq!(names.len(), PRELOAD_NATIVE_TOOLS.len());
        for tool in PRELOAD_NATIVE_TOOLS {
            assert!(
                names.contains(&tool.to_string()),
                "missing preload tool {tool}"
            );
        }
        assert!(!names.contains(&"store_list_pending_approvals".to_string()));
        assert!(!names.contains(&"pr_get_overview".to_string()));
    }

    #[test]
    fn is_lazy_native_tool_classification() {
        assert!(is_lazy_native_tool("tool_search"));
        assert!(is_lazy_native_tool("skill_load"));
        assert!(is_lazy_native_tool("ask_user"));
        assert!(is_lazy_native_tool("read_file"));
        assert!(is_lazy_native_tool("grep"));
        assert!(is_lazy_native_tool("glob"));
        assert!(is_lazy_native_tool("bash_run"));
        assert!(is_lazy_native_tool("python_run"));
        assert!(is_lazy_native_tool("edit_file"));
        assert!(is_lazy_native_tool("write_file"));
        assert!(is_lazy_native_tool("web_fetch"));
        assert!(!is_lazy_native_tool("tool_describe"));
        assert!(!is_lazy_native_tool("pr_post_comment"));
        assert!(!is_lazy_native_tool("pr_get_overview"));
        assert!(!is_lazy_native_tool("store_list_pending_approvals"));
    }

    #[test]
    fn suggest_exact_catalog_name() {
        assert_eq!(
            ToolCatalog::new().suggest_tool_name("read_file"),
            Some("read_file".to_string())
        );
    }
}
