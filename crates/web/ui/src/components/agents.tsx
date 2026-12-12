import { useState } from "react";
import {
  ChevronDown,
  CircleAlert,
  CircleX,
  LoaderCircle,
  Trash2,
} from "lucide-react";
import { AgentState } from "@/gen/bruh/web/v1/web_pb";
import type { AgentView } from "@/lib/chat";
import {
  agentColor,
  formatSpend,
  summarizeAgentActivity,
} from "@/lib/agents";
import { MOBILE_QUERY } from "@/lib/layout";
import { Tooltip, TooltipContent, TooltipTrigger } from "./ui/tooltip";

/** A phone or a touch screen starts with the list closed: its height is the transcript's. */
const startsClosed = () =>
  typeof matchMedia === "function" && matchMedia(`${MOBILE_QUERY}, (pointer: coarse)`).matches;

export function AgentIndicator({ agent }: { agent: AgentView }) {
  const { state, pausedReason, lastError } = agent.status;
  if (state === AgentState.RUNNING)
    return (
      <LoaderCircle
        size={12}
        className="agent-state animate-spin"
        aria-label="Running"
      />
    );
  if (state === AgentState.PAUSED)
    return (
      <Tooltip>
        <TooltipTrigger asChild>
          <CircleAlert
            size={12}
            className="agent-state paused"
            aria-label={`Paused: ${pausedReason || "waiting for you"}`}
          />
        </TooltipTrigger>
        <TooltipContent>
          Paused{pausedReason ? `: ${pausedReason}` : " until you reply"}
        </TooltipContent>
      </Tooltip>
    );
  if (lastError)
    return (
      <Tooltip>
        <TooltipTrigger asChild>
          <CircleX
            size={12}
            className="agent-state failed"
            aria-label={`Last turn failed: ${lastError}`}
          />
        </TooltipTrigger>
        <TooltipContent>Last turn failed: {lastError}</TooltipContent>
      </Tooltip>
    );
  return <i className="agent-state idle" aria-label="Idle" />;
}

/** The conversation's agents in tree order; one is the transcript shown. */
export function AgentsPanel({
  agents,
  viewing,
  onView,
  onDelete,
  canDelete,
}: {
  agents: AgentView[];
  viewing: string;
  onView: (name: string) => void;
  onDelete: (name: string) => void;
  canDelete: boolean;
}) {
  const [open, setOpen] = useState(() => !startsClosed());
  if (agents.length < 2) return null;
  const running = agents.filter(
    (a) => a.status.state === AgentState.RUNNING,
  ).length;
  // Closed, the heading is all there is to see: it says who needs something.
  const paused = agents.filter((a) => a.status.state === AgentState.PAUSED).length;
  const failed = agents.filter(
    (a) =>
      !!a.status.lastError &&
      a.status.state !== AgentState.RUNNING &&
      a.status.state !== AgentState.PAUSED,
  ).length;
  const root = agents[0].name;
  return (
    <section className="agents-panel" aria-label="Agents">
      <button
        className="agents-heading"
        onClick={() => setOpen(!open)}
        aria-expanded={open}
      >
        <span className="agents-title">Agents</span>
        <span className="agents-count">
          {agents.length}
          {running ? ` · ${running} running` : ""}
          {paused > 0 && <span className="agents-flag"> · {paused} paused</span>}
          {failed > 0 && <span className="agents-flag failed"> · {failed} failed</span>}
        </span>
        <ChevronDown size={13} className={open ? "" : "-rotate-90"} />
      </button>
      {open && (
        <ul className="agents-list">
          {agents.map((agent) => {
            const isRoot = agent.name === root;
            const spend = formatSpend(agent.status.cost);
            const activity = summarizeAgentActivity(agent.status);
            const failed =
              !!agent.status.lastError &&
              agent.status.state !== AgentState.RUNNING;
            return (
              <li
                key={agent.name}
                className={`agent-row ${agent.name === viewing ? "selected" : ""}`}
                style={
                  {
                    "--agent-color": agentColor(agent.name, isRoot),
                    paddingLeft: 8 + agent.status.depth * 16,
                  } as React.CSSProperties
                }
              >
                <button
                  className="agent-select"
                  onClick={() => onView(agent.name)}
                  aria-current={agent.name === viewing}
                  title={`Show ${agent.name}’s conversation`}
                >
                  <AgentIndicator agent={agent} />
                  <span className="agent-name">{agent.name}</span>
                  {agent.status.model && (
                    <span className="agent-model" title={agent.status.model}>
                      {agent.status.model}
                    </span>
                  )}
                  {!activity && failed ? (
                    <span
                      className="agent-activity failed"
                      title={agent.status.lastError}
                    >
                      {agent.status.lastError}
                    </span>
                  ) : (
                    <span className="agent-activity" title={activity}>
                      {activity ||
                        (agent.status.state === AgentState.PAUSED
                          ? agent.status.pausedReason || "paused"
                          : "")}
                    </span>
                  )}
                  {spend.short && (
                    <span className="agent-spend" title={spend.long}>
                      {spend.short}
                    </span>
                  )}
                </button>
                {!isRoot && (
                  <button
                    className="icon-button agent-delete"
                    aria-label={`Delete ${agent.name}`}
                    title="Delete agent"
                    disabled={!canDelete}
                    onClick={() => {
                      const below = agents.filter(
                        (a) => a.status.parent === agent.name,
                      ).length;
                      if (
                        window.confirm(
                          `Delete ${agent.name}${below ? " and the agents it created" : ""}? Its conversation is gone for good.`,
                        )
                      )
                        onDelete(agent.name);
                    }}
                  >
                    <Trash2 size={13} />
                  </button>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
