import { useEffect, useMemo, useRef, useState } from "react";
import { buildChatBlocks, groupIntoTurns, type ChatHistoryItem } from "./parser";

export type UserMinimapItem = {
  key: string;
  youLineIndex: number;
  userPreview: string;
  assistantPreview: string;
};

function previewText(s: string, max = 72): string {
  const one = s.replace(/\s+/g, " ").trim();
  if (one.length <= max) return one;
  return `${one.slice(0, max - 1)}…`;
}

function assistantPreviewFromItem(item: ChatHistoryItem): string {
  if (item.type !== "turn") return "";
  const answer = item.turn.answer?.message?.body || "";
  return answer;
}

/** Build minimap ticks from transcript lines (user turns only). */
export function buildUserMinimapItems(
  lines: string[],
  outputs: Record<string, string>,
  reasoningOriginals: Record<string, string>,
): UserMinimapItem[] {
  const blocks = buildChatBlocks(lines, outputs, reasoningOriginals);
  const turns = groupIntoTurns(blocks);
  const items: UserMinimapItem[] = [];
  for (const item of turns) {
    if (item.type !== "turn") continue;
    const you = item.turn.user?.message;
    if (!you) continue;
    items.push({
      key: `you-${you.lineIndex}`,
      youLineIndex: you.lineIndex,
      userPreview: previewText(you.body || ""),
      assistantPreview: previewText(
        assistantPreviewFromItem(item) || "（尚无回复）",
      ),
    });
  }
  return items;
}

/**
 * Left-rail navigator of user turns (yahu ChatUserNavigator).
 * Desktop: hover popup; narrow: tap to open then jump.
 */
export default function UserMinimap({
  lines,
  outputs,
  reasoningOriginals,
  scrollerRef,
}: {
  lines: string[];
  outputs: Record<string, string>;
  reasoningOriginals: Record<string, string>;
  scrollerRef: React.RefObject<HTMLDivElement | null>;
}) {
  const items = useMemo(
    () => buildUserMinimapItems(lines, outputs, reasoningOriginals),
    [lines, outputs, reasoningOriginals],
  );
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const [popupKey, setPopupKey] = useState<string | null>(null);
  const [popupTop, setPopupTop] = useState(0);
  const rootRef = useRef<HTMLDivElement>(null);
  const trackRef = useRef<HTMLDivElement>(null);
  const hitRefs = useRef<Map<string, HTMLButtonElement>>(new Map());
  const leaveTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const clearLeaveTimer = () => {
    if (leaveTimerRef.current != null) {
      clearTimeout(leaveTimerRef.current);
      leaveTimerRef.current = null;
    }
  };

  const openPopup = (key: string) => {
    clearLeaveTimer();
    setPopupKey(key);
    const hit = hitRefs.current.get(key);
    const root = rootRef.current;
    if (hit && root) {
      const rootBox = root.getBoundingClientRect();
      const hitBox = hit.getBoundingClientRect();
      setPopupTop(hitBox.top - rootBox.top + hitBox.height / 2);
    }
  };

  const scheduleClosePopup = () => {
    clearLeaveTimer();
    leaveTimerRef.current = setTimeout(() => setPopupKey(null), 160);
  };

  useEffect(() => () => clearLeaveTimer(), []);

  useEffect(() => {
    const scroller = scrollerRef.current;
    if (!scroller || items.length === 0) return;

    const updateActive = () => {
      const nodes = scroller.querySelectorAll<HTMLElement>("[data-you-line]");
      let best: string | null = null;
      let bestDist = Number.POSITIVE_INFINITY;
      const mid = scroller.scrollTop + scroller.clientHeight * 0.35;
      nodes.forEach((node) => {
        const line = node.getAttribute("data-you-line");
        if (!line) return;
        const top = node.offsetTop;
        const dist = Math.abs(top - mid);
        if (dist < bestDist) {
          bestDist = dist;
          best = `you-${line}`;
        }
      });
      setActiveKey(best);
    };

    updateActive();
    scroller.addEventListener("scroll", updateActive, { passive: true });
    return () => scroller.removeEventListener("scroll", updateActive);
  }, [scrollerRef, items]);

  if (items.length < 2) return null;

  const jump = (item: UserMinimapItem) => {
    const scroller = scrollerRef.current;
    if (!scroller) return;
    const node = scroller.querySelector<HTMLElement>(
      `[data-you-line="${item.youLineIndex}"]`,
    );
    node?.scrollIntoView({ block: "start", behavior: "smooth" });
    clearLeaveTimer();
    setPopupKey(null);
  };

  const popup = popupKey ? items.find((i) => i.key === popupKey) : null;

  return (
    <div
      ref={rootRef}
      className="chat-user-minimap"
      aria-label="用户消息导航"
      onMouseLeave={scheduleClosePopup}
    >
      <div className="user-minimap-track" ref={trackRef}>
        {items.map((item) => (
          <button
            key={item.key}
            type="button"
            ref={(el) => {
              if (el) hitRefs.current.set(item.key, el);
              else hitRefs.current.delete(item.key);
            }}
            className={`user-minimap-hit${activeKey === item.key ? " active" : ""}`}
            title={item.userPreview}
            aria-label={item.userPreview}
            aria-expanded={popupKey === item.key}
            onMouseEnter={() => openPopup(item.key)}
            onFocus={() => openPopup(item.key)}
            onClick={() => jump(item)}
          >
            <span className="user-minimap-bar" aria-hidden="true" />
          </button>
        ))}
      </div>
      {popup && (
        <div
          className="user-minimap-popup"
          role="dialog"
          aria-label="用户消息预览"
          style={{ top: popupTop }}
          onMouseEnter={clearLeaveTimer}
          onMouseLeave={scheduleClosePopup}
        >
          <strong>{popup.userPreview}</strong>
          <span className="user-minimap-assistant-preview">
            {popup.assistantPreview}
          </span>
          <button
            type="button"
            className="user-minimap-jump"
            onClick={() => jump(popup)}
          >
            跳转
          </button>
        </div>
      )}
    </div>
  );
}
