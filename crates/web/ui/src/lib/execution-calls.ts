import { createContext } from "react";
import type { ActivityGroup_Kind } from "@/gen/bruh/web/v1/effects_pb";
import type { CodeExecution } from "./chat";
import { client } from "./rpc";

/** The transcript a script's calls belong to: what `ListExecutionCalls` needs beside the call's id. */
export type ExecutionScope = { conversationId: string; agent: string };
export const ExecutionScopeContext = createContext<ExecutionScope>({ conversationId: "", agent: "" });

/** A call from the call log, with its place among all the script's calls. */
export type LoggedCall = CodeExecution["calls"][number] & { ordinal: number };
/** Which of a script's calls: one activity group's (a tool group by name), or all of them. */
export type CallSelection = { kind?: ActivityGroup_Kind; name?: string };

/** A logged text as shown: said so when the log clipped it or, past its bound, kept only its size. */
function logged(text: string, bytes: bigint | undefined, bare: boolean): string {
  if (bare) return `[not recorded: the call log is full · ${Number(bytes ?? 0).toLocaleString()} bytes]`;
  if (bytes !== undefined && Number(bytes) > text.length) return `${text}… [clipped: ${Number(bytes).toLocaleString()} bytes in all]`;
  return text;
}

/** How the audit marks a call still running when its script ended. */
export const UNSETTLED = "[uncertain:";

/** Calls asked for at a time. */
export const CALL_PAGE = 100;

/**
 * A page of one script's calls from the call log (RFC 0036 § Every call,
 * recorded): `offset` counts within the selection, `total` is the selection's size.
 */
export async function listExecutionCalls(scope: ExecutionScope, callId: string, selection: CallSelection, offset: number, expectedTotal?: number, limit = CALL_PAGE): Promise<{ calls: LoggedCall[]; total: number; unrecorded: number }> {
  const response = await client.listExecutionCalls({
    conversationId: scope.conversationId, agent: scope.agent, callId,
    kind: selection.kind, name: selection.name, offset, limit, expectedTotal,
  });
  return {
    total: response.total,
    unrecorded: response.unrecorded,
    calls: response.calls.map((call) => ({
      name: call.name,
      arguments: logged(call.arguments, call.argumentsBytes, call.bare),
      result: logged(call.result, call.resultBytes, call.bare),
      is_error: call.isError,
      elapsed_ms: call.elapsedMs === undefined ? undefined : Number(call.elapsedMs),
      computer: call.computer, ordinal: call.ordinal,
    })),
  };
}
