import { expect, it } from "vitest";
import { conversationPath, linkedConversation } from "./route";

it("links a conversation by its ID and reads the ID back", () => {
  for (const id of ["0b9f6d1e-4c1a-4f3e-9a51-2f7c8d9e0a1b", "web-old.session_1"]) {
    expect(conversationPath(id)).toBe(`/c/${id}`);
    expect(linkedConversation(conversationPath(id))).toBe(id);
  }
});

it("names no conversation for other paths or IDs the server would refuse", () => {
  for (const path of [
    "/", "/c", "/c/", "/c/.", "/c/..", "/c/a/b", "/c/a%2Fb", "/c/a%20b",
    `/c/${"a".repeat(129)}`, "/widgets/instances/x", "/chat/a",
  ])
    expect(linkedConversation(path)).toBeNull();
});
