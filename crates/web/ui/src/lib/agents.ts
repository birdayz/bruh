import {
  type AgentStatus,
  AgentLiveStep_Kind,
  AgentState,
  type Call,
  type Cost,
} from "@/gen/bruh/web/v1/web_pb";

const PALETTE = [210, 28, 280, 160, 340, 95, 250, 55];

/** A stable colour for an agent: hashed from its name; the root has its own. */
export function agentColor(name: string, root: boolean): string {
  if (root) return "var(--primary)";
  let hash = 0;
  for (const c of name) hash = (hash * 31 + c.codePointAt(0)!) >>> 0;
  return `oklch(0.64 0.12 ${PALETTE[hash % PALETTE.length]})`;
}

const KEYS = [
  "command",
  "path",
  "url",
  "query",
  "pattern",
  "to",
  "name",
  "message",
  "task",
  "action",
];

/** A call in a few words: the tool and the argument that says the most. */
export function summarizeCall(call: Call | undefined): string {
  if (!call) return "";
  let detail = "";
  try {
    const args = JSON.parse(call.args || "{}") as Record<string, unknown>;
    const key =
      KEYS.find((k) => typeof args[k] === "string" && args[k]) ??
      Object.keys(args).find((k) => typeof args[k] === "string" && args[k]);
    if (key) detail = String(args[key]);
  } catch {
    detail = call.args;
  }
  detail = detail.replace(/\s+/g, " ").trim();
  if (detail.length > 60) detail = detail.slice(0, 59) + "…";
  return detail ? `${call.tool} · ${detail}` : call.tool;
}

/**
 * What the transcript's working dots say beside them: only a retry or progress
 * worth waiting for. The running call is already its own block above, and
 * "Thinking" is the Reasoning block's word.
 */
export function waitingNotice(status: AgentStatus): string {
  const kind = status.liveStep?.kind;
  if (kind !== AgentLiveStep_Kind.RETRY && kind !== AgentLiveStep_Kind.PROGRESS) return "";
  return summarizeAgentActivity({ ...status, activity: undefined });
}

/** Live summary for an agent row or status indicator. */
export function summarizeAgentActivity(status: AgentStatus): string {
  if (status.state !== AgentState.RUNNING) {
    return summarizeCall(status.activity);
  }
  const call = summarizeCall(status.activity);
  if (call) {
    const extra =
      status.liveStep && status.liveStep.runningTools > 1
        ? ` (+${status.liveStep.runningTools - 1})`
        : "";
    return `${call}${extra}`;
  }
  const step = status.liveStep;
  if (!step) return "";
  switch (step.kind) {
    case AgentLiveStep_Kind.AWAITING_PROVIDER:
      return "awaiting provider";
    case AgentLiveStep_Kind.RETRY: {
      const r = step.retry;
      if (!r) return "retrying";
      const secs = Math.max(0, Math.round(Number(r.delayMs) / 1000));
      const msg = r.error.split(/\r?\n/)[0].trim();
      const short = msg.length > 48 ? msg.slice(0, 47) + "…" : msg;
      return short
        ? `retry ${r.attempt}/${r.maxRetries} in ${secs}s · ${short}`
        : `retry ${r.attempt}/${r.maxRetries} in ${secs}s`;
    }
    case AgentLiveStep_Kind.REASONING:
      return step.streamBytes > 0n
        ? `reasoning (${compact.format(Number(step.streamBytes))})`
        : "reasoning";
    case AgentLiveStep_Kind.RESPONDING:
      return step.streamBytes > 0n
        ? `responding (${compact.format(Number(step.streamBytes))})`
        : "responding";
    case AgentLiveStep_Kind.PROGRESS: {
      const p = step.progress;
      if (!p) return "working";
      const total = Number(p.total);
      const completed = Number(p.completed);
      const pct = total > 0 ? Math.floor((Math.min(completed, total) * 100) / total) : 0;
      return `${p.purpose} ${pct}%`;
    }
    case AgentLiveStep_Kind.CHECKING_STOP:
      return "checking stop";
    case AgentLiveStep_Kind.RUNNING_TOOLS:
      return step.runningTools > 1
        ? `running ${step.runningTools} tools`
        : "running tool";
    default:
      return "";
  }
}

const compact = new Intl.NumberFormat("en", {
  notation: "compact",
  maximumFractionDigits: 1,
});

export function formatSpend(cost: Cost | undefined): {
  short: string;
  long: string;
} {
  if (!cost || !cost.steps) return { short: "", long: "No spend yet" };
  const input = cost.freshInput + cost.cachedInput + cost.cacheWrite;
  return {
    short: `${compact.format(input + cost.output)} tok`,
    long: `${cost.steps} step${cost.steps === 1 ? "" : "s"} · ${compact.format(input)} in (${compact.format(cost.cachedInput)} cached) · ${compact.format(cost.output)} out`,
  };
}
