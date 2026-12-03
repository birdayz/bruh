import { expect, it } from "vitest";
import { create } from "@bufbuild/protobuf";
import { SnapshotSchema } from "../gen/bruh/web/v1/web_pb";
import { initialState, reduce, type Chat } from "./chat";
import { mergeTitles, observeTitle, reuseChats, type TitleObservation } from "./titles";

const chat: Chat = { id: "c1", title: "Old name", revision: 1n, model: "mock", cwd: "/fixture", activity: 1 };

it("a title before the first sidebar list carries the revision into manual rename state", () => {
  const observations = new Map<string, TitleObservation>();
  observeTitle(observations, "c1", "Useful title", 3n);
  const [row] = mergeTitles([chat], observations);
  expect(row.title).toBe("Useful title");
  expect(row.revision).toBe(3n);
});

it("older list and title observations cannot undo a newer manual clear", () => {
  const observations = new Map<string, TitleObservation>();
  observeTitle(observations, "c1", "Useful title", 3n);
  observeTitle(observations, "c1", "", 4n);
  expect(observeTitle(observations, "c1", "Late automatic title", 3n)).toBe(false);
  expect(mergeTitles([chat], observations)[0]).toMatchObject({ title: "Unnamed conversation", revision: 4n });
  expect(mergeTitles([{ ...chat, title: "New manual name", revision: 5n }], observations)[0].title).toBe("New manual name");
});

it("title revisions survive reconnect snapshots and unrelated old stream events", () => {
  let state = reduce(initialState, { type: "opening", id: "c1" });
  state = reduce(state, { type: "snapshot", snapshot: create(SnapshotSchema, { conversationId: "c1", title: "Initial", titleRevision: 2n }) });
  state = reduce(state, { type: "title", conversationId: "c1", title: "Manual", revision: 4n });
  state = reduce(state, { type: "title", conversationId: "c1", title: "Late auto", revision: 3n });
  state = reduce(state, { type: "snapshot", snapshot: create(SnapshotSchema, { conversationId: "c1", title: "Old snapshot", titleRevision: 2n }) });
  expect(state.title).toBe("Manual");
  expect(state.titleRevision).toBe(4n);
  state = reduce(state, { type: "title", conversationId: "c1", title: "", revision: 5n });
  expect(state.title).toBe("");
  state = reduce(state, { type: "opening", id: "c2" });
  state = reduce(state, { type: "title", conversationId: "c1", title: "Wrong stream", revision: 99n });
  expect(state.titleRevision).toBe(0n);
  expect(state.title).toBe("");
});

it("keeps unchanged conversations, and the list itself when nothing changed", () => {
  const chat = (id: string, title: string, activity = 1) => ({ id, title, model: "m", activity, revision: 1n, cwd: "/w" });
  const previous = [chat("a", "A"), chat("b", "B")];
  expect(reuseChats(previous, [chat("a", "A"), chat("b", "B")])).toBe(previous);
  const next = reuseChats(previous, [chat("b", "B", 2), chat("a", "A")]);
  expect(next).not.toBe(previous);
  expect(next[0]).not.toBe(previous[1]);
  expect(next[1]).toBe(previous[0]);
  const observed = new Map([["a", { title: "A", revision: 1n }]]);
  expect(mergeTitles(previous, observed)[0]).toBe(previous[0]);
});
