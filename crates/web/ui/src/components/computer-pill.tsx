import { Server, ServerOff } from "lucide-react";
import { ExecutionTarget_Connection, type ExecutionTarget } from "@/gen/bruh/web/v1/web_pb";

/** How an agent's computer connection stands, in a word; empty while it serves calls. */
export function connectionWord(target: ExecutionTarget): "" | "connecting" | "disconnected" {
  switch (target.connection) {
    case ExecutionTarget_Connection.CONNECTED:
      return "";
    case ExecutionTarget_Connection.CONNECTING:
      return "connecting";
    default:
      return "disconnected";
  }
}

/** Where `agent`'s calls run, and what that means while there is no connection. */
export function computerTitle(agent: string, target: ExecutionTarget): string {
  const lines = [`${agent}'s shell and file tools run on ${target.computer}`];
  if (target.endpoint) lines.push(target.endpoint);
  if (target.cwd) lines.push(`in ${target.cwd}`);
  const word = connectionWord(target);
  if (word === "connecting") lines.push("Connecting…");
  if (word === "disconnected")
    lines.push("Not connected: its calls are refused until it attaches again; nothing runs here instead.");
  if (target.error) lines.push(target.error);
  return lines.join("\n");
}

/**
 * The remote computer the agent on screen is attached to, beside a server
 * icon; nothing while it runs on the host itself
 * (docs/specs/computers.md#indicator).
 */
export function ComputerPill({ agent, target }: { agent: string; target: ExecutionTarget | undefined }) {
  if (!target) return null;
  const word = connectionWord(target);
  const Icon = word === "disconnected" ? ServerOff : Server;
  return (
    <span
      className={`computer-pill ${word}`}
      title={computerTitle(agent, target)}
      aria-label={`${agent} is attached to computer ${target.computer}${word ? `, ${word}` : ""}`}
    >
      <Icon size={13} aria-hidden="true" />
      <span className="computer-pill-name">{target.computer}</span>
      {word && <em>{word}</em>}
    </span>
  );
}
