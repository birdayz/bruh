// @vitest-environment jsdom
import { expect, it } from "vitest";
import { create } from "@bufbuild/protobuf";
import { renderToStaticMarkup } from "react-dom/server";
import { AgentUpdateSchema, SnapshotSchema } from "@/gen/bruh/web/v1/web_pb";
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
