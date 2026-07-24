/** Pure follow-up queue helpers (yahu-inspired; in-memory only). */

export type FollowUpItem = {
  id: string;
  text: string;
  createdAt: number;
};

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
