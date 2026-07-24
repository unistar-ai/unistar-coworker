import { describe, it, expect } from "vitest";
import {
  canDrainFollowUp,
  enqueueFollowUp,
  moveFollowUp,
  promoteFollowUp,
  removeFollowUp,
  reorderFollowUp,
  shiftFollowUp,
  type FollowUpItem,
} from "../tabs/chat/followUpQueue";

function texts(items: FollowUpItem[]): string[] {
  return items.map((i) => i.text);
}

describe("followUpQueue", () => {
  it("enqueues trimmed text and ignores empty", () => {
    let q: FollowUpItem[] = [];
    q = enqueueFollowUp(q, "  hello  ");
    q = enqueueFollowUp(q, "   ");
    q = enqueueFollowUp(q, "world");
    expect(texts(q)).toEqual(["hello", "world"]);
  });

  it("removes by id", () => {
    let q = enqueueFollowUp([], "a");
    q = enqueueFollowUp(q, "b");
    const id = q[0].id;
    q = removeFollowUp(q, id);
    expect(texts(q)).toEqual(["b"]);
  });

  it("reorders and moves", () => {
    let q = enqueueFollowUp([], "a");
    q = enqueueFollowUp(q, "b");
    q = enqueueFollowUp(q, "c");
    q = reorderFollowUp(q, 2, 0);
    expect(texts(q)).toEqual(["c", "a", "b"]);
    q = moveFollowUp(q, q[2].id, -1);
    expect(texts(q)).toEqual(["c", "b", "a"]);
  });

  it("promotes to front (steer)", () => {
    let q = enqueueFollowUp([], "a");
    q = enqueueFollowUp(q, "b");
    q = enqueueFollowUp(q, "c");
    q = promoteFollowUp(q, q[2].id);
    expect(texts(q)).toEqual(["c", "a", "b"]);
  });

  it("shifts next for drain", () => {
    let q = enqueueFollowUp([], "a");
    q = enqueueFollowUp(q, "b");
    const { next, rest } = shiftFollowUp(q);
    expect(next?.text).toBe("a");
    expect(texts(rest)).toEqual(["b"]);
    expect(shiftFollowUp([]).next).toBeNull();
  });

  it("blocks drain while busy / approval / ask_user", () => {
    expect(
      canDrainFollowUp({
        chatBusy: false,
        hasApprovalDialog: false,
        hasPendingUserQuestion: false,
      }),
    ).toBe(true);
    expect(
      canDrainFollowUp({
        chatBusy: true,
        hasApprovalDialog: false,
        hasPendingUserQuestion: false,
      }),
    ).toBe(false);
    expect(
      canDrainFollowUp({
        chatBusy: false,
        hasApprovalDialog: true,
        hasPendingUserQuestion: false,
      }),
    ).toBe(false);
    expect(
      canDrainFollowUp({
        chatBusy: false,
        hasApprovalDialog: false,
        hasPendingUserQuestion: true,
      }),
    ).toBe(false);
  });
});
