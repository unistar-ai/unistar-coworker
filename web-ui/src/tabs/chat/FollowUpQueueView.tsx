import { useMemo, useState } from "react";
import { GripVertical, Pencil, ArrowUpToLine, X } from "lucide-react";
import { useChatUiStore, type FollowUpItem } from "../../store/chatUiStore";

/** Queued follow-ups shown above the composer while a turn is running. */
export default function FollowUpQueueView({
  onEdit,
}: {
  onEdit: (item: FollowUpItem) => void;
}) {
  const items = useChatUiStore((s) => s.followUpQueue);
  const remove = useChatUiStore((s) => s.removeFollowUp);
  const promote = useChatUiStore((s) => s.promoteFollowUp);
  const reorder = useChatUiStore((s) => s.reorderFollowUp);
  const clear = useChatUiStore((s) => s.clearFollowUpQueue);
  const [dragFrom, setDragFrom] = useState<number | null>(null);
  const [dragOver, setDragOver] = useState<number | null>(null);

  const title = useMemo(() => {
    if (items.length === 0) return "";
    return items.length === 1 ? "1 条排队消息" : `${items.length} 条排队消息`;
  }, [items.length]);

  if (items.length === 0) return null;

  return (
    <div className="followup-queue" aria-label="Follow-up queue">
      <div className="followup-queue-head">
        <span className="followup-queue-title">{title}</span>
        <button
          type="button"
          className="followup-queue-clear"
          onClick={() => clear()}
        >
          清空
        </button>
      </div>
      {items.map((item, index) => (
        <div
          key={item.id}
          className={`followup-item${dragFrom === index ? " dragging" : ""}${
            dragOver === index ? " drag-over" : ""
          }`}
          draggable
          onDragStart={() => setDragFrom(index)}
          onDragEnd={() => {
            setDragFrom(null);
            setDragOver(null);
          }}
          onDragOver={(e) => {
            e.preventDefault();
            setDragOver(index);
          }}
          onDrop={(e) => {
            e.preventDefault();
            if (dragFrom != null && dragFrom !== index) {
              reorder(dragFrom, index);
            }
            setDragFrom(null);
            setDragOver(null);
          }}
        >
          <span
            className="followup-drag-handle"
            title="拖拽排序"
            aria-hidden="true"
          >
            <GripVertical size={14} />
          </span>
          <span className="followup-text" title={item.text}>
            {item.text}
          </span>
          <button
            type="button"
            className="followup-action"
            title="下一轮优先"
            aria-label="下一轮优先"
            onClick={() => promote(item.id)}
          >
            <ArrowUpToLine size={14} />
          </button>
          <button
            type="button"
            className="followup-action"
            title="编辑"
            aria-label="编辑"
            onClick={() => onEdit(item)}
          >
            <Pencil size={14} />
          </button>
          <button
            type="button"
            className="followup-action"
            title="移除"
            aria-label="移除"
            onClick={() => remove(item.id)}
          >
            <X size={14} />
          </button>
        </div>
      ))}
    </div>
  );
}
