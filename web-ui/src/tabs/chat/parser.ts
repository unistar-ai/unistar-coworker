// Chat transcript parser — mirrors legacy app.js::parseMessage / parseToolStep,
// extended with: reasoning-as-block, interim assistant in tool runs, tool
// source labels, and tool arg chips.

export interface ChatMessage {
  role: "you" | "assistant" | "system" | "error" | "tool" | "meta";
  badge: string;
  body: string;
  lineIndex: number;
  md: boolean;
}

export type ToolStepKind =
  | "start"
  | "done"
  | "approval-pending"
  | "approval"
  | "warn"
  | "reasoning"
  | "interim"
  | "meta";

export interface ToolStep {
  kind: ToolStepKind;
  text: string;
  index: number;
  name?: string;
  args?: string | null;
  ok?: boolean | null;
  ms?: string | null;
  output?: string | null;
  /** Raw (uncompressed) reasoning trace, when LLM compression was applied. */
  original?: string | null;
}

export interface ToolGroup {
  steps: ToolStep[];
  toolName: string;
  status: "ok" | "err" | "pending" | "running" | "warn" | "neutral";
  ms: string | null;
  args: string | null;
}

export type ChatBlockType = "message" | "tool-group" | "tool-batch" | "reasoning" | "meta";

export interface ChatBlock {
  type: ChatBlockType;
  message?: ChatMessage;
  /** Single tool group (1–2 tools, or expanded from batch). */
  group?: ToolGroup;
  steps?: ToolStep[];
  groups?: ToolGroup[];
  batchId?: string;
  /** For reasoning blocks: the normalized reasoning text. */
  reasoningText?: string;
  /** For reasoning blocks: the raw line text (before normalization). */
  reasoningRaw?: string;
  /** For reasoning blocks: the raw (uncompressed) thinking trace, when
   *  LLM compression was applied. `undefined` when no compression occurred. */
  reasoningOriginal?: string;
  /** True on the last assistant message block — used for Regenerate button. */
  isLastAssistant?: boolean;
  key: string;
}

// --- Tool metadata (icon + label + source) — ported from legacy ---

const TOOL_META: Record<string, { icon: string; label: string }> = {
  bash_run: { icon: "⌘", label: "Bash" },
  python_run: { icon: "🐍", label: "Python" },
  web_fetch: { icon: "🌐", label: "Fetch" },
  web_browser: { icon: "🌐", label: "Fetch" },
  read_file: { icon: "📄", label: "Read" },
  write_file: { icon: "✎", label: "Write" },
  edit_file: { icon: "✎", label: "Edit" },
  grep: { icon: "🔍", label: "Grep" },
  glob: { icon: "📁", label: "Glob" },
  skill_search: { icon: "📚", label: "Skill search" },
  skill_load: { icon: "📚", label: "Load skill" },
  ask_user: { icon: "❓", label: "向用户提问" },
  tool_search: { icon: "🔎", label: "Tool search" },
  tool_call: { icon: "⚡", label: "Tool call" },
  pr_get_diff: { icon: "⎇", label: "PR diff" },
  pr_get_overview: { icon: "◫", label: "PR overview" },
  pr_list_changed_files: { icon: "📋", label: "Changed files" },
  pr_diff_risk_scan: { icon: "⚠", label: "Diff risk" },
  pr_get_ci_snapshot: { icon: "◎", label: "CI snapshot" },
  pr_get_review_routing: { icon: "👥", label: "Review routing" },
  pr_get_review_state: { icon: "✓", label: "Review state" },
};

export interface ToolSource {
  source: string;
  detail: string;
}

/** Resolve the backend source of a tool name (github / mcp:<id> / local). */
export function toolSourceLabel(
  toolName: string | undefined,
  mcpServers: { id: string; prefix: string }[] = [],
): ToolSource | null {
  if (!toolName) return null;
  for (const s of mcpServers) {
    const prefix = s.prefix || `${s.id}_`;
    if (toolName.startsWith(prefix)) {
      return { source: `mcp:${s.id}`, detail: toolName.slice(prefix.length) || toolName };
    }
  }
  if (/^(pr_|ci_|issue_|repo_|release_|notify_)/.test(toolName)) {
    return { source: "github", detail: toolName };
  }
  if (
    [
      "bash_run",
      "python_run",
      "read_file",
      "write_file",
      "edit_file",
      "grep",
      "glob",
      "web_fetch",
      "web_browser",
      "skill_load",
      "skill_search",
      "ask_user",
    ].includes(toolName)
  ) {
    return { source: "local", detail: toolName };
  }
  return null;
}

export interface ToolMeta {
  icon: string;
  label: string;
  source?: ToolSource;
}

export function toolMeta(
  name: string | undefined,
  mcpServers: { id: string; prefix: string }[] = [],
): ToolMeta {
  const key = (name || "").toLowerCase();
  const base = TOOL_META[key] || { icon: "⚙", label: name || "tool" };
  const source = toolSourceLabel(name, mcpServers);
  return source ? { ...base, source } : base;
}

// --- Tool arg chips — ported from legacy ---

export interface ArgPair {
  key: string;
  value: string;
}

export function parseToolArgsString(args: string | null | undefined): ArgPair[] {
  if (!args?.trim()) return [];
  const s = args.trim();
  if (s.startsWith("{")) {
    try {
      const obj = JSON.parse(s) as Record<string, unknown>;
      return Object.entries(obj).map(([key, value]) => ({
        key,
        value:
          typeof value === "string"
            ? value
            : value === null || value === undefined
              ? ""
              : JSON.stringify(value, null, 2),
      }));
    } catch {
      /* fall through to key=value line */
    }
  }
  // Split only on `, key=` boundaries so values may contain commas
  // (e.g. bash `command=jq '{a:1, b:2}'`).
  const re = /(^|,\s*)([A-Za-z_][\w]*)=/g;
  const matches: { key: string; valueStart: number; sepStart: number }[] = [];
  let m: RegExpExecArray | null;
  while ((m = re.exec(s)) !== null) {
    matches.push({
      key: m[2],
      sepStart: m.index,
      valueStart: m.index + m[0].length,
    });
  }
  if (matches.length === 0) {
    return [{ key: s, value: "" }];
  }
  const out: ArgPair[] = [];
  for (let i = 0; i < matches.length; i++) {
    const end = i + 1 < matches.length ? matches[i + 1].sepStart : s.length;
    out.push({
      key: matches[i].key,
      value: s.slice(matches[i].valueStart, end).trim(),
    });
  }
  return out;
}

const LONG_ARG_KEYS = new Set([
  "command",
  "cmd",
  "code",
  "script",
  "content",
  "body",
  "query",
  "pattern",
  "prompt",
  "text",
  "message",
  "diff",
  "patch",
]);

function truncateMiddle(s: string, max: number): string {
  if (s.length <= max) return s;
  const half = Math.floor((max - 1) / 2);
  return s.slice(0, half) + "…" + s.slice(s.length - half);
}

export function formatToolArgValue(key: string, value: string): string {
  const k = key.toLowerCase();
  if (!value) return "";
  if (k === "pr_number" || k === "pr") return `#${value}`;
  if (k === "max_bytes") {
    const n = Number.parseInt(value, 10);
    if (Number.isFinite(n) && n >= 1000) return `${Math.round(n / 1000)}k`;
    return value;
  }
  if (k === "repo") return truncateMiddle(value, 28);
  if (LONG_ARG_KEYS.has(k)) return truncateMiddle(value, 120);
  return truncateMiddle(value, 20);
}

/** True when this arg should render as a monospace block, not a chip. */
export function isLongToolArgKey(key: string): boolean {
  return LONG_ARG_KEYS.has(key.toLowerCase());
}

// --- Block summarization (mirrors legacy) ---

/** Summarize a group of tool steps into a single status. */
export function summarizeToolGroup(steps: ToolStep[]): ToolGroup {
  const named = steps.find((s) => s.name);
  const toolName = named?.name || steps.find((s) => s.kind === "start")?.name || "tool";
  const done = [...steps].reverse().find((s) => s.kind === "done");
  const pending = steps.some((s) => s.kind === "approval-pending");
  const approved = steps.some((s) => s.kind === "approval" && s.ok === true);
  const denied = steps.some((s) => s.kind === "approval" && s.ok === false);
  let status: ToolGroup["status"] = "neutral";
  if (done) status = done.ok ? "ok" : "err";
  else if (approved) status = "ok";
  else if (denied) status = "err";
  else if (pending) status = "pending";
  else if (steps.some((s) => s.kind === "start")) status = "running";
  else if (steps.some((s) => s.kind === "warn")) status = "warn";
  const ms = done?.ms || null;
  const args = done?.args || steps.find((s) => s.args)?.args || null;
  return { steps, toolName, status, ms, args };
}

/** Pair tool start/done rows — parallel tools interleave `→` before all `✓`. */
export function splitToolStepGroups(steps: ToolStep[]): ToolStep[][] {
  const pending: { steps: ToolStep[] }[] = [];
  const groups: ToolStep[][] = [];

  const pushGroup = (stepList: ToolStep[]) => {
    if (stepList.length) groups.push(stepList);
  };

  const matchPendingStart = (done: ToolStep): number => {
    const toolName = done.name;
    if (!toolName) return -1;
    // Prefer matching args_short so parallel same-name tools don't cross.
    if (done.args) {
      for (let i = 0; i < pending.length; i++) {
        const start = pending[i].steps.find((s) => s.kind === "start");
        if (start?.name === toolName && start.args === done.args) return i;
      }
    }
    for (let i = 0; i < pending.length; i++) {
      const start = pending[i].steps.find((s) => s.kind === "start");
      if (start?.name === toolName) return i;
    }
    return -1;
  };

  for (const step of steps) {
    if (step.kind === "start") {
      pending.push({ steps: [step] });
      continue;
    }
    if (step.kind === "done") {
      const matchIdx = matchPendingStart(step);
      if (matchIdx >= 0) {
        const group = pending.splice(matchIdx, 1)[0];
        group.steps.push(step);
        pushGroup(group.steps);
      } else {
        pushGroup([step]);
      }
      continue;
    }
    if (step.kind === "approval") {
      let approvalIdx = -1;
      if (step.name) {
        for (let i = 0; i < pending.length; i++) {
          const start = pending[i].steps.find((s) => s.kind === "start");
          if (start?.name === step.name) {
            approvalIdx = i;
            break;
          }
        }
      }
      if (approvalIdx >= 0) {
        pending[approvalIdx].steps.push(step);
      } else if (pending.length) {
        pending[pending.length - 1].steps.push(step);
      } else {
        pushGroup([step]);
      }
      continue;
    }
    // interim / reasoning / warn / approval-pending / meta — attach to last pending or last group
    if (pending.length) {
      pending[pending.length - 1].steps.push(step);
    } else if (groups.length) {
      groups[groups.length - 1].push(step);
    } else {
      pushGroup([step]);
    }
  }

  for (const g of pending) {
    pushGroup(g.steps);
  }
  return groups;
}

// --- Line parsing ---

export function parseMessage(line: string, lineIndex: number): ChatMessage {
  if (line.startsWith("you> "))
    return { role: "you", badge: "You", body: line.slice(5), lineIndex, md: true };
  if (line.startsWith("assistant> "))
    return {
      role: "assistant",
      badge: "AI",
      body: line.slice(11),
      lineIndex,
      md: true,
    };
  if (line.startsWith("system> "))
    return { role: "system", badge: "system", body: line.slice(8), lineIndex, md: false };
  if (line.startsWith("error> "))
    return { role: "error", badge: "error", body: line.slice(7), lineIndex, md: false };
  if (line.startsWith("chat> "))
    return { role: "meta", badge: "chat", body: line.slice(6), lineIndex, md: false };
  if (line.startsWith("  ✓ "))
    return { role: "tool", badge: "✓", body: line.slice(4), lineIndex, md: false };
  if (line.startsWith("  → "))
    return { role: "tool", badge: "→", body: line.slice(4), lineIndex, md: false };
  if (line.startsWith("  ✗ "))
    return { role: "tool", badge: "✗", body: line.slice(4), lineIndex, md: false };
  if (line.startsWith("  ⚠ "))
    return { role: "tool", badge: "⚠", body: line.slice(4), lineIndex, md: false };
  if (line.startsWith("  ⏳ "))
    return { role: "tool", badge: "⏳", body: line.slice(4), lineIndex, md: false };
  if (line.startsWith("  … "))
    return { role: "tool", badge: "…", body: line.slice(4), lineIndex, md: false };
  return { role: "meta", badge: "·", body: line, lineIndex, md: false };
}

function splitToolCall(body: string): { name: string; args: string | null } {
  const m = body.match(/^([\w-]+)(?:\((.*)\))?$/);
  return { name: m?.[1] || body, args: m?.[2] || null };
}

function splitToolDone(body: string): { name: string; args: string | null; ms: string | null } {
  const msM = body.match(/\((\d+)ms\)\s*$/);
  const ms = msM ? msM[1] : null;
  const rest = msM ? body.slice(0, msM.index).trim() : body;
  const call = splitToolCall(rest);
  return { ...call, ms };
}

export function parseToolStep(
  line: string,
  index: number,
  outputs: Record<string, string>,
  originals: Record<string, string> = {},
): ToolStep {
  const output = outputs[String(index)] ?? outputs[index] ?? null;
  const original = originals[String(index)] ?? originals[index] ?? null;
  if (line.startsWith("  → ")) {
    const body = line.slice(4);
    return { kind: "start", text: body, index, ...splitToolCall(body) };
  }
  if (line.startsWith("  ⏳ ")) {
    return { kind: "approval-pending", text: line.slice(4), index, ok: null };
  }
  if (line.startsWith("  ✓ ") || line.startsWith("  ✗ ")) {
    const ok = line.startsWith("  ✓ ");
    const body = line.slice(4);
    if (/^approval (resolved|approved|denied|failed)/i.test(body)) {
      return { kind: "approval", text: body, index, ok };
    }
    return { kind: "done", text: body, index, ok, output, ...splitToolDone(body) };
  }
  if (line.startsWith("  ⚠ ")) {
    return { kind: "warn", text: line.slice(4), index };
  }
  if (line.startsWith("  … ")) {
    return { kind: "reasoning", text: line.slice(4), index, output, original };
  }
  if (line.startsWith("chat> ")) {
    return { kind: "meta", text: line.slice(6), index };
  }
  const p = parseMessage(line, index);
  return { kind: "meta", text: p.body, index };
}

function isToolStepLine(line: string): boolean {
  return (
    line.startsWith("  → ") ||
    line.startsWith("  ✓ ") ||
    line.startsWith("  ✗ ") ||
    line.startsWith("  ⚠ ") ||
    line.startsWith("  ⏳ ") ||
    line.startsWith("  … ")
  );
}

function peekSignificantLine(lines: string[], fromIndex: number, direction: number): string | null {
  for (
    let i = fromIndex + direction;
    direction < 0 ? i >= 0 : i < lines.length;
    i += direction
  ) {
    const line = lines[i];
    if (!line.trim()) continue;
    return line;
  }
  return null;
}

/** Short assistant narration between tool calls in the same turn (not the final reply). */
function isInterimAssistantInToolRun(lines: string[], index: number): boolean {
  const line = lines[index];
  if (!line.startsWith("assistant> ")) return false;
  const body = line.slice(11).trim();
  if (!body || body.length > 800 || body.startsWith("{")) return false;
  if (/^tool_result\(/i.test(body)) return false;
  const prev = peekSignificantLine(lines, index, -1);
  if (!prev || !isToolTranscriptLine(prev)) return false;
  const next = peekSignificantLine(lines, index, 1);
  if (!next) return false;
  if (next.startsWith("you> ") || next.startsWith("error> ")) return false;
  return isToolTranscriptLine(next);
}

function isToolTranscriptLine(line: string): boolean {
  return isToolStepLine(line) || line.startsWith("chat> ");
}

/** Normalize reasoning text (strip "[agent reasoning summary]" prefix etc.). */
export function normalizeReasoningText(text: string | null | undefined): string {
  if (!text) return "";
  let s = String(text).trim();
  s = s.replace(/^\[agent reasoning summary\]\s*/i, "");
  s = s.replace(/^reasoning:\s*/i, "");
  return s.trim();
}

/** True when a separate original exists and differs from the summary body. */
export function reasoningHasDistinctOriginal(
  summary: string,
  original: string | null | undefined,
): boolean {
  if (!original?.trim()) return false;
  return normalizeReasoningText(original) !== normalizeReasoningText(summary);
}

function getToolOutput(index: number, outputs: Record<string, string>): string | null {
  return outputs[String(index)] ?? outputs[index] ?? null;
}

function isPrimaryBlock(parsed: ChatMessage): boolean {
  return parsed.role === "you" || parsed.role === "assistant" || parsed.role === "error";
}

type RawBlock =
  | { type: "message"; message: ChatMessage; index: number }
  | {
      type: "reasoning";
      reasoningText: string;
      reasoningOriginal?: string;
      index: number;
    }
  | {
      type: "tool-group";
      steps: ToolStep[];
      index: number;
      toolName: string;
      status: ToolGroup["status"];
      ms: string | null;
      args: string | null;
    };

function pushToolStepBlocks(
  blocks: RawBlock[],
  steps: ToolStep[],
  outputs: Record<string, string>,
  originals: Record<string, string>,
) {
  if (!steps.length) return;
  if (steps.every((s) => s.kind === "reasoning")) {
    const fullText = steps
      .map((s) => getToolOutput(s.index, outputs) || s.text)
      .filter(Boolean)
      .map(normalizeReasoningText)
      .join("\n\n");
    if (fullText) {
      const firstIndex = steps[0].index;
      const original = getToolOutput(firstIndex, originals);
      blocks.push({
        type: "reasoning",
        reasoningText: fullText,
        reasoningOriginal: original || undefined,
        index: firstIndex,
      });
    }
    return;
  }
  if (steps.length === 1 && steps[0].kind === "meta") {
    blocks.push({
      type: "message",
      message: {
        role: "system",
        badge: "system",
        body: steps[0].text,
        lineIndex: steps[0].index,
        md: false,
      },
      index: steps[0].index,
    });
    return;
  }
  for (const groupSteps of splitToolStepGroups(steps)) {
    if (groupSteps.every((s) => s.kind === "reasoning")) {
      const fullText = groupSteps
        .map((s) => getToolOutput(s.index, outputs) || s.text)
        .filter(Boolean)
        .map(normalizeReasoningText)
        .join("\n\n");
      if (fullText) {
        const firstIndex = groupSteps[0].index;
        const original = getToolOutput(firstIndex, originals);
        blocks.push({
          type: "reasoning",
          reasoningText: fullText,
          reasoningOriginal: original || undefined,
          index: firstIndex,
        });
      }
    } else if (groupSteps.length === 1 && groupSteps[0].kind === "meta") {
      blocks.push({
        type: "message",
        message: {
          role: "system",
          badge: "system",
          body: groupSteps[0].text,
          lineIndex: groupSteps[0].index,
          md: false,
        },
        index: groupSteps[0].index,
      });
    } else {
      const summarized = summarizeToolGroup(groupSteps);
      blocks.push({
        type: "tool-group",
        index: groupSteps[0].index,
        ...summarized,
      });
    }
  }
}

/** Mirrors legacy app.js::buildMessageBlocks — one tool run per user turn. */
function buildMessageBlocks(
  lines: string[],
  outputs: Record<string, string>,
  originals: Record<string, string>,
): RawBlock[] {
  const blocks: RawBlock[] = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      i++;
      continue;
    }
    const parsed = parseMessage(line, i);
    if (isPrimaryBlock(parsed)) {
      blocks.push({ type: "message", message: parsed, index: i });
      i++;
      continue;
    }
    if (line.startsWith("chat> ")) {
      blocks.push({
        type: "message",
        message: {
          role: "system",
          badge: "chat",
          body: line.slice(6),
          lineIndex: i,
          md: false,
        },
        index: i,
      });
      i++;
      continue;
    }
    const steps: ToolStep[] = [];
    while (i < lines.length) {
      const l = lines[i];
      if (!l.trim()) {
        i++;
        continue;
      }
      if (l.startsWith("you> ") || l.startsWith("error> ")) break;
      if (l.startsWith("assistant> ")) {
        if (isInterimAssistantInToolRun(lines, i)) {
          steps.push({ kind: "interim", text: l.slice(11).trim(), index: i });
          i++;
          continue;
        }
        break;
      }
      if (l.startsWith("chat> ")) break;
      if (l.startsWith("system> ")) {
        if (steps.length) {
          pushToolStepBlocks(blocks, steps, outputs, originals);
          steps.length = 0;
        }
        blocks.push({
          type: "message",
          message: {
            role: "system",
            badge: "system",
            body: l.slice(8),
            lineIndex: i,
            md: false,
          },
          index: i,
        });
        i++;
        continue;
      }
      steps.push(parseToolStep(l, i, outputs, originals));
      i++;
    }
    pushToolStepBlocks(blocks, steps, outputs, originals);
  }
  return blocks;
}

/** Merge 3+ consecutive completed tool groups into one compact strip (legacy). */
function mergeConsecutiveToolGroups(blocks: RawBlock[]): ChatBlock[] {
  const out: ChatBlock[] = [];
  let run: Extract<RawBlock, { type: "tool-group" }>[] = [];
  let key = 0;

  const flush = () => {
    if (!run.length) return;
    const batchId = `tb-${run[0].index ?? 0}-${run.length}`;
    if (run.length >= 3) {
      const groups = run.map((g) => summarizeToolGroup(g.steps));
      out.push({
        type: "tool-batch",
        groups,
        steps: run.flatMap((g) => g.steps),
        batchId,
        key: batchId,
      });
    } else {
      for (const g of run) {
        out.push({
          type: "tool-group",
          group: summarizeToolGroup(g.steps),
          steps: g.steps,
          key: `tg-${g.index}-${key++}`,
        });
      }
    }
    run = [];
  };

  for (const b of blocks) {
    const batchable =
      b.type === "tool-group" &&
      (b.status === "ok" || b.status === "err" || b.status === "warn" || b.status === "neutral");
    if (batchable) {
      run.push(b);
    } else {
      flush();
      if (b.type === "message") {
        out.push({ type: "message", message: b.message, key: `m-${b.index}-${key++}` });
      } else if (b.type === "reasoning") {
        out.push({
          type: "reasoning",
          reasoningText: b.reasoningText,
          reasoningOriginal: b.reasoningOriginal,
          key: `r-${b.index}-${key++}`,
        });
      } else if (b.type === "tool-group") {
        out.push({
          type: "tool-group",
          group: summarizeToolGroup(b.steps),
          steps: b.steps,
          key: `tg-${b.index}-${key++}`,
        });
      }
    }
  }
  flush();
  return out;
}

/** Group chat_lines into blocks — mirrors legacy buildMessageBlocks + mergeConsecutiveToolGroups. */
export function buildChatBlocks(
  lines: string[],
  outputs: Record<string, string>,
  originals: Record<string, string> = {},
): ChatBlock[] {
  return mergeConsecutiveToolGroups(buildMessageBlocks(lines, outputs, originals));
}

/** One agent turn: optional user message + process steps + final answer. */
export interface AgentTurn {
  key: string;
  user?: ChatBlock;
  process: ChatBlock[];
  answer?: ChatBlock;
}

export type ChatHistoryItem =
  | { type: "turn"; turn: AgentTurn }
  | { type: "block"; block: ChatBlock };

function isUserBlock(block: ChatBlock): boolean {
  return block.type === "message" && block.message?.role === "you";
}

function isAssistantBlock(block: ChatBlock): boolean {
  return (
    block.type === "message" &&
    (block.message?.role === "assistant" || block.message?.role === "error")
  );
}

function isProcessBlock(block: ChatBlock): boolean {
  return (
    block.type === "reasoning" ||
    block.type === "tool-group" ||
    block.type === "tool-batch"
  );
}

function isStandaloneBlock(block: ChatBlock): boolean {
  return (
    block.type === "message" &&
    (block.message?.role === "system" || block.message?.role === "meta")
  );
}

/** True when a later assistant in the same turn should be treated as interim (not final). */
function assistantIsInterim(blocks: ChatBlock[], index: number): boolean {
  for (let j = index + 1; j < blocks.length; j++) {
    const next = blocks[j];
    if (isUserBlock(next) || isStandaloneBlock(next)) return false;
    if (isProcessBlock(next) || isAssistantBlock(next)) return true;
  }
  return false;
}

function collectAgentSegment(
  blocks: ChatBlock[],
  start: number,
): { process: ChatBlock[]; answer?: ChatBlock; next: number } {
  const process: ChatBlock[] = [];
  let answer: ChatBlock | undefined;
  let i = start;
  while (i < blocks.length) {
    const b = blocks[i];
    if (isUserBlock(b) || isStandaloneBlock(b)) break;
    if (isAssistantBlock(b)) {
      if (assistantIsInterim(blocks, i)) {
        process.push(b);
        i++;
      } else {
        answer = b;
        i++;
      }
    } else if (isProcessBlock(b)) {
      process.push(b);
      i++;
    } else {
      break;
    }
  }
  return { process, answer, next: i };
}

/** Group flat blocks into user messages + agent turn cards (Phase 1 layout). */
export function groupIntoTurns(blocks: ChatBlock[]): ChatHistoryItem[] {
  const items: ChatHistoryItem[] = [];
  let i = 0;
  let turnKey = 0;

  const pushTurn = (
    user: ChatBlock | undefined,
    process: ChatBlock[],
    answer: ChatBlock | undefined,
  ) => {
    if (!user && process.length === 0 && !answer) return;
    items.push({
      type: "turn",
      turn: {
        key: `turn-${turnKey++}`,
        user,
        process,
        answer,
      },
    });
  };

  while (i < blocks.length) {
    const block = blocks[i];
    if (isStandaloneBlock(block)) {
      items.push({ type: "block", block });
      i++;
      continue;
    }
    if (isUserBlock(block)) {
      const user = block;
      i++;
      const seg = collectAgentSegment(blocks, i);
      pushTurn(user, seg.process, seg.answer);
      i = seg.next;
      continue;
    }
    const seg = collectAgentSegment(blocks, i);
    if (seg.process.length > 0 || seg.answer) {
      pushTurn(undefined, seg.process, seg.answer);
    }
    i = seg.next > i ? seg.next : i + 1;
  }
  return items;
}

/**
 * While a turn is in flight, LiveZone owns the agent process/answer.
 * Keep only the user message of the trailing incomplete turn in history so
 * the stream reads as one continuous conversation (no duplicated process UI).
 */
export function trimInFlightHistoryItems(
  items: ChatHistoryItem[],
  chatBusy: boolean,
): ChatHistoryItem[] {
  if (!chatBusy || items.length === 0) return items;
  const last = items[items.length - 1];
  if (last.type !== "turn") return items;

  // Trailing agent-only fragment (process without final answer) → drop; LiveZone shows it.
  if (!last.turn.user && !last.turn.answer) {
    return items.slice(0, -1);
  }

  // Current user turn still running → keep user, clear process/answer for LiveZone.
  if (last.turn.user && !last.turn.answer) {
    if (last.turn.process.length === 0) return items;
    return [
      ...items.slice(0, -1),
      {
        type: "turn",
        turn: {
          ...last.turn,
          process: [],
          answer: undefined,
        },
      },
    ];
  }

  return items;
}

/** Trailing user turn with no answer yet — LiveZone should nest in the same chat-turn. */
export function isInFlightUserTurn(item: ChatHistoryItem): boolean {
  return (
    item.type === "turn" &&
    !!item.turn.user &&
    !item.turn.answer &&
    item.turn.process.length === 0
  );
}

export interface TurnProcessStats {
  tools: number;
  thoughts: number;
}

export function turnProcessDurationMs(process: ChatBlock[]): number | null {
  let total = 0;
  let found = false;
  for (const b of process) {
    const groups =
      b.type === "tool-batch"
        ? b.groups ?? []
        : b.type === "tool-group" && b.group
          ? [b.group]
          : [];
    for (const g of groups) {
      const ms = Number.parseInt(String(g.ms ?? "").trim(), 10);
      if (Number.isFinite(ms) && ms >= 0) {
        total += ms;
        found = true;
      }
    }
  }
  return found ? total : null;
}

export function formatDurationMs(ms: number): string {
  if (ms < 1000) return `${ms}ms`;
  const seconds = ms / 1000;
  if (seconds < 60) return `${seconds.toFixed(1)}s`;
  const minutes = Math.floor(seconds / 60);
  const rem = Math.round(seconds % 60);
  return rem > 0 ? `${minutes}m ${rem}s` : `${minutes}m`;
}

export function turnProcessStats(process: ChatBlock[]): TurnProcessStats {
  let tools = 0;
  let thoughts = 0;
  for (const b of process) {
    if (b.type === "reasoning") {
      thoughts++;
    } else if (b.type === "tool-group") {
      tools++;
    } else if (b.type === "tool-batch") {
      tools += b.groups?.length ?? 1;
    } else if (b.type === "message") {
      thoughts++;
    }
  }
  return { tools, thoughts };
}

export function formatTurnProcessSummary(
  stats: TurnProcessStats,
  durationMs?: number | null,
  failedTools = 0,
): string {
  const parts: string[] = [];
  if (stats.tools > 0) {
    if (failedTools > 0) {
      parts.push(`${stats.tools} 次工具调用 · ${failedTools} 失败`);
    } else {
      parts.push(`${stats.tools} 次工具调用`);
    }
  }
  if (stats.thoughts > 0) {
    parts.push(`${stats.thoughts} 次思考`);
  }
  if (durationMs != null && durationMs > 0) {
    parts.push(formatDurationMs(durationMs));
  }
  return parts.join(" · ");
}

/** Count tool groups that ended in error (for summary line). */
export function countFailedToolGroups(process: ChatBlock[]): number {
  let n = 0;
  for (const b of process) {
    const groups =
      b.type === "tool-batch"
        ? b.groups ?? []
        : b.type === "tool-group" && b.group
          ? [b.group]
          : [];
    for (const g of groups) {
      if (g.status === "err") n++;
    }
  }
  return n;
}

export interface MessageStats {
  blocks: number;
  you: number;
  ai: number;
  tools: number;
  reasoning: number;
}

/** Block counts for the messages header (legacy messageStatsFromLines). */
export function messageStatsFromBlocks(blocks: ChatBlock[]): MessageStats {
  const toolCount =
    blocks.filter((b) => b.type === "tool-group").length +
    blocks.filter((b) => b.type === "tool-batch").reduce(
      (n, b) => n + (b.groups?.length || 0),
      0,
    );
  return {
    blocks: blocks.length,
    you: blocks.filter((b) => b.type === "message" && b.message?.role === "you")
      .length,
    ai: blocks.filter(
      (b) => b.type === "message" && b.message?.role === "assistant",
    ).length,
    tools: toolCount,
    reasoning: blocks.filter((b) => b.type === "reasoning").length,
  };
}

export function formatMessageCount(stats: MessageStats): string {
  if (!stats.blocks) return "";
  const parts = [`${stats.blocks} blocks`];
  if (stats.you) parts.push(`${stats.you} you`);
  if (stats.ai) parts.push(`${stats.ai} ai`);
  if (stats.tools) parts.push(`${stats.tools} tools`);
  return parts.join(" · ");
}

export function formatTokens(n: number): string {
  if (n >= 10000) return (n / 1000).toFixed(1) + "k";
  if (n >= 1000) return (n / 1000).toFixed(2) + "k";
  return String(n);
}
