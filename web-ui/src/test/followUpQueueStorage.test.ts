import { describe, expect, it } from "vitest";
import {
  enqueueFollowUp,
  followUpStorageKey,
  loadFollowUpQueue,
  parseFollowUpQueue,
  saveFollowUpQueue,
  type FollowUpItem,
  type FollowUpStorage,
} from "../tabs/chat/followUpQueue";

function memoryStorage(): FollowUpStorage & { data: Map<string, string> } {
  const data = new Map<string, string>();
  return {
    data,
    getItem: (key) => data.get(key) ?? null,
    setItem: (key, value) => {
      data.set(key, value);
    },
    removeItem: (key) => {
      data.delete(key);
    },
  };
}

describe("followUpQueue storage", () => {
  it("builds a versioned per-session key", () => {
    expect(followUpStorageKey("abc-123")).toBe("chat.followUpQueue.v1:abc-123");
  });

  it("round-trips queue items through injected storage", () => {
    const storage = memoryStorage();
    const sessionId = "sess-1";
    let queue: FollowUpItem[] = [];
    queue = enqueueFollowUp(queue, "first");
    queue = enqueueFollowUp(queue, "second");
    saveFollowUpQueue(sessionId, queue, storage);
    expect(loadFollowUpQueue(sessionId, storage).map((i) => i.text)).toEqual([
      "first",
      "second",
    ]);
  });

  it("removes storage key when queue is cleared", () => {
    const storage = memoryStorage();
    const sessionId = "sess-2";
    saveFollowUpQueue(sessionId, enqueueFollowUp([], "only"), storage);
    saveFollowUpQueue(sessionId, [], storage);
    expect(storage.getItem(followUpStorageKey(sessionId))).toBeNull();
  });

  it("ignores malformed persisted JSON", () => {
    const storage = memoryStorage();
    const key = followUpStorageKey("sess-3");
    storage.setItem(key, "{not-json");
    expect(loadFollowUpQueue("sess-3", storage)).toEqual([]);
    storage.setItem(key, JSON.stringify([{ id: "x", text: 1 }]));
    expect(parseFollowUpQueue(storage.getItem(key))).toEqual([]);
  });
});
