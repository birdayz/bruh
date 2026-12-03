import type { ConversationSummary } from "@/gen/bruh/web/v1/web_pb";
import type { Chat } from "./chat";

export function toChat(c: ConversationSummary): Chat {
  return {
    id: c.id, title: c.title, model: c.model,
    activity: Number(c.activity), revision: c.revision, cwd: c.cwd,
  };
}

/**
 * `list` with `upserted` in and `removed` out, most recent activity first.
 * Among equals the changed rows come first: they are the latest news.
 */
export function applyListChange(list: Chat[], upserted: Chat[], removed: readonly string[]): Chat[] {
  const changed = new Set(upserted.map((chat) => chat.id));
  const gone = new Set(removed);
  const kept = list.filter((chat) => !gone.has(chat.id) && !changed.has(chat.id));
  return [...upserted, ...kept].sort((a, b) => b.activity - a.activity);
}
