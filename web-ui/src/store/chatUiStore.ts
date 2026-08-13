import { create } from "zustand";
import { apiPost } from "../lib/api";
import type { ContextToolFocus } from "../tabs/chat/contextFocus";
import { toolNamesMatch } from "../tabs/chat/contextFocus";
import {
  enqueueFollowUp,
  loadFollowUpQueue,
  moveFollowUp,
  prependFollowUp,
  promoteFollowUp,
  removeFollowUp,
  reorderFollowUp,
  saveFollowUpQueue,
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
const ENTER_TO_SEND_KEY = "chat.enterToSend";

function loadUserMessageStyle(): UserMessageStyle {
  try {
    const v = localStorage.getItem(USER_STYLE_KEY);
    if (v === "bubble" || v === "plain") return v;
  } catch {
    /* localStorage unavailable */
  }
  return "plain";
}

function loadEnterToSend(): boolean {
  // Default ON so Web matches the TUI and mainstream chat apps: Enter sends,
  // Shift+Enter inserts a newline. Users can flip it back in Config.
  try {
    const v = localStorage.getItem(ENTER_TO_SEND_KEY);
    if (v === "0" || v === "false") return false;
    if (v === "1" || v === "true") return true;
  } catch {
    /* localStorage unavailable */
  }
  return true;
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
  /** Enter sends / Shift+Enter newline (matches TUI). Default ON. */
  enterToSend: boolean;
  /** In-memory follow-up queue for the active session (persisted per session). */
  followUpQueue: FollowUpItem[];
  /** Session id backing `followUpQueue` persistence. */
  followUpSessionId: string | null;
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
  setEnterToSend: (enabled: boolean) => void;
  toggleEnterToSend: () => void;
  enqueueFollowUp: (text: string) => void;
  prependFollowUp: (text: string) => void;
  removeFollowUp: (id: string) => void;
  moveFollowUp: (id: string, direction: -1 | 1) => void;
  promoteFollowUp: (id: string) => void;
  reorderFollowUp: (fromIndex: number, toIndex: number) => void;
  shiftFollowUp: () => FollowUpItem | null;
  clearFollowUpQueue: () => void;
  hydrateFollowUpForSession: (sessionId: string | null) => void;
}>((set, get) => {
  const persistFollowUp = (sessionId: string | null, queue: FollowUpItem[]) => {
    if (!sessionId) return;
    saveFollowUpQueue(sessionId, queue);
  };

  const setFollowUpQueue = (sessionId: string | null, queue: FollowUpItem[]) => {
    set({ followUpQueue: queue, followUpSessionId: sessionId });
    persistFollowUp(sessionId, queue);
  };

  return {
  contextFocus: null,
  contextFocusSeq: 0,
  userMessageStyle: loadUserMessageStyle(),
  toolMarkdown: loadToolMarkdown(),
  desktopCompactTranscript: loadDesktopCompactTranscript(),
  showReasoning: loadShowReasoning(),
  composerCompact: false,
  enterToSend: loadEnterToSend(),
  followUpQueue: [],
  followUpSessionId: null,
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
  setEnterToSend: (enabled) => {
    try {
      localStorage.setItem(ENTER_TO_SEND_KEY, enabled ? "1" : "0");
    } catch {
      /* localStorage unavailable */
    }
    set({ enterToSend: enabled });
  },
  toggleEnterToSend: () => {
    get().setEnterToSend(!get().enterToSend);
  },
  enqueueFollowUp: (text) =>
    set((s) => {
      const queue = enqueueFollowUp(s.followUpQueue, text);
      persistFollowUp(s.followUpSessionId, queue);
      return { followUpQueue: queue };
    }),
  prependFollowUp: (text) =>
    set((s) => {
      const queue = prependFollowUp(s.followUpQueue, text);
      persistFollowUp(s.followUpSessionId, queue);
      return { followUpQueue: queue };
    }),
  removeFollowUp: (id) =>
    set((s) => {
      const queue = removeFollowUp(s.followUpQueue, id);
      persistFollowUp(s.followUpSessionId, queue);
      return { followUpQueue: queue };
    }),
  moveFollowUp: (id, direction) =>
    set((s) => {
      const queue = moveFollowUp(s.followUpQueue, id, direction);
      persistFollowUp(s.followUpSessionId, queue);
      return { followUpQueue: queue };
    }),
  promoteFollowUp: (id) =>
    set((s) => {
      const queue = promoteFollowUp(s.followUpQueue, id);
      persistFollowUp(s.followUpSessionId, queue);
      return { followUpQueue: queue };
    }),
  reorderFollowUp: (fromIndex, toIndex) =>
    set((s) => {
      const queue = reorderFollowUp(s.followUpQueue, fromIndex, toIndex);
      persistFollowUp(s.followUpSessionId, queue);
      return { followUpQueue: queue };
    }),
  shiftFollowUp: () => {
    const { followUpSessionId, followUpQueue } = get();
    const { next, rest } = shiftFollowUp(followUpQueue);
    setFollowUpQueue(followUpSessionId, rest);
    return next;
  },
  clearFollowUpQueue: () => {
    const sessionId = get().followUpSessionId;
    setFollowUpQueue(sessionId, []);
  },
  hydrateFollowUpForSession: (sessionId) => {
    if (!sessionId) {
      set({ followUpQueue: [], followUpSessionId: null });
      return;
    }
    setFollowUpQueue(sessionId, loadFollowUpQueue(sessionId));
  },
  };
});
