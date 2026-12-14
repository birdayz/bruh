import { Agent, AgentContent, AgentHeader, AgentInstructions, AgentTools } from "./ai-elements/agent";
import type { AgentSpawn } from "@/lib/chat";

/** AI Elements' Agent for an agent a call started: who, on what, told what, with which tools. */
export function AgentCard({ spawn, color }: { spawn: AgentSpawn; color?: string }) {
  const model = [spawn.provider, spawn.model].filter(Boolean).join(" · ") || undefined;
  const where = [spawn.computer && `on ${spawn.computer}`, spawn.cwd && `in ${spawn.cwd}`].filter(Boolean).join(" ");
  return (
    <Agent className="agent-card" data-failed={spawn.failed || undefined} style={color ? { borderLeftColor: color } : undefined}>
      <AgentHeader
        name={spawn.name}
        model={model}
        color={color}
        status={
          spawn.failed ? <span className="agent-card-status failed">did not start</span>
            : <span className="agent-card-status">{spawn.effort ? `${spawn.effort} effort` : model ? "" : "your model"}</span>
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
