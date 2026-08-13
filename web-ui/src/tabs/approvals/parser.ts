// Approval description parser — mirrors legacy approvals.js::parseApprovalDescription.
// Extracts LLM safety review verdict/summary/issues from the description string.

export interface ParsedApprovalDescription {
  raw: string;
  source: "human" | "llm-review";
  verdict: "APPROVE" | "REJECT" | null;
  summary: string;
  issues: string[];
  /**
   * Lines for the Reason block (always preferred over raw description dump).
   * - llm-review: safety-review body / issues
   * - human: why confirmation is needed (not the `Chat:` action title)
   */
  reasonLines: string[];
  toolName: string;
  /** Raw LLM safety-review response when JSON was incomplete/unparseable. */
  reviewRaw: string | null;
}

const LLM_REVIEW_DESC_RE =
  /^Chat:\s*([\w.-]+)\s*[—–-]\s*LLM safety review\s+(APPROVE|REJECT)\s*\(([\s\S]+)\)\s*$/i;

const SAFETY_REVIEW_RAW_MARKER = "--- safety_review_raw ---";

/** Split description into summary header + optional raw review dump. */
export function splitSafetyReviewRaw(description: string): {
  header: string;
  reviewRaw: string | null;
} {
  const raw = (description || "").trim();
  const idx = raw.indexOf(SAFETY_REVIEW_RAW_MARKER);
  if (idx < 0) return { header: raw, reviewRaw: null };
  const header = raw.slice(0, idx).trim();
  const reviewRaw = raw.slice(idx + SAFETY_REVIEW_RAW_MARKER.length).trim() || null;
  return { header, reviewRaw };
}

export function parseApprovalDescription(
  description: string,
  toolName?: string,
): ParsedApprovalDescription {
  const { header: raw, reviewRaw } = splitSafetyReviewRaw(description);
  let verdict: ParsedApprovalDescription["verdict"] = null;
  let source: ParsedApprovalDescription["source"] = "human";
  let issues: string[] = [];
  let summary = raw;

  const m = raw.match(LLM_REVIEW_DESC_RE);
  if (m) {
    source = "llm-review";
    toolName = toolName || m[1];
    verdict = m[2].toUpperCase() as "APPROVE" | "REJECT";
    const body = m[3].trim();
    issues = splitApprovalReasonBody(body);
    summary = issues[0] || normalizeApprovalIssueText(body);
  } else if (/LLM safety review\s+REJECT/i.test(raw)) {
    verdict = "REJECT";
    source = "llm-review";
    summary = raw;
  } else if (/LLM safety review\s+APPROVE/i.test(raw)) {
    verdict = "APPROVE";
    source = "llm-review";
    summary = raw;
  }

  const reasonLines = buildApprovalReasonLines(
    raw,
    source,
    issues,
    summary,
    toolName || "tool",
  );
  return {
    raw,
    source,
    verdict,
    summary,
    issues,
    reasonLines,
    toolName: toolName || "tool",
    reviewRaw,
  };
}

/** Lines for the Reason heading — always non-empty when description exists. */
export function approvalReasonLines(parsed: ParsedApprovalDescription): string[] {
  const base =
    parsed.reasonLines.length > 0
      ? parsed.reasonLines
      : buildApprovalReasonLines(
          parsed.raw,
          parsed.source,
          parsed.issues,
          parsed.summary,
          parsed.toolName,
        );
  return expandReasonDisplayLines(base);
}

/** Split dense review blobs into readable bullets (` · `, `;`, `#1`/`#2`, numbered lists). */
export function expandReasonDisplayLines(lines: string[]): string[] {
  const out: string[] = [];
  for (const raw of lines) {
    for (const chunk of splitReasonChunk(raw)) {
      const numbered = chunk
        .split(/(?=(?:^|\s)#\d+\b)|(?=(?:^|\s)\d+\.\s+)/)
        .map((s) => s.trim())
        .filter(Boolean);
      if (numbered.length > 1) {
        out.push(...numbered.map(stripLeadingEnumMarker));
      } else {
        out.push(stripLeadingEnumMarker(chunk));
      }
    }
  }
  // Dedupe consecutive identical lines; drop empty / pure JSON dumps.
  return out.filter((line, i) => line && line !== out[i - 1] && !isJsonDumpLine(line));
}

/** Prefer ` · ` (new formatter), then `;` outside JSON-looking spans. */
function splitReasonChunk(line: string): string[] {
  const cleaned = scrubFragmentDump(line);
  if (!cleaned) return [];
  if (cleaned.includes(" · ")) {
    return cleaned
      .split(/\s*·\s*/)
      .map((s) => decodeJsonStringEscapes(s.trim()))
      .filter(Boolean);
  }
  return splitSemicolonsOutsideJson(cleaned)
    .map((s) => decodeJsonStringEscapes(s.trim()))
    .filter(Boolean);
}

/** Legacy descriptions embedded `Fragment: [{…}]` after an unparseable-gate message. */
function scrubFragmentDump(line: string): string {
  const trimmed = line.trim();
  if (!trimmed) return "";
  const fragIdx = trimmed.search(/\bFragment:\s*/i);
  if (fragIdx < 0) {
    const fromJson = extractIssueLinesFromJsonBlob(trimmed);
    if (fromJson.length > 0) return fromJson.join(" · ");
    return trimmed;
  }
  const after = trimmed.slice(fragIdx).replace(/^\s*Fragment:\s*/i, "");
  const fromJson = extractIssueLinesFromJsonBlob(after);
  const trailing = trailingSuggestionsAfterJson(after);
  if (fromJson.length > 0) {
    // Prefer recovered review issues; drop the "JSON was unparseable" boilerplate.
    return [...fromJson, ...trailing].join(" · ");
  }
  const before = trimmed.slice(0, fragIdx).replace(/[;·]\s*$/, "").trim();
  return [before, ...trailing].filter(Boolean).join(" · ");
}

/** Text after a leading JSON array/object in a Fragment dump (real suggestions). */
function trailingSuggestionsAfterJson(text: string): string[] {
  const t = text.trim();
  if (!t.startsWith("[") && !t.startsWith("{")) {
    return splitSemicolonsOutsideJson(t).filter(
      (s) => s && !isJsonDumpLine(s) && !/^Safety review JSON was unparseable/i.test(s),
    );
  }
  let depth = 0;
  let inString = false;
  let escape = false;
  for (let i = 0; i < t.length; i++) {
    const ch = t[i];
    if (inString) {
      if (escape) {
        escape = false;
      } else if (ch === "\\") {
        escape = true;
      } else if (ch === '"') {
        inString = false;
      }
      continue;
    }
    if (ch === '"') {
      inString = true;
      continue;
    }
    if (ch === "{" || ch === "[") depth += 1;
    else if (ch === "}" || ch === "]") {
      depth -= 1;
      if (depth === 0) {
        const rest = t.slice(i + 1).replace(/^[\s;·]+/, "").trim();
        if (!rest) return [];
        return splitSemicolonsOutsideJson(rest).filter(
          (s) => s && !isJsonDumpLine(s),
        );
      }
    }
  }
  return [];
}

function extractIssueLinesFromJsonBlob(text: string): string[] {
  const t = text.trim();
  if (!t.includes("{") && !t.includes("[")) return [];
  // Try whole blob as JSON first.
  try {
    const parsed = JSON.parse(t.endsWith("...") ? t.slice(0, -3) : t);
    return issueLinesFromUnknownJson(parsed);
  } catch {
    // Fall through — pull string fields with a loose scan.
  }
  const out: string[] = [];
  const riskRe =
    /"risk_type"\s*:\s*"([^"]+)"[\s\S]*?"description"\s*:\s*"((?:\\.|[^"\\])*)"/gi;
  let m: RegExpExecArray | null;
  while ((m = riskRe.exec(t)) !== null) {
    const risk = m[1].trim();
    const desc = decodeJsonStringEscapes(m[2]).trim();
    if (desc) out.push(risk ? `${risk}: ${desc}` : desc);
  }
  if (out.length > 0) return out;
  const descOnly = /"description"\s*:\s*"((?:\\.|[^"\\])*)"/gi;
  while ((m = descOnly.exec(t)) !== null) {
    const desc = decodeJsonStringEscapes(m[1]).trim();
    if (desc && !/^Safety review JSON was unparseable/i.test(desc)) {
      out.push(desc);
    }
  }
  return out;
}

function issueLinesFromUnknownJson(value: unknown): string[] {
  if (Array.isArray(value)) {
    return value.flatMap(issueLinesFromUnknownJson);
  }
  if (value && typeof value === "object") {
    const obj = value as Record<string, unknown>;
    if (Array.isArray(obj.critical_issues)) {
      return issueLinesFromUnknownJson(obj.critical_issues);
    }
    const risk =
      typeof obj.risk_type === "string" ? obj.risk_type.trim() : "";
    const desc =
      typeof obj.description === "string" ? obj.description.trim() : "";
    if (desc) return [risk ? `${risk}: ${desc}` : desc];
  }
  return [];
}

function isJsonDumpLine(line: string): boolean {
  const t = line.trim();
  if (/^Fragment:/i.test(t)) return true;
  if (/^[\[{]/.test(t) && /"risk_type"|"line_number"|"code_snippet"/.test(t)) {
    return true;
  }
  return false;
}

function splitSemicolonsOutsideJson(text: string): string[] {
  const parts: string[] = [];
  let cur = "";
  let depth = 0;
  let inString = false;
  let escape = false;
  for (const ch of text) {
    if (inString) {
      cur += ch;
      if (escape) {
        escape = false;
      } else if (ch === "\\") {
        escape = true;
      } else if (ch === '"') {
        inString = false;
      }
      continue;
    }
    if (ch === '"') {
      inString = true;
      cur += ch;
      continue;
    }
    if (ch === "{" || ch === "[") {
      depth += 1;
      cur += ch;
      continue;
    }
    if (ch === "}" || ch === "]") {
      depth = Math.max(0, depth - 1);
      cur += ch;
      continue;
    }
    if (ch === ";" && depth === 0) {
      const t = cur.trim();
      if (t) parts.push(t);
      cur = "";
      continue;
    }
    cur += ch;
  }
  const t = cur.trim();
  if (t) parts.push(t);
  return parts.length > 0 ? parts : [text];
}

function decodeJsonStringEscapes(s: string): string {
  return s.replace(/\\u([0-9a-fA-F]{4})/g, (_, hex: string) => {
    const code = Number.parseInt(hex, 16);
    return Number.isFinite(code) ? String.fromCharCode(code) : _;
  });
}

function stripLeadingEnumMarker(s: string): string {
  return s.replace(/^(?:#\d+\b|\d+\.)\s*/, "").trim();
}

export type ReasonDisplayItem =
  | { kind: "issue"; riskType: string | null; text: string }
  | { kind: "suggestion"; text: string };

/** Classify reason lines into primary issues vs follow-up suggestions. */
export function classifyReasonDisplayItems(lines: string[]): ReasonDisplayItem[] {
  const expanded = expandReasonDisplayLines(lines);
  if (expanded.length === 0) return [];

  const items: ReasonDisplayItem[] = [];
  let sawPrimary = false;
  for (const line of expanded) {
    const risk = line.match(
      /^(HIGH_RISK_COMMAND|SECURITY_VULNERABILITY|AI_HALLUCINATION|MISSING_ERROR_HANDLING|REVIEW_UNPARSEABLE|REVIEW_INCOMPLETE)\s*:\s*([\s\S]+)$/i,
    );
    if (risk) {
      items.push({
        kind: "issue",
        riskType: risk[1].toUpperCase(),
        text: risk[2].trim(),
      });
      sawPrimary = true;
      continue;
    }
    if (!sawPrimary) {
      items.push({ kind: "issue", riskType: null, text: line });
      sawPrimary = true;
    } else {
      items.push({ kind: "suggestion", text: line });
    }
  }
  return items;
}

function buildApprovalReasonLines(
  raw: string,
  source: ParsedApprovalDescription["source"],
  issues: string[],
  summary: string,
  toolName: string,
): string[] {
  if (source === "llm-review") {
    const fromIssues = issues.map((s) => s.trim()).filter(Boolean);
    if (fromIssues.length > 0) return fromIssues;

    const sum = summary.trim();
    const inner = sum.match(LLM_REVIEW_DESC_RE) || raw.match(LLM_REVIEW_DESC_RE);
    if (inner) {
      const body = normalizeApprovalIssueText(inner[3].trim());
      if (body) return [body];
    }

    const stripped = sum
      .replace(
        /^Chat:\s*[\w.-]+\s*[—–-]\s*LLM safety review\s+(APPROVE|REJECT)\s*/i,
        "",
      )
      .trim();
    if (stripped) return [normalizeApprovalIssueText(stripped)].filter(Boolean);
    if (sum) return [normalizeApprovalIssueText(sum)].filter(Boolean);
    return [];
  }

  // Harness / MCP: `description` is an internal Chat: title that duplicates DETAILS.
  // Reason explains *why* approval is required, not the payload again.
  return [humanApprovalReason(toolName, raw)];
}

/** Why this mutating action needs confirmation (not a Chat: action title). */
function humanApprovalReason(toolName: string, raw: string): string {
  const name = (toolName || "").trim() || "tool";
  if (/^Chat:\s*MCP\b/i.test(raw) || name === "mcp_tool" || name.includes("__")) {
    return "MCP mutating tool — confirm before it can change remote state.";
  }
  switch (name) {
    case "issue_add_label":
      return "Adding a GitHub issue label writes to the remote and needs your confirmation.";
    case "pr_post_comment":
      return "Posting a PR comment writes to GitHub and needs your confirmation.";
    case "ci_rerun_workflow":
      return "Re-running a workflow triggers CI on GitHub and needs your confirmation.";
    case "pr_create_backport":
      return "Creating a backport PR writes to GitHub and needs your confirmation.";
    case "bash_run":
    case "python_run":
    case "write_file":
    case "edit_file":
      return "This workspace action was escalated for human confirmation before running.";
    default:
      return `Mutating tool \`${name}\` needs your confirmation before it runs.`;
  }
}

function splitApprovalReasonBody(body: string): string[] {
  const normalized = scrubFragmentDump(body);
  if (!normalized) return [];

  if (normalized.includes(" · ")) {
    return normalized
      .split(/\s*·\s*/)
      .map((s) => normalizeApprovalIssueText(decodeJsonStringEscapes(s.trim())))
      .filter(Boolean);
  }

  let parts = splitSemicolonsOutsideJson(normalized)
    .map((s) => normalizeApprovalIssueText(decodeJsonStringEscapes(s.trim())))
    .filter(Boolean);

  if (parts.length === 0 && normalized.length > 0) {
    parts = [normalizeApprovalIssueText(decodeJsonStringEscapes(normalized))];
  } else if (parts.length === 1 && normalized.length > 100) {
    const sentences = normalized
      .split(/(?<=[。！!？?])\s+/)
      .map((s) => normalizeApprovalIssueText(decodeJsonStringEscapes(s.trim())))
      .filter(Boolean);
    if (sentences.length > 1) {
      parts = sentences;
    }
  }
  return parts;
}

/** Legacy approvals stored `reason=<command>` when the reviewer omitted issue text. */
function normalizeApprovalIssueText(text: string): string {
  if (!text) return "";
  const reasonMatch = text.match(/^reason=(.+)$/i);
  if (reasonMatch) {
    const val = reasonMatch[1].trim();
    if (
      val.length > 72 ||
      /^(gh |export |curl |sudo )/i.test(val) ||
      val.includes(" && ") ||
      val.includes("|")
    ) {
      return "Automated safety check flagged this command — see COMMAND above.";
    }
    return val;
  }
  return text;
}

/** Map an ApprovalKind enum string to a friendly tool name. */
export function approvalKindToToolName(kind: string): string {
  const k = String(kind || "").replace(/^ApprovalKind::/, "");
  const map: Record<string, string> = {
    BashRun: "bash_run",
    PythonRun: "python_run",
    WriteFile: "write_file",
    EditFile: "edit_file",
    RerunFlaky: "ci_rerun_workflow",
    Backport: "pr_create_backport",
    PostComment: "pr_post_comment",
    IssueAddLabel: "issue_add_label",
    McpTool: "mcp_tool",
  };
  return map[k] || k.replace(/([a-z])([A-Z])/g, "$1_$2").toLowerCase();
}

/** Parse tool_args_json into { toolName, args, raw }. */
export function parseApprovalArgs(
  toolName: string,
  toolArgsJson: string | null,
): { toolName: string; args: unknown; raw: string } | null {
  if (!toolArgsJson || !String(toolArgsJson).trim()) return null;
  const raw = String(toolArgsJson).trim();
  try {
    const parsed = JSON.parse(raw);
    if (parsed && typeof parsed === "object" && parsed.tool_name && parsed.args != null) {
      return { toolName: parsed.tool_name, args: parsed.args, raw };
    }
    return { toolName: toolName || "tool", args: parsed, raw };
  } catch {
    return { toolName: toolName || "tool", args: null, raw };
  }
}

export interface PayloadBlock {
  label: string;
  text: string;
}

/** Build a list of (label, text) payload blocks based on tool type. */
export function buildApprovalPayloadBlocks(
  toolName: string,
  toolArgsJson: string | null,
): PayloadBlock[] {
  const name = toolName || "tool";
  const info = parseApprovalArgs(name, toolArgsJson);
  if (!info) return [];
  const blocks: PayloadBlock[] = [];
  const args = info.args as Record<string, unknown> | null;
  const resolvedName = info.toolName || name;

  if (args == null) {
    return [{ label: "Payload", text: info.raw }];
  }

  const add = (label: string, text: unknown) => {
    if (text != null && String(text).trim()) {
      blocks.push({ label, text: String(text) });
    }
  };

  switch (resolvedName) {
    case "bash_run":
      add("Command", args.command);
      add("Working directory", args.workdir ?? args.cwd);
      break;
    case "python_run":
      add("Python code", args.code);
      break;
    case "write_file":
      add("Path", args.path);
      add("Content", args.content);
      break;
    case "edit_file":
      add("Path", args.path);
      add("Find", args.old_string);
      add("Replace with", args.new_string);
      break;
    case "pr_post_comment":
      add("Comment body", args.body);
      break;
    case "ci_rerun_workflow":
      add("Details", `repo: ${args.repo || "?"}\nrun_id: ${args.run_id ?? "?"}`);
      break;
    case "pr_create_backport":
      add(
        "Details",
        `repo: ${args.repo || "?"}\nPR: #${args.pr_number ?? "?"}\ntarget: ${args.target_branch || "?"}`,
      );
      break;
    case "issue_add_label":
      add(
        "Details",
        `repo: ${args.repo || "?"}\nissue: #${args.issue_number ?? "?"}\nlabel: ${args.label || "?"}`,
      );
      break;
    default:
      add("Arguments", JSON.stringify(omitReviewRaw(args), null, 2));
      break;
  }
  // `_review_raw` is shown once under Reason (see `withReviewRawFallback`),
  // not as a duplicate payload block.
  if (blocks.length === 0) {
    add("Arguments", JSON.stringify(omitReviewRaw(args), null, 2));
  }
  return blocks;
}

function omitReviewRaw(args: Record<string, unknown>): Record<string, unknown> {
  const { _review_raw: _, ...rest } = args;
  return rest;
}

/** Prefer description marker; fall back to args `_review_raw` for older rows. */
export function withReviewRawFallback(
  parsed: ParsedApprovalDescription,
  toolArgsJson: string | null,
): ParsedApprovalDescription {
  if (parsed.reviewRaw) return parsed;
  const fromArgs = reviewRawFromArgs(toolArgsJson);
  if (!fromArgs) return parsed;
  return { ...parsed, reviewRaw: fromArgs };
}

function reviewRawFromArgs(toolArgsJson: string | null): string | null {
  const info = parseApprovalArgs("tool", toolArgsJson);
  if (!info || info.args == null || typeof info.args !== "object") return null;
  const raw = (info.args as Record<string, unknown>)._review_raw;
  if (raw == null) return null;
  const text = String(raw).trim();
  return text || null;
}
