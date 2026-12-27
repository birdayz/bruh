import { expect, it } from "vitest";
import { create } from "@bufbuild/protobuf";
import { PanelSchema } from "@/gen/bruh/web/v1/panel_pb";
import { SnapshotSchema } from "@/gen/bruh/web/v1/web_pb";
import { initialState, reduce } from "./chat";

it("stores the snapshot panel and replaces it only with updates for the open conversation", () => {
  let state = reduce(initialState, { type: "opening", id: "c1" });
  expect(state.panel).toBeNull();
  const panel = create(PanelSchema, { sections: [{ id: "plan", agent: "root", title: "Plan", updatedAt: 1700000000000n }] });
  const snapshot = create(SnapshotSchema, { conversationId: "c1", panel });
  state = reduce(state, { type: "snapshot", snapshot });
  expect(state.panel).toBe(snapshot.panel);
  const empty = create(PanelSchema);
  expect(reduce(state, { type: "panel", conversationId: "other", panel: empty })).toBe(state);
  expect(reduce(state, { type: "panel", conversationId: "c1", panel: empty }).panel).toBe(empty);
});
