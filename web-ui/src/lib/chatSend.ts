import { apiPost } from "./api";

// Unified chat send path. Retries transient "busy" (409) collisions briefly
// (they can race a just-started turn) and returns a structured result so
// callers can toast + re-queue on persistent failure. Nothing here is
// fire-and-forget: every caller that used `void apiPost("/api/chat", …)`
// should route through `postChatMessage`.

export interface ChatSendResult {
  ok: boolean;
  status: number;
  error: string | null;
}

const BUSY_RETRY_DELAYS_MS = [600, 1200, 2400];
const MAX_BUSY_RETRIES = BUSY_RETRY_DELAYS_MS.length;

export async function postChatMessage(
  message: string,
  opts: { maxBusyRetries?: number } = {},
): Promise<ChatSendResult> {
  const maxRetries = opts.maxBusyRetries ?? MAX_BUSY_RETRIES;
  let last: ChatSendResult = { ok: false, status: 0, error: "send failed" };
  for (let attempt = 0; attempt <= maxRetries; attempt++) {
    const res = await apiPost("/api/chat", { message });
    last = {
      ok: res.ok,
      status: res.status,
      error: res.error || (res.ok ? null : `HTTP ${res.status}`),
    };
    if (res.ok) return last;
    // 409 = the engine is mid-turn; back off and retry up to maxRetries.
    if (res.status === 409 && attempt < maxRetries) {
      const delay = BUSY_RETRY_DELAYS_MS[Math.min(attempt, BUSY_RETRY_DELAYS_MS.length - 1)];
      await new Promise((resolve) => setTimeout(resolve, delay));
      continue;
    }
    return last;
  }
  return last;
}
