/** Where a conversation's link points: `/c/{id}`. */
const PREFIX = "/c/";
/** The IDs the server accepts: no separators, no dot names. */
const ID = /^[A-Za-z0-9._-]{1,128}$/;

/** The link to conversation `id`. */
export function conversationPath(id: string): string {
  return PREFIX + encodeURIComponent(id);
}

const CREATED = "bruh-created";

/** This tab created conversation `id`: until its first message it lives only in the server's memory. */
export function rememberCreated(id: string) {
  const ids = createdHere().filter((other) => other !== id);
  sessionStorage.setItem(CREATED, JSON.stringify([...ids, id].slice(-50)));
}

/** The conversations this tab created, oldest first. */
function createdHere(): string[] {
  try {
    const ids: unknown = JSON.parse(sessionStorage.getItem(CREATED) ?? "[]");
    return Array.isArray(ids) ? ids.filter((id): id is string => typeof id === "string") : [];
  } catch {
    return [];
  }
}

/** Whether this tab created conversation `id`. */
export function createdInThisTab(id: string): boolean {
  return createdHere().includes(id);
}

/** The conversation `path` links to, or null if it names none. */
export function linkedConversation(path: string): string | null {
  if (!path.startsWith(PREFIX)) return null;
  const id = path.slice(PREFIX.length);
  return ID.test(id) && id !== "." && id !== ".." ? id : null;
}
