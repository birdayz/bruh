// @vitest-environment jsdom
import { expect, it } from "vitest";
import { create } from "@bufbuild/protobuf";
import { DeliverySchema, DeliveryInput_State, Message_Origin, SnapshotSchema, AgentUpdateSchema } from "@/gen/bruh/web/v1/web_pb";
import { initialState, reduce, exportMarkdown } from "@/lib/chat";

it("keeps delivery separate from bubbles and rejects stale updates", () => {
  const queued = create(DeliverySchema, {
    owner: "inbox", generation: 2n, revision: 3n,
    inputs: [{ id: 7n, generation: 2n, origin: Message_Origin.AGENT, state: DeliveryInput_State.QUEUED, preview: "question from child", status: "queued behind command #4" }],
    waits: [{ id: 1n, operationId: 12n, label: "agents · task 12 (yieldable observation)" }],
  });
  let state = reduce(initialState, { type: "snapshot", snapshot: create(SnapshotSchema, { conversationId: "c1", agents: [{ status: { name: "root" }, delivery: queued }] }) });
  expect(state.agents[0].blocks).toEqual([]);
  expect(exportMarkdown(state.agents[0].blocks)).toBe("");
  expect(state.agents[0].delivery?.inputs[0].preview).toBe("question from child");
  const accepted = create(DeliverySchema, { ...queued, revision: 4n, inputs: [{ ...queued.inputs[0], state: DeliveryInput_State.ACCEPTED, preview: "", status: "accepted into conversation · awaiting provider submission" }] });
  const update = (delivery: typeof queued) => ({ type: "update" as const, update: create(AgentUpdateSchema, { agent: "root", change: { case: "delivery" as const, value: delivery } }) });
  state = reduce(state, update(accepted));
  state = reduce(state, update(queued));
  expect(state.agents[0].delivery?.revision).toBe(4n);
  expect(state.agents[0].delivery?.inputs[0].preview).toBe("");
  const submitted = create(DeliverySchema, { ...accepted, revision: 5n, inputs: [{ ...accepted.inputs[0], state: DeliveryInput_State.SUBMITTED, request: 9n, status: "submitted to provider · request #9 (not a read receipt)" }], waits: [] });
  // A reconnect replaces the projection, not appends another message.
  state = reduce(state, { type: "snapshot", snapshot: create(SnapshotSchema, { conversationId: "c1", agents: [{ status: { name: "root" }, delivery: submitted }] }) });
  state = reduce(state, update(accepted));
  expect(state.agents[0].delivery?.revision).toBe(5n);
  expect(state.agents[0].blocks).toEqual([]);
  expect(state.nextKey).toBe(0);
});

