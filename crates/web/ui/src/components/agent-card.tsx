import { CircleXIcon, FolderIcon, MonitorIcon } from "lucide-react";
import { Agent, AgentContent, AgentHeader, AgentInstructions, AgentTools } from "./ai-elements/agent";
import { CardPreview } from "./card-preview";
import type { AgentSpawn } from "@/lib/chat";

/** A start, not the agent's current state. Only the call that failed owns its error. */
export function AgentCard({
  spawn,
  color,
  creator,
  anchor,
}: {
  spawn: AgentSpawn;
  color?: string;
  creator?: { model: string; effort?: string };
  /** Its id in the page, where a reply to its task links. */
  anchor?: string;
}) {
  const inherited = !spawn.provider && !spawn.model;
  const model = inherited ? creator?.model : spawn.model;
  const effort = spawn.effort || (inherited ? creator?.effort : undefined);
  return (
    <Agent id={anchor} className="agent-card" data-failed={spawn.failed || undefined} style={color ? { borderLeftColor: color } : undefined}>
      <AgentHeader
        name={spawn.name}
        color={color}
        status={spawn.failed && <span className="agent-card-failed"><CircleXIcon size={14} />Start failed</span>}
      >
        <div className="agent-card-meta">
          {spawn.provider && <span>{spawn.provider}</span>}
          {model && <span className="font-mono">{model}</span>}
          {inherited && <span>{model ? "inherited" : "creator's model"}</span>}
          {effort && <span>{effort} effort</span>}
        </div>
      </AgentHeader>
      <AgentContent>
        {spawn.error && (
          <div className="agent-card-error">
            <CardPreview text={spawn.error} label="error">{text => <p>{text}</p>}</CardPreview>
          </div>
        )}
        {spawn.task && (
          <AgentInstructions className="agent-card-task">
            <CardPreview text={spawn.task} label="task">{text => <p>{text}</p>}</CardPreview>
          </AgentInstructions>
        )}
        {(spawn.computer || spawn.cwd || spawn.tools) && (
          <div className="agent-card-settings">
            {spawn.computer && <span><MonitorIcon size={14} aria-label="Computer" />{spawn.computer}</span>}
            {spawn.cwd && <span><FolderIcon size={14} aria-label="Directory" /><code>{spawn.cwd}</code></span>}
            {spawn.tools && <AgentTools tools={spawn.tools} />}
          </div>
        )}
      </AgentContent>
    </Agent>
  );
}
