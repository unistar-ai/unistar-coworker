import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { WsConnection } from "../lib/ws";

class FakeWebSocket {
  static instances: FakeWebSocket[] = [];
  static OPEN = 1;
  readyState = 0;
  messages: string[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  sent: string[] = [];

  constructor(public url: string) {
    FakeWebSocket.instances.push(this);
  }
  send(data: string) {
    this.sent.push(data);
  }
  close() {
    this.readyState = 3;
    this.onclose?.();
  }
  // Test helpers.
  open() {
    this.readyState = 1;
    this.onopen?.();
  }
  receive(data: string) {
    this.onmessage?.({ data });
  }
}

function installWebSocket() {
  (globalThis as Record<string, unknown>).WebSocket = FakeWebSocket as unknown as typeof WebSocket;
}

describe("WsConnection", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    installWebSocket();
    FakeWebSocket.instances = [];
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("sends a heartbeat ping after connecting and filters pong from handlers", () => {
    const onMessage = vi.fn();
    const onStatus = vi.fn();
    const onReconnect = vi.fn();
    const ws = new WsConnection(onMessage, onStatus, onReconnect);
    ws.connect();

    const sock = FakeWebSocket.instances[0];
    sock.open();
    expect(sock.readyState).toBe(FakeWebSocket.OPEN);

    // Heartbeat fires immediately on open (PING_INTERVAL = 15s).
    expect(sock.sent.some((m) => m === '{"type":"ping"}')).toBe(true);
    sock.receive('{"type":"pong"}');
    // Pong is swallowed, not dispatched to the app handler.
    expect(onMessage).not.toHaveBeenCalled();

    // A real update still flows through to the app handler.
    sock.receive(JSON.stringify({ tab: "chat", status: "ready" }));
    expect(onMessage).toHaveBeenCalledTimes(1);
  });

  it("force-closes a silent socket so reconnect kicks in", () => {
    const onMessage = vi.fn();
    const onStatus = vi.fn();
    const onReconnect = vi.fn();
    const ws = new WsConnection(onMessage, onStatus, onReconnect);
    ws.connect();
    const sock = FakeWebSocket.instances[0];
    sock.open();

    // No messages received; poke STALE_MS (40s) via fake timers. Each 15s
    // heartbeat tick checks staleness; after 3 ticks the socket is closed.
    const staleCloseSpy = vi.spyOn(sock, "close");
    vi.advanceTimersByTime(15_000 * 3);
    expect(staleCloseSpy).toHaveBeenCalled();
    expect(onStatus).toHaveBeenCalledWith(false, expect.any(Number));
  });

  it("does not force-close while pongs keep arriving", () => {
    const ws = new WsConnection(vi.fn(), vi.fn(), vi.fn());
    ws.connect();
    const sock = FakeWebSocket.instances[0];
    sock.open();
    const staleCloseSpy = vi.spyOn(sock, "close");

    // Reply to every ping so lastMessageAt stays fresh.
    vi.advanceTimersByTime(15_000);
    const pings1 = sock.sent.filter((m) => m === '{"type":"ping"}').length;
    sock.receive('{"type":"pong"}');
    vi.advanceTimersByTime(15_000);
    const pings2 = sock.sent.filter((m) => m === '{"type":"ping"}').length;
    sock.receive('{"type":"pong"}');
    expect(pings2).toBeGreaterThanOrEqual(pings1);
    expect(staleCloseSpy).not.toHaveBeenCalled();
  });

  it("close() clears the heartbeat timer", () => {
    const ws = new WsConnection(vi.fn(), vi.fn(), vi.fn());
    ws.connect();
    const sock = FakeWebSocket.instances[0];
    sock.open();
    ws.close();
    const before = sock.sent.filter((m) => m === '{"type":"ping"}').length;
    vi.advanceTimersByTime(60_000);
    const after = sock.sent.filter((m) => m === '{"type":"ping"}').length;
    expect(after).toBe(before);
  });
});
