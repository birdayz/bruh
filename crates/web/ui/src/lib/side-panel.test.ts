import { describe, expect, it } from "vitest";
import { create } from "@bufbuild/protobuf";
import { PanelSchema, SnapshotSchema } from "@/gen/bruh/web/v1/web_pb";
import { initialState, reduce } from "./chat";
import { panelText, parsePanel } from "./side-panel";

const sections = JSON.stringify([
  { id: "demo", agent: "root", title: "Subagent-Demo", updated_at: 1700000000000, blocks: [
    { type: "stats", items: [{ label: "Markdown files", value: "58" }, { label: "open todos", value: "171", tone: "warn" }] },
    { type: "progress", label: "Todos done", value: 111, max: 282 },
  ] },
]);

describe("parsePanel", () => {
  it("reads the host's sections, with their time in updatedAt", () => {
    const doc = parsePanel(sections);
    expect(doc.sections).toHaveLength(1);
    expect(doc.sections[0]).toMatchObject({ id: "demo", agent: "root", title: "Subagent-Demo", updatedAt: 1700000000000 });
    expect(doc.sections[0].blocks.map((b) => b.type)).toEqual(["stats", "progress"]);
  });

  it("drops what it cannot draw rather than failing", () => {
    expect(parsePanel("not json").sections).toEqual([]);
    expect(parsePanel('{"id":"x"}').sections).toEqual([]);
    expect(parsePanel(undefined).sections).toEqual([]);
    const doc = parsePanel(JSON.stringify([
      { id: "a", agent: "root", title: "A", updated_at: 1, blocks: [{ type: "html", html: "<b>" }, { type: "text", text: "ok" }] },
      { id: "b", title: "no agent", blocks: [] },
    ]));
    expect(doc.sections.map((s) => s.id)).toEqual(["a"]);
    expect(doc.sections[0].blocks).toEqual([{ type: "text", text: "ok" }]);
  });

  it("draws as text for the terminal", () => {
    const text = panelText(parsePanel(sections), 44, 1700000000000);
    expect(text).toContain("Subagent-Demo");
    expect(text).toContain("111/282");
  });
});

describe("the panel in the conversation's state", () => {
  it("comes with the live snapshot, follows updates, and ignores another conversation's", () => {
    let state = reduce(initialState, { type: "opening", id: "c1" });
    expect(state.panel).toBeNull();
    state = reduce(state, {
      type: "snapshot",
      snapshot: create(SnapshotSchema, { conversationId: "c1", panel: create(PanelSchema, { sectionsJson: "[]" }) }),
    });
    expect(state.panel).toEqual({ sections: [] });
    state = reduce(state, { type: "panel", conversationId: "c1", panel: parsePanel(sections) });
    expect(state.panel?.sections[0].title).toBe("Subagent-Demo");
    expect(reduce(state, { type: "panel", conversationId: "other", panel: { sections: [] } })).toBe(state);
  });
});
