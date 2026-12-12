import { create } from "@bufbuild/protobuf";
import { expect, it } from "vitest";
import { AgentLiveStep_Kind, AgentState, AgentStatusSchema } from "@/gen/bruh/web/v1/web_pb";
import { waitingNotice } from "./agents";

it("says nothing beside the working dots but a retry or progress", () => {
  const status = (kind: AgentLiveStep_Kind, extra = {}) =>
    create(AgentStatusSchema, {
      state: AgentState.RUNNING,
      activity: { tool: "script", args: '{"source":"const S = 1"}' },
      liveStep: { kind, ...extra },
    });
  expect(waitingNotice(status(AgentLiveStep_Kind.REASONING))).toBe("");
  expect(waitingNotice(status(AgentLiveStep_Kind.AWAITING_PROVIDER))).toBe("");
  expect(waitingNotice(status(AgentLiveStep_Kind.RESPONDING))).toBe("");
  expect(
    waitingNotice(status(AgentLiveStep_Kind.RETRY, { retry: { attempt: 1, maxRetries: 5, delayMs: 3000n, error: "overloaded" } })),
  ).toBe("retry 1/5 in 3s · overloaded");
  expect(
    waitingNotice(status(AgentLiveStep_Kind.PROGRESS, { progress: { purpose: "compacting", completed: 1n, total: 4n } })),
  ).toBe("compacting 25%");
});
