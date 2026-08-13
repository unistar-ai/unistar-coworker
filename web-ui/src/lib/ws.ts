import { wsTokenQuery } from "./auth";
import type { WsMessage } from "../store/protocol";

// WebSocket connection with exponential backoff reconnect. On reconnect we
// refetch /api/state via the caller's onReconnect callback to recover any
// patches missed during the disconnect.
//
// Heartbeat: browsers don't expose raw Ping frames, so we send an app-level
// `{"type":"ping"}` at a fixed interval and have the server echo
// `{"type":"pong"}`. If we don't receive *any* message (server pong or a real
// update) within STALE_MS, we force-close the socket so the reconnect path
// kicks in — this catches silent drops (laptop sleep, NAT timeout, WiFi
// switch) that browsers won't surface via onclose for a long time.

const BASE_MS = 1000;
const MAX_MS = 30_000;
const PING_INTERVAL_MS = 15_000;
const STALE_MS = 40_000;

type MessageHandler = (msg: WsMessage) => void;
type StatusHandler = (connected: boolean, attempts: number) => void;

export class WsConnection {
  private ws: WebSocket | null = null;
  private attempts = 0;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private heartbeatTimer: ReturnType<typeof setInterval> | null = null;
  private lastMessageAt = 0;
  private readonly onMessage: MessageHandler;
  private readonly onStatus: StatusHandler;
  private readonly onReconnect: () => void;

  constructor(
    onMessage: MessageHandler,
    onStatus: StatusHandler,
    onReconnect: () => void,
  ) {
    this.onMessage = onMessage;
    this.onStatus = onStatus;
    this.onReconnect = onReconnect;
  }

  connect(): void {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    this.ws = new WebSocket(`${proto}//${location.host}/ws${wsTokenQuery()}`);

    this.ws.onopen = () => {
      const wasReconnecting = this.attempts > 0;
      this.attempts = 0;
      this.lastMessageAt = Date.now();
      this.startHeartbeat();
      if (wasReconnecting) {
        this.onReconnect();
      }
      this.onStatus(true, 0);
    };

    this.ws.onmessage = (ev) => {
      this.lastMessageAt = Date.now();
      try {
        const data = JSON.parse(ev.data) as WsMessage & { type?: string };
        if (data?.type === "pong") return; // heartbeat echo, not an app message
        this.onMessage(data as WsMessage);
      } catch (e) {
        console.error("ws parse error:", e);
      }
    };

    this.ws.onclose = () => {
      this.stopHeartbeat();
      this.onStatus(false, this.attempts + 1);
      const delay = Math.min(BASE_MS * 2 ** this.attempts, MAX_MS);
      this.attempts += 1;
      this.timer = setTimeout(() => this.connect(), delay);
    };

    this.ws.onerror = () => {
      // onclose will fire and trigger reconnect.
    };
  }

  private startHeartbeat(): void {
    this.stopHeartbeat();
    const sendPing = () => {
      const sock = this.ws;
      if (sock && sock.readyState === WebSocket.OPEN) {
        try {
          sock.send(JSON.stringify({ type: "ping" }));
        } catch {
          /* socket going away */
        }
      }
      // If we haven't heard *anything* (echo or a real update) in STALE_MS,
      // the link is silently dead — force a close to trip the reconnect path.
      if (this.lastMessageAt !== 0 && Date.now() - this.lastMessageAt > STALE_MS) {
        const stale = this.ws;
        if (stale) {
          stale.close();
        }
      }
    };
    sendPing();
    this.heartbeatTimer = setInterval(sendPing, PING_INTERVAL_MS);
  }

  private stopHeartbeat(): void {
    if (this.heartbeatTimer) {
      clearInterval(this.heartbeatTimer);
      this.heartbeatTimer = null;
    }
  }

  close(): void {
    if (this.timer) {
      clearTimeout(this.timer);
      this.timer = null;
    }
    this.stopHeartbeat();
    if (this.ws) {
      this.ws.onclose = null;
      this.ws.close();
      this.ws = null;
    }
  }

  get isOpen(): boolean {
    return this.ws?.readyState === WebSocket.OPEN;
  }

  get attemptCount(): number {
    return this.attempts;
  }
}
