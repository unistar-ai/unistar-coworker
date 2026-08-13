/** Pure follow-up queue helpers (yahu-inspired; persisted per session in localStorage). */

export type FollowUpItem = {
  id: string;
  text: string;
  createdAt: number;
};

export const FOLLOW_UP_QUEUE_KEY_PREFIX = "chat.followUpQueue.v1:";

export type FollowUpStorage = Pick<Storage, "getItem" | "setItem" | "removeItem">;

export function followUpStorageKey(sessionId: string): string {
  return `${FOLLOW_UP_QUEUE_KEY_PREFIX}${sessionId}`;
}

export function parseFollowUpQueue(raw: string | null): FollowUpItem[] {
  if (!raw) return [];
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(
      (item): item is FollowUpItem =>
        !!item &&
        typeof item === "object" &&
        typeof (item as FollowUpItem).id === "string" &&
        typeof (item as FollowUpItem).text === "string" &&
        typeof (item as FollowUpItem).createdAt === "number",
    );
  } catch {
    return [];
  }
}

export function loadFollowUpQueue(
  sessionId: string,
  storage: FollowUpStorage = localStorage,
): FollowUpItem[] {
  if (!sessionId) return [];
  return parseFollowUpQueue(storage.getItem(followUpStorageKey(sessionId)));
}

export function saveFollowUpQueue(
  sessionId: string,
  items: FollowUpItem[],
  storage: FollowUpStorage = localStorage,
): void {
  if (!sessionId) return;
  const key = followUpStorageKey(sessionId);
  try {
    if (items.length === 0) {
      storage.removeItem(key);
    } else {
      storage.setItem(key, JSON.stringify(items));
    }
  } catch {
    /* localStorage unavailable or quota exceeded */
  }
}

export function newFollowUpId(): string {
  return `fu_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 8)}`;
}

export function enqueueFollowUp(items: FollowUpItem[], text: string): FollowUpItem[] {
  const trimmed = text.trim();
  if (!trimmed) return items;
  return [
    ...items,
    { id: newFollowUpId(), text: trimmed, createdAt: Date.now() },
  ];
}

/** Re-insert at the front (used to re-enqueue a drained item after a send failure). */
export function prependFollowUp(items: FollowUpItem[], text: string): FollowUpItem[] {
  const trimmed = text.trim();
  if (!trimmed) return items;
  return [
    { id: newFollowUpId(), text: trimmed, createdAt: Date.now() },
    ...items,
  ];
}

export function removeFollowUp(items: FollowUpItem[], id: string): FollowUpItem[] {
  return items.filter((item) => item.id !== id);
}

export function moveFollowUp(
  items: FollowUpItem[],
  id: string,
  direction: -1 | 1,
): FollowUpItem[] {
  const idx = items.findIndex((item) => item.id === id);
  if (idx < 0) return items;
  const to = idx + direction;
  if (to < 0 || to >= items.length) return items;
  return reorderFollowUp(items, idx, to);
}

/** Move item at fromIndex to toIndex (splice semantics). */
export function reorderFollowUp(
  items: FollowUpItem[],
  fromIndex: number,
  toIndex: number,
): FollowUpItem[] {
  if (
    fromIndex < 0 ||
    fromIndex >= items.length ||
    toIndex < 0 ||
    toIndex >= items.length ||
    fromIndex === toIndex
  ) {
    return items;
  }
  const next = items.slice();
  const [item] = next.splice(fromIndex, 1);
  next.splice(toIndex, 0, item);
  return next;
}

/** Promote to front (steer without a backend /steer API). */
export function promoteFollowUp(items: FollowUpItem[], id: string): FollowUpItem[] {
  const idx = items.findIndex((item) => item.id === id);
  if (idx <= 0) return items;
  return reorderFollowUp(items, idx, 0);
}

/** Shift the next item off the queue. */
export function shiftFollowUp(items: FollowUpItem[]): {
  next: FollowUpItem | null;
  rest: FollowUpItem[];
} {
  if (items.length === 0) return { next: null, rest: items };
  const [next, ...rest] = items;
  return { next, rest };
}

/** Whether drain is allowed (no human pause). */
export function canDrainFollowUp(opts: {
  chatBusy: boolean;
  hasApprovalDialog: boolean;
  hasPendingUserQuestion: boolean;
}): boolean {
  return (
    !opts.chatBusy && !opts.hasApprovalDialog && !opts.hasPendingUserQuestion
  );
}
