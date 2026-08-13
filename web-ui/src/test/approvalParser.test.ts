import { describe, it, expect } from "vitest";
import {
  parseApprovalDescription,
  approvalReasonLines,
  classifyReasonDisplayItems,
  buildApprovalPayloadBlocks,
  withReviewRawFallback,
} from "../tabs/approvals/parser";

describe("parseApprovalDescription / approvalReasonLines", () => {
  it("maps legacy reason=command to friendly text", () => {
    const d =
      "Chat: bash_run — LLM safety review REJECT (reason=gh api repos/foo -q '.name')";
    const parsed = parseApprovalDescription(d);
    expect(parsed.source).toBe("llm-review");
    expect(approvalReasonLines(parsed)).toEqual([
      "Automated safety check flagged this command — see COMMAND above.",
    ]);
  });

  it("shows fallback text from new Rust formatter", () => {
    const d =
      "Chat: bash_run — LLM safety review REJECT (Automated safety check rejected this action — see the command/payload above.)";
    const parsed = parseApprovalDescription(d);
    expect(approvalReasonLines(parsed)[0]).toContain("see the command");
  });

  it("shows policy Reason for harness issue_add_label (not Chat: title)", () => {
    const d =
      "Chat: add label `approval-ui-test` to issue #1 (acme/widget)";
    const parsed = parseApprovalDescription(d, "issue_add_label");
    expect(parsed.source).toBe("human");
    const lines = approvalReasonLines(parsed);
    expect(lines).toHaveLength(1);
    expect(lines[0]).not.toMatch(/^Chat:/);
    expect(lines[0]).toMatch(/label/i);
    expect(lines[0]).toMatch(/confirmation/i);
  });

  it("shows policy Reason for MCP description", () => {
    const d = "Chat: MCP slack_post_message on mcp[slack]";
    const parsed = parseApprovalDescription(d, "mcp_tool");
    expect(parsed.source).toBe("human");
    expect(approvalReasonLines(parsed)[0]).toMatch(/MCP/);
  });

  it("splits multiple semicolon-separated issues", () => {
    const d =
      "Chat: bash_run — LLM safety review REJECT (HIGH_RISK: rm -rf; Use a safer path)";
    const parsed = parseApprovalDescription(d);
    expect(approvalReasonLines(parsed).length).toBe(2);
  });

  it("splits middle-dot joined issues from new Rust formatter", () => {
    const d =
      "Chat: bash_run — LLM safety review REJECT (HIGH_RISK_COMMAND: 路径越界 · Confirm carefully before approving.)";
    const parsed = parseApprovalDescription(d);
    const lines = approvalReasonLines(parsed);
    expect(lines.length).toBe(2);
    expect(lines[0]).toMatch(/路径越界/);
  });

  it("recovers issue text from legacy Fragment JSON dump", () => {
    const d =
      'Chat: bash_run — LLM safety review REJECT (SECURITY_VULNERABILITY: Safety review JSON was unparseable; escalated for human approval. Fragment: [{"line_number": 1, "code_snippet": "file /tmp/x", "risk_type": "HIGH_RISK_COMMAND", "description": "\\u547d\\u4ee4\\u7528\\u4e86\\u7528\\u8def\\u5f84"}]; Confirm the command/payload carefully before approving.)';
    const parsed = parseApprovalDescription(d);
    const items = classifyReasonDisplayItems(approvalReasonLines(parsed));
    const issueTexts = items
      .filter((i) => i.kind === "issue")
      .map((i) => ("riskType" in i && i.riskType ? `${i.riskType}: ${i.text}` : i.text))
      .join(" ");
    expect(issueTexts).toMatch(/命令/);
    expect(issueTexts).toMatch(/HIGH_RISK_COMMAND/);
    expect(issueTexts).not.toMatch(/Fragment:/);
    expect(issueTexts).not.toMatch(/unparseable/i);
    expect(items.some((i) => i.kind === "suggestion" && /Confirm the command/i.test(i.text))).toBe(
      true,
    );
  });

  it("expands numbered suggestions and classifies risk tags", () => {
    const d =
      "Chat: bash_run — LLM safety review REJECT (HIGH_RISK_COMMAND: 强制推送到 main; #1 使用 `--force-with-lease`; #2 先 fetch 再 rebase; #3 推送到 feature 分支)";
    const parsed = parseApprovalDescription(d);
    const lines = approvalReasonLines(parsed);
    expect(lines.length).toBeGreaterThanOrEqual(3);
    const items = classifyReasonDisplayItems(lines);
    expect(items[0]).toMatchObject({
      kind: "issue",
      riskType: "HIGH_RISK_COMMAND",
    });
    expect(items.filter((i) => i.kind === "suggestion").length).toBeGreaterThanOrEqual(2);
  });

  it("extracts safety review raw for debug when marker is present", () => {
    const d = [
      "Chat: bash_run — LLM safety review REJECT (REVIEW_UNPARSEABLE: Safety review output was incomplete)",
      "",
      "--- safety_review_raw ---",
      '{"verdict":"APPROVE","reason_code":"SUCCESS"',
    ].join("\n");
    const parsed = parseApprovalDescription(d);
    expect(parsed.source).toBe("llm-review");
    expect(parsed.verdict).toBe("REJECT");
    expect(parsed.reviewRaw).toContain('"verdict":"APPROVE"');
    expect(approvalReasonLines(parsed).join(" ")).not.toContain("safety_review_raw");
  });

  it("does not put _review_raw into payload blocks (shown under Reason only)", () => {
    const blocks = buildApprovalPayloadBlocks(
      "bash_run",
      JSON.stringify({
        command: "echo hi",
        _review_raw: "Decision policy: default APPROVE",
      }),
    );
    expect(blocks.map((b) => b.label)).toEqual(["Command"]);
    expect(blocks.some((b) => b.label === "Safety review raw")).toBe(false);
  });

  it("falls back to args _review_raw when description has no marker", () => {
    const parsed = withReviewRawFallback(
      parseApprovalDescription(
        "Chat: bash_run — LLM safety review REJECT (HIGH_RISK_COMMAND: force push)",
      ),
      JSON.stringify({ command: "git push -f", _review_raw: "raw dump here" }),
    );
    expect(parsed.reviewRaw).toBe("raw dump here");
  });
});
