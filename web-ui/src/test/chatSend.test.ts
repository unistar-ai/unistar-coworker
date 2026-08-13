import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { postChatMessage } from "../lib/chatSend";

// Mock the fetch wrapper so we can control the /api/chat response sequence.
vi.mock("../lib/api", () => ({
  apiPost: vi.fn(),
}));

import { apiPost } from "../lib/api";

const mockedPost = vi.mocked(apiPost);

describe("postChatMessage", () => {
  beforeEach(() => {
    mockedPost.mockReset();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("returns ok on success", async () => {
    mockedPost.mockResolvedValue({ ok: true, status: 200, data: null, error: null });
    const res = await postChatMessage("hi");
    expect(res.ok).toBe(true);
    expect(res.status).toBe(200);
    expect(mockedPost).toHaveBeenCalledTimes(1);
  });

  it("retries busy (409) with backoff, then succeeds", async () => {
    vi.useFakeTimers();
    mockedPost
      .mockResolvedValueOnce({ ok: false, status: 409, data: null, error: "busy" })
      .mockResolvedValueOnce({ ok: true, status: 200, data: null, error: null });

    const promise = postChatMessage("hi");
    await vi.advanceTimersByTimeAsync(600);
    const res = await promise;
    expect(res.ok).toBe(true);
    expect(mockedPost).toHaveBeenCalledTimes(2);
  });

  it("returns the last failure after exhausting busy retries", async () => {
    vi.useFakeTimers();
    mockedPost.mockResolvedValue({ ok: false, status: 409, data: null, error: "busy" });
    const promise = postChatMessage("hi");
    await vi.advanceTimersByTimeAsync(600 + 1200 + 2400 + 1000);
    const res = await promise;
    expect(res.ok).toBe(false);
    expect(res.status).toBe(409);
    // 1 initial + maxBusyRetries (3) = 4 attempts.
    expect(mockedPost).toHaveBeenCalledTimes(4);
  });

  it("does not retry non-409 failures", async () => {
    mockedPost.mockResolvedValue({ ok: false, status: 500, data: null, error: "boom" });
    const res = await postChatMessage("hi");
    expect(res.ok).toBe(false);
    expect(res.status).toBe(500);
    expect(mockedPost).toHaveBeenCalledTimes(1);
  });
});
