import { create } from "zustand";
import { apiPost } from "../lib/api";
import type { ContextToolFocus } from "../tabs/chat/contextFocus";
import { toolNamesMatch } from "../tabs/chat/contextFocus";
import {
  enqueueFollowUp,
  moveFollowUp,
  promoteFollowUp,
  removeFollowUp,
  reorderFollowUp,
  shiftFollowUp,
  type FollowUpItem,
} from "../tabs/chat/followUpQueue";

export type { ContextToolFocus };
export { toolNamesMatch };
export type { FollowUpItem };

export type UserMessageStyle = "plain" | "bubble";

const USER_STYLE_KEY = "chat.userMessageStyle";
const TOOL_MD_KEY = "chat.toolMarkdown";
const COMPACT_TRANSCRIPT_KEY = "chat.desktopCompactTranscript";
const SHOW_REASONING_KEY = "chat.showReasoning";

function loadUserMessageStyle(): UserMessageStyle {
  try {
    const v = localStorage.getItem(USER_STYLE_KEY);
    if (v === "bubble" || v === "plain") return v;
  } catch {
    /* localStorage unavailable */
  }
  return "plain";
}

function loadToolMarkdown(): boolean {
  try {
    const v = localStorage.getItem(TOOL_MD_KEY);
    if (v === "0" || v === "false") return false;
    if (v === "1" || v === "true") return true;
  } catch {
    /* localStorage unavailable */
  }
  return true;
}

function loadDesktopCompactTranscript(): boolean {
  try {
    const v = localStorage.getItem(COMPACT_TRANSCRIPT_KEY);
    if (v === "1" || v === "true") return true;
  } catch {
    /* localStorage unavailable */
  }
  return false;
}

function loadShowReasoning(): boolean {
  try {
    const v = localStorage.getItem(SHOW_REASONING_KEY);
    if (v === "0" || v === "false") return false;
    if (v === "1" || v === "true") return true;
  } catch {
    /* localStorage unavailable */
  }
  return true;
}

/** Client-only UI state (not synced over WebSocket). */
export const useChatUiStore = create<{
  contextFocus: ContextToolFocus | null;
  /** Bumped on each open so re-clicking the same tool re-runs scroll. */
  contextFocusSeq: number;
  userMessageStyle: UserMessageStyle;
  /** When true, tool results that qualify as markdown are rendered as Markdown. */
  toolMarkdown: boolean;
  /** Tighter desktop transcript (yahu-style compact turns). */
  desktopCompactTranscript: boolean;
  /** When false, hide reasoning rows in process panels / live thinking. */
  showReasoning: boolean;
  /** Composer collapses secondary chrome while scrolled (yahu compact). */
  composerCompact: boolean;
  /** In-memory follow-up queue for the active session (not persisted). */
  followUpQueue: FollowUpItem[];
  openContextForTool: (focus: ContextToolFocus) => void;
  clearContextFocus: () => void;
  setUserMessageStyle: (style: UserMessageStyle) => void;
  toggleUserMessageStyle: () => void;
  setToolMarkdown: (enabled: boolean) => void;
  toggleToolMarkdown: () => void;
  setDesktopCompactTranscript: (enabled: boolean) => void;
  toggleDesktopCompactTranscript: () => void;
  setShowReasoning: (enabled: boolean) => void;
  toggleShowReasoning: () => void;
  setComposerCompact: (compact: boolean) => void;
  enqueueFollowUp: (text: string) => void;
  removeFollowUp: (id: string) => void;
  moveFollowUp: (id: string, direction: -1 | 1) => void;
  promoteFollowUp: (id: string) => void;
  reorderFollowUp: (fromIndex: number, toIndex: number) => void;
  shiftFollowUp: () => FollowUpItem | null;
  clearFollowUpQueue: () => void;
}>((set, get) => ({
  contextFocus: null,
  contextFocusSeq: 0,
  userMessageStyle: loadUserMessageStyle(),
  toolMarkdown: loadToolMarkdown(),
  desktopCompactTranscript: loadDesktopCompactTranscript(),
  showReasoning: loadShowReasoning(),
  composerCompact: false,
  followUpQueue: [],
  openContextForTool: (focus) => {
    void apiPost("/api/chat/context", { visible: true });
    set((s) => ({
      contextFocus: focus,
      contextFocusSeq: s.contextFocusSeq + 1,
    }));
  },
  clearContextFocus: () => set({ contextFocus: null }),
  setUserMessageStyle: (style) => {
    try {
      localStorage.setItem(USER_STYLE_KEY, style);
    } catch {
      /* localStorage unavailable */
    }
    set({ userMessageStyle: style });
  },
  toggleUserMessageStyle: () => {
    const next = get().userMessageStyle === "plain" ? "bubble" : "plain";
    get().setUserMessageStyle(next);
  },
  setToolMarkdown: (enabled) => {
    try {
      localStorage.setItem(TOOL_MD_KEY, enabled ? "1" : "0");
    } catch {
      /* localStorage unavailable */
    }
    set({ toolMarkdown: enabled });
  },
  toggleToolMarkdown: () => {
    get().setToolMarkdown(!get().toolMarkdown);
  },
  setDesktopCompactTranscript: (enabled) => {
    try {
      localStorage.setItem(COMPACT_TRANSCRIPT_KEY, enabled ? "1" : "0");
    } catch {
      /* localStorage unavailable */
    }
    set({ desktopCompactTranscript: enabled });
  },
  toggleDesktopCompactTranscript: () => {
    get().setDesktopCompactTranscript(!get().desktopCompactTranscript);
  },
  setShowReasoning: (enabled) => {
    try {
      localStorage.setItem(SHOW_REASONING_KEY, enabled ? "1" : "0");
    } catch {
      /* localStorage unavailable */
    }
    set({ showReasoning: enabled });
  },
  toggleShowReasoning: () => {
    get().setShowReasoning(!get().showReasoning);
  },
  setComposerCompact: (compact) => {
    if (get().composerCompact === compact) return;
    set({ composerCompact: compact });
  },
  enqueueFollowUp: (text) =>
    set((s) => ({ followUpQueue: enqueueFollowUp(s.followUpQueue, text) })),
  removeFollowUp: (id) =>
    set((s) => ({ followUpQueue: removeFollowUp(s.followUpQueue, id) })),
  moveFollowUp: (id, direction) =>
    set((s) => ({ followUpQueue: moveFollowUp(s.followUpQueue, id, direction) })),
  promoteFollowUp: (id) =>
    set((s) => ({ followUpQueue: promoteFollowUp(s.followUpQueue, id) })),
  reorderFollowUp: (fromIndex, toIndex) =>
    set((s) => ({
      followUpQueue: reorderFollowUp(s.followUpQueue, fromIndex, toIndex),
    })),
  shiftFollowUp: () => {
    const { next, rest } = shiftFollowUp(get().followUpQueue);
    set({ followUpQueue: rest });
    return next;
  },
  clearFollowUpQueue: () => set({ followUpQueue: [] }),
}));
