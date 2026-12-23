import { createContext } from "react";
import type { ActivityGroup_Kind } from "@/gen/bruh/web/v1/effects_pb";
import type { CodeExecution } from "./chat";
import { client } from "./rpc";

/** The transcript a script's calls belong to: what `ListExecutionCalls` needs beside the call's id. */
export type ExecutionScope = { conversationId: string; agent: string };
export const ExecutionScopeContext = createContext<ExecutionScope>({ conversationId: "", agent: "" });

/** A call from the session's call log, with its place among all the script's calls. */
export type LoggedCall = CodeExecution["calls"][number] & { ordinal: number };
/** Which of a script's calls: one activity group's (a tool group by name), or all of them. */
export type CallSelection = { kind?: ActivityGroup_Kind; name?: string };

/** Calls asked for at a time. */
export const CALL_PAGE = 100;

/**
 * A page of one script's calls from the call log (RFC 0036 § Every call,
 * recorded): `offset` counts within the selection, `total` is the selection's size.
 */
export async function listExecutionCalls(scope: ExecutionScope, callId: string, selection: CallSelection, offset: number, limit = CALL_PAGE): Promise<{ calls: LoggedCall[]; total: number }> {
  const response = await client.listExecutionCalls({
    conversationId: scope.conversationId, agent: scope.agent, callId,
    kind: selection.kind, name: selection.name, offset, limit,
  });
  return {
    total: response.total,
    calls: response.calls.map((call) => ({
      name: call.name, arguments: call.arguments, result: call.result, is_error: call.isError,
      elapsed_ms: call.elapsedMs === undefined ? undefined : Number(call.elapsedMs),
      computer: call.computer, ordinal: call.ordinal,
    })),
  };
}
