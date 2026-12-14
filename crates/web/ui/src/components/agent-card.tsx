import { Agent, AgentContent, AgentHeader, AgentInstructions, AgentTools } from "./ai-elements/agent";
import type { AgentSpawn } from "@/lib/chat";

/**
 * AI Elements' Agent for an agent a call started: who, on what, told what, with
 * which tools. One that names no model runs on its creator's: `creator` says
 * which, and the card marks it inherited.
 */
export function AgentCard({
  spawn,
  color,
  creator,
}: {
  spawn: AgentSpawn;
  color?: string;
  creator?: { model: string; effort?: string };
}) {
  const asked = [spawn.provider, spawn.model].filter(Boolean).join(" · ") || undefined;
  const inherited = !asked && !!creator?.model;
  const model = asked ?? (creator?.model || undefined);
  const effort = spawn.effort || (inherited ? creator?.effort : undefined);
  const status = [effort && `${effort} effort`, inherited && "inherited"].filter(Boolean).join(" · ");
  const where = [spawn.computer && `on ${spawn.computer}`, spawn.cwd && `in ${spawn.cwd}`].filter(Boolean).join(" ");
  return (
    <Agent className="agent-card" data-failed={spawn.failed || undefined} style={color ? { borderLeftColor: color } : undefined}>
      <AgentHeader
        name={spawn.name}
        model={model}
        color={color}
        status={
          spawn.failed ? <span className="agent-card-status failed">did not start</span>
            : <span className="agent-card-status" title={inherited ? "Runs on the model of the agent that started it" : undefined}>
                {status || (model ? "" : "creator's model")}
              </span>
        }
      />
      {(spawn.task || spawn.tools || where) && (
        <AgentContent className="agent-card-content">
          {where && <p className="agent-card-where">{where}</p>}
          {spawn.task && <AgentInstructions className="agent-card-task">{spawn.task}</AgentInstructions>}
          {spawn.tools && <AgentTools tools={spawn.tools} />}
        </AgentContent>
      )}
    </Agent>
  );
}
