import * as Dialog from "@radix-ui/react-dialog";
import { useEffect, useMemo, useRef, useState } from "react";
import { AlertTriangle, Check, Ban } from "lucide-react";
import type { ApprovalDialog } from "../../store/protocol";
import { useStore } from "../../store/wsStore";
import { apiPost } from "../../lib/api";
import {
  parseApprovalDescription,
  buildApprovalPayloadBlocks,
  withReviewRawFallback,
} from "./parser";
import ApprovalReason from "./ApprovalReason";

export default function ApprovalModal() {
  const dialog = useStore((s) => s.approval_dialog);
  const dismiss = useStore((s) => s.dismissApprovalDialog);
  if (!dialog) return null;
  return <ModalInner dialog={dialog} onDismiss={dismiss} />;
}

function ModalInner({ dialog, onDismiss }: { dialog: ApprovalDialog; onDismiss: () => void }) {
  const parsed = useMemo(
    () =>
      withReviewRawFallback(
        parseApprovalDescription(dialog.description, dialog.tool_name),
        dialog.tool_args_json,
      ),
    [dialog.description, dialog.tool_name, dialog.tool_args_json],
  );
  const payloadBlocks = useMemo(
    () => buildApprovalPayloadBlocks(dialog.tool_name, dialog.tool_args_json),
    [dialog.tool_name, dialog.tool_args_json],
  );
  const rejectRecommended = parsed.verdict === "REJECT";
  // Hung-arm display only: the server is the single clock. The Approve button
  // unlocks only once snapshot `approve_armed` flips true, so a client-side
  // timer can never race the server's own arm gate.
  const [armMsLeft, setArmMsLeft] = useState<number>(
    Number(dialog.approve_arm_ms_remaining) || 0,
  );
  const [denyReason, setDenyReason] = useState("");
  const armed = dialog.approve_armed;
  const lastIdRef = useRef<string | null>(null);

  useEffect(() => {
    if (lastIdRef.current !== dialog.id) {
      lastIdRef.current = dialog.id;
      setDenyReason("");
    }
    // Keep the countdown in sync with arm-poll snapshots (incl. the final
    // unlock frame where remaining drops to 0 / armed flips true).
    setArmMsLeft(Number(dialog.approve_arm_ms_remaining) || 0);
  }, [dialog.id, dialog.approve_arm_ms_remaining]);

  const onApprove = () => {
    if (!armed || dialog.deciding) return;
    void apiPost(`/api/approvals/${dialog.id}`, { approve: true });
  };
  const onDeny = () => {
    if (dialog.deciding) return;
    void apiPost(`/api/approvals/${dialog.id}`, {
      approve: false,
      decision_reason: denyReason.trim() || undefined,
    });
  };

  // Sub-second arm delay (200ms) — show ms so we don't freeze on "~1s".
  const okLabel = armed
    ? rejectRecommended
      ? "Approve anyway"
      : "Approve"
    : armMsLeft > 0
      ? `Approve (~${Math.max(1, Math.ceil(armMsLeft / 1000))}s)`
      : "Approve…";

  return (
    <Dialog.Root open>
      <Dialog.Portal>
        <Dialog.Content
          className="approval-modal"
          onPointerDownOutside={(e) => {
            // Dismiss without deciding — note the dialog stays pending and can
            // be resolved in the Approvals tab. Never auto-deny on a misclick.
            if (!dialog.deciding) {
              e.preventDefault();
              onDismiss();
            }
          }}
          onEscapeKeyDown={(e) => {
            if (!dialog.deciding) {
              e.preventDefault();
              onDismiss();
            }
          }}
          aria-describedby={undefined}
        >
          <div
            className={`approval-box${rejectRecommended ? " verdict-reject" : ""}`}
            onClick={(e) => e.stopPropagation()}
          >
            <div className="approval-head">
              <div className="approval-head-icon" aria-hidden>
                <AlertTriangle size={20} />
              </div>
              <div className="approval-head-text">
                <Dialog.Title asChild>
                  <h3>{dialog.deciding ? "Processing…" : "Approval required"}</h3>
                </Dialog.Title>
                <div className="approval-subtitle">
                  Mutating tool needs your confirmation
                </div>
                <Dialog.Description className="sr-only">
                  Mutating tool {parsed.toolName} needs your confirmation.
                </Dialog.Description>
              </div>
            </div>

            <div className="approval-tool-row">
              <span className="approval-tool-label">Tool</span>
              <code className="approval-tool-name">{parsed.toolName}</code>
            </div>

            <div className="approval-scroll">
              {payloadBlocks.length > 0 && (
                <div className="approval-payload">
                  {payloadBlocks.map((b) => (
                    <div key={b.label} className="approval-payload-block">
                      <div className="approval-payload-label">{b.label}</div>
                      <pre className="approval-payload-pre">{b.text}</pre>
                    </div>
                  ))}
                </div>
              )}

              <div className="approval-detail">
                {parsed.source === "llm-review" && (
                  <div
                    className={`approval-verdict-banner verdict-${(parsed.verdict || "unknown").toLowerCase()}`}
                  >
                    <span className="approval-verdict-icon">
                      {parsed.verdict === "REJECT"
                        ? <Ban size={16} />
                        : parsed.verdict === "APPROVE"
                          ? <Check size={16} />
                          : <AlertTriangle size={16} />}
                    </span>
                    <div className="approval-verdict-text">
                      <strong>LLM safety review · {parsed.verdict || "REVIEW"}</strong>
                      <span>
                        {parsed.verdict === "REJECT"
                          ? "Automated review flagged risks — read before approving."
                          : "Review passed — confirm to proceed."}
                      </span>
                    </div>
                  </div>
                )}
                <ApprovalReason parsed={parsed} />
              </div>
            </div>

            {dialog.deciding ? (
              <div className="approval-wait">Sending decision…</div>
            ) : (
              <div className="approval-actions">
                <div className="approval-hint">
                  {rejectRecommended
                    ? "Deny is recommended when safety review rejected the action."
                    : "Mutating action — approve only if you trust this operation."}
                </div>
                <label className="approval-deny-reason">
                  <span>Reason for denial (optional)</span>
                  <textarea
                    value={denyReason}
                    onChange={(e) => setDenyReason(e.target.value)}
                    placeholder="Explain what should change before retrying"
                    rows={2}
                  />
                </label>
                <div className="approval-btn-row">
                  <button
                    type="button"
                    className={`btn ${rejectRecommended ? "btn-primary" : "btn-danger"}`}
                    onClick={onDeny}
                  >
                    {rejectRecommended ? "Deny (recommended)" : "Deny"}
                  </button>
                  <button
                    type="button"
                    className={`btn ${rejectRecommended ? "btn-warn" : "btn-primary"}`}
                    disabled={!armed}
                    onClick={onApprove}
                    aria-live="polite"
                  >
                    {okLabel}
                  </button>
                </div>
              </div>
            )}
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
