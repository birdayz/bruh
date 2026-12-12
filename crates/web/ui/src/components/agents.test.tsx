// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it, vi } from "vitest";
import { create } from "@bufbuild/protobuf";
import { renderToStaticMarkup } from "react-dom/server";
import { AgentState, AgentUpdateSchema, SnapshotSchema } from "@/gen/bruh/web/v1/web_pb";
import { initialState, reduce } from "@/lib/chat";
import { TooltipProvider } from "./ui/tooltip";
import { AgentsPanel } from "./agents";

it("shows each agent's own model and follows status changes", () => {
  let state = reduce(initialState, {
    type: "snapshot",
    snapshot: create(SnapshotSchema, {
      agents: [
        { status: { name: "root", model: "root-model" } },
        { status: { name: "worker", parent: "root", model: "worker-model" } },
        { status: { name: "unknown", parent: "root" } },
      ],
    }),
  });
  const render = () => {
    const container = document.createElement("div");
    container.innerHTML = renderToStaticMarkup(
      <TooltipProvider>
        <AgentsPanel agents={state.agents} viewing="root" onView={() => {}} onDelete={() => {}} canDelete />
      </TooltipProvider>,
    );
    return [...container.querySelectorAll(".agent-select")].map(button =>
      button.querySelector(".agent-model"),
    );
  };
  expect(render().map(model => model?.textContent)).toEqual(["root-model", "worker-model", undefined]);
  state = reduce(state, {
    type: "update",
    update: create(AgentUpdateSchema, {
      agent: "worker",
      change: { case: "status", value: { ...state.agents[1].status, model: "replacement-model" } },
    }),
  });
  const model = render()[1];
  expect(model?.textContent).toBe("replacement-model");
  expect(model?.getAttribute("title")).toBe("replacement-model");
});

it("starts closed on a phone or touch screen, says who needs something, and opens on request", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: query.includes("pointer: coarse") }));
  const state = reduce(initialState, {
    type: "snapshot",
    snapshot: create(SnapshotSchema, {
      agents: [
        { status: { name: "root", state: AgentState.RUNNING } },
        { status: { name: "worker", parent: "root", state: AgentState.PAUSED, pausedReason: "waiting for you" } },
        { status: { name: "tests", parent: "root", lastError: "rate limited" } },
      ],
    }),
  });
  const container = document.createElement("div");
  document.body.append(container);
  const root = createRoot(container);
  try {
    await act(async () =>
      root.render(
        <TooltipProvider>
          <AgentsPanel agents={state.agents} viewing="root" onView={() => {}} onDelete={() => {}} canDelete />
        </TooltipProvider>,
      ),
    );
    const heading = container.querySelector<HTMLButtonElement>(".agents-heading")!;
    expect(heading.getAttribute("aria-expanded")).toBe("false");
    expect(container.querySelector(".agents-list")).toBeNull();
    expect(heading.textContent).toBe("Agents3 · 1 running · 1 paused · 1 failed");
    await act(async () => heading.click());
    expect(heading.getAttribute("aria-expanded")).toBe("true");
    expect(container.querySelectorAll(".agent-select")).toHaveLength(3);
  } finally {
    await act(async () => root.unmount());
    container.remove();
    vi.unstubAllGlobals();
  }
});
