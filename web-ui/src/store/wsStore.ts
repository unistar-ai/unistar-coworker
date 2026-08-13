import { create } from "zustand";
import type {
  WebSnapshot,
  WebLivePatch,
  WebChatPatch,
  WsMessage,
} from "./protocol";
import { isLivePatch, isChatPatch, isSnapshot } from "./protocol";

type LiveTransportFields = Pick<
  WebLivePatch,
  | "chat_streaming"
  | "chat_reasoning"
  | "chat_tool_running"
  | "chat_tool_running_detail"
  | "chat_tool_pending"
  | "chat_turn_phase"
  | "chat_reasoning_compressing"
  | "chat_activity_flow"
>;

/** Live transport fields are only meaningful while a chat turn is in flight. */
function liveTransportFields(
  chatBusy: boolean,
  p: LiveTransportFields,
): LiveTransportFields {
  if (chatBusy) return p;
  return {
    chat_streaming: null,
    chat_reasoning: null,
    chat_tool_running: null,
    chat_tool_running_detail: null,
    chat_tool_pending: null,
    chat_turn_phase: null,
    chat_reasoning_compressing: false,
    chat_activity_flow: null,
  };
}

// Default snapshot used before the first WS message arrives. Mirrors the
// shape of a fresh AppState on the Rust side.
const DEFAULT_SNAPSHOT: WebSnapshot = {
  tab: "chat",
  tabs: [],
  status: "connecting…",
  engine_busy: false,
  engine_task_label: null,
  chat_enabled: true,
  chat_busy: false,
  chat_session_id: null,
  chat_lines: [],
  chat_tool_outputs: {},
  chat_reasoning_originals: {},
  chat_line_times: {},
  chat_assistant_ids: {},
  chat_history_revision: 0,
  chat_turn_parts: null,
  chat_history_turn_parts: {},
  chat_older_available: false,
  chat_lines_truncated: false,
  chat_older_in_store: false,
  chat_context_revision: 0,
  chat_streaming: null,
  chat_reasoning: null,
  chat_tool_running: null,
  chat_tool_running_detail: null,
  chat_tool_pending: null,
  chat_turn_phase: null,
  chat_reasoning_compressing: false,
  chat_activity_flow: null,
  chat_context_visible: false,
  chat_context: {
    turn: 0,
    message_tokens: 0,
    tools_tokens: 0,
    tools_body: "",
    tool_names: [],
    skills_tokens: 0,
    skill_blocks: [],
    input_budget: 60000,
    context_limit: 64000,
    message_count: 0,
    messages: [],
    runtime_context_revision: null,
    context_trimmed_turns: 0,
    context_summary_note: null,
  },
  chat_pending_approval: null,
  chat_pending_user_question: null,
  approval_dialog: null,
  approvals: [],
  log_filter: "all",
  logs: [],
  config_path: "",
  llm_model: "",
  llm_profile: null,
  llm_profile_options: [],
  llm_ok: false,
  llm_latency_ms: null,
  mcp_servers: [],
  auto_approve_mutations: false,
  ui_theme: "dark",
  app_version: "",
  upgrade_available: false,
  latest_release: null,
  release_url: null,
};

interface UiState {
  connected: boolean;
  reconnectAttempts: number;
  statusError: string | null;
  /** True once a snapshot (initial /api/state or first WS snapshot) has been
   * applied. Used by the StateGate to distinguish "still loading" from
   * "loaded but disconnected". */
  hasSnapshot: boolean;
  /** Server-side approval dialog id the user dismissed (closed without
   * deciding). The approval stays pending and can be acted on in the
   * Approvals tab; the modal won't reappear while this id is active. */
  dismissedApprovalId: string | null;
}

interface Store extends WebSnapshot, UiState {
  applySnapshot: (s: WebSnapshot) => void;
  applyLivePatch: (p: WebLivePatch) => void;
  applyChatPatch: (p: WebChatPatch) => void;
  applyWsMessage: (m: WsMessage) => void;
  setConnection: (connected: boolean, attempts: number) => void;
  setStatusError: (msg: string | null) => void;
  setTab: (tab: string) => void;
  /** Chat input draft — persisted across tab switches in the store. */
  chatDraft: string;
  setChatDraft: (draft: string) => void;
  /** Close the approval modal without deciding. */
  dismissApprovalDialog: () => void;
}

/** A dialog the user dismissed stays hidden until a *different* dialog id
 * arrives; a new approval re-shows the modal and resets the dismissal. */
function resolveDialog(
  dialog: WebSnapshot["approval_dialog"],
  dismissedId: string | null,
): { dialog: WebSnapshot["approval_dialog"]; dismissedId: string | null } {
  if (!dialog) {
    return { dialog: null, dismissedId: null };
  }
  if (dismissedId !== null && dialog.id === dismissedId) {
    return { dialog: null, dismissedId };
  }
  return { dialog, dismissedId: null };
}

export const useStore = create<Store>((set) => ({
  ...DEFAULT_SNAPSHOT,
  connected: false,
  reconnectAttempts: 0,
  statusError: null,
  hasSnapshot: false,
  dismissedApprovalId: null,
  chatDraft: "",

  applySnapshot: (s) =>
    set((state) => {
      const { dialog, dismissedId } = resolveDialog(
        s.approval_dialog,
        state.dismissedApprovalId,
      );
      return {
        ...s,
        approval_dialog: dialog,
        dismissedApprovalId: dismissedId,
        connected: true,
        reconnectAttempts: 0,
        hasSnapshot: true,
      };
    }),

  applyLivePatch: (p) =>
    set(() => ({
      status: p.status,
      chat_busy: p.chat_busy,
      ...liveTransportFields(p.chat_busy, p),
    })),

  applyChatPatch: (p) =>
    set((state) => {
      const { dialog, dismissedId } = resolveDialog(
        p.approval_dialog,
        state.dismissedApprovalId,
      );
      return {
        status: p.status,
        chat_busy: p.chat_busy,
        chat_session_id: p.chat_session_id ?? state.chat_session_id,
        chat_lines: p.chat_lines,
        chat_tool_outputs: p.chat_tool_outputs,
        chat_reasoning_originals: p.chat_reasoning_originals,
        chat_line_times: p.chat_line_times ?? {},
        chat_assistant_ids: p.chat_assistant_ids,
        chat_history_revision: p.chat_history_revision,
        chat_turn_parts: p.chat_turn_parts ?? null,
        chat_history_turn_parts: p.chat_history_turn_parts ?? {},
        chat_older_available: p.chat_older_available,
        chat_lines_truncated: p.chat_lines_truncated ?? false,
        chat_older_in_store: p.chat_older_in_store ?? false,
        chat_context_revision: p.chat_context_revision,
        ...liveTransportFields(p.chat_busy, p),
        chat_context_visible: p.chat_context_visible,
        chat_context: p.chat_context,
        chat_pending_approval: p.chat_pending_approval,
        chat_pending_user_question: p.chat_pending_user_question,
        approval_dialog: dialog,
        dismissedApprovalId: dismissedId,
      };
    }),

  applyWsMessage: (m) => {
    if (isSnapshot(m)) {
      set((state) => {
        const { dialog, dismissedId } = resolveDialog(
          m.approval_dialog,
          state.dismissedApprovalId,
        );
        return {
          ...m,
          approval_dialog: dialog,
          dismissedApprovalId: dismissedId,
          connected: true,
          reconnectAttempts: 0,
          hasSnapshot: true,
        };
      });
    } else if (isLivePatch(m)) {
      set(() => ({
        status: m.status,
        chat_busy: m.chat_busy,
        chat_streaming: m.chat_streaming,
        chat_reasoning: m.chat_reasoning,
        chat_tool_running: m.chat_tool_running,
        chat_tool_running_detail: m.chat_tool_running_detail,
        chat_tool_pending: m.chat_tool_pending,
        chat_turn_phase: m.chat_turn_phase,
        chat_reasoning_compressing: m.chat_reasoning_compressing,
        chat_activity_flow: m.chat_activity_flow,
      }));
    } else if (isChatPatch(m)) {
      set((state) => {
        const { dialog, dismissedId } = resolveDialog(
          m.approval_dialog,
          state.dismissedApprovalId,
        );
        return {
          status: m.status,
          chat_busy: m.chat_busy,
          chat_session_id: m.chat_session_id ?? state.chat_session_id,
          chat_lines: m.chat_lines,
          chat_tool_outputs: m.chat_tool_outputs,
          chat_reasoning_originals: m.chat_reasoning_originals,
          chat_line_times: m.chat_line_times ?? {},
          chat_assistant_ids: m.chat_assistant_ids,
          chat_history_revision: m.chat_history_revision,
          chat_turn_parts: m.chat_turn_parts ?? null,
          chat_history_turn_parts: m.chat_history_turn_parts ?? {},
          chat_older_available: m.chat_older_available,
          chat_lines_truncated: m.chat_lines_truncated ?? false,
          chat_older_in_store: m.chat_older_in_store ?? false,
          chat_context_revision: m.chat_context_revision,
          chat_streaming: m.chat_streaming,
          chat_reasoning: m.chat_reasoning,
          chat_tool_running: m.chat_tool_running,
          chat_tool_running_detail: m.chat_tool_running_detail,
          chat_tool_pending: m.chat_tool_pending,
          chat_turn_phase: m.chat_turn_phase,
          chat_reasoning_compressing: m.chat_reasoning_compressing,
          chat_activity_flow: m.chat_activity_flow,
          chat_context_visible: m.chat_context_visible,
          chat_context: m.chat_context,
          chat_pending_approval: m.chat_pending_approval,
          chat_pending_user_question: m.chat_pending_user_question,
          approval_dialog: dialog,
          dismissedApprovalId: dismissedId,
        };
      });
    }
  },

  setConnection: (connected, attempts) =>
    set({ connected, reconnectAttempts: attempts }),

  setStatusError: (msg) => set({ statusError: msg }),

  // Optimistic tab switch — immediately update local state so the Radix Tabs
  // component reflects the change before the WS snapshot arrives.
  setTab: (tab: string) => set({ tab }),
  setChatDraft: (draft: string) => set({ chatDraft: draft }),
  dismissApprovalDialog: () =>
    set((state) => ({
      dismissedApprovalId: state.approval_dialog?.id ?? state.dismissedApprovalId,
      approval_dialog: null,
    })),
}));
