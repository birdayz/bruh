import type { Chat } from "./chat";

export type TitleObservation = { title: string; revision: bigint };

/** Watch may beat the first list response or a delayed older list refresh. */
export function mergeTitles(chats: Chat[], observations: ReadonlyMap<string, TitleObservation>): Chat[] {
  return chats.map((chat) => {
    const title = observations.get(chat.id);
    if (!title || title.revision < chat.revision) return chat;
    const named = title.title || "Unnamed conversation";
    if (chat.title === named && chat.revision === title.revision) return chat;
    return {
      ...chat,
      title: title.title || "Unnamed conversation",
      revision: title.revision,
    };
  });
}

export function observeTitle(observations: Map<string, TitleObservation>, id: string, title: string, revision: bigint) {
  const previous = observations.get(id);
  if (previous && previous.revision >= revision) return false;
  observations.set(id, { title, revision });
  return true;
}

const sameChat = (a: Chat, b: Chat) =>
  a.id === b.id &&
  a.title === b.title &&
  a.model === b.model &&
  a.activity === b.activity &&
  a.revision === b.revision &&
  a.cwd === b.cwd;

/**
 * `next`, keeping `previous`'s objects for conversations that did not change,
 * and `previous` itself when nothing did: a list refresh after every turn
 * then re-renders only the rows that changed.
 */
export function reuseChats(previous: Chat[], next: Chat[]): Chat[] {
  const old = new Map(previous.map((chat) => [chat.id, chat]));
  let same = previous.length === next.length;
  const merged = next.map((chat, index) => {
    const kept = old.get(chat.id);
    const reused = kept && sameChat(kept, chat) ? kept : chat;
    if (reused !== previous[index]) same = false;
    return reused;
  });
  return same ? previous : merged;
}
