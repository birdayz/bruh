"use client";

// Modified for bruh; see ../../../UPSTREAM.md for upstream provenance and changes.
// Changes: imports from this repository's ui components; an agent's tools are
// names (bruh agents take a subset of their creator's tools, not schemas), so
// they are badges rather than an accordion of schemas, and there is no output
// schema; a wrapping header takes the accent colour, status and metadata.
// The card supplies spacing and an expandable, unlabelled task.

import { Badge } from "@/components/ui/badge";
import { cn } from "@/lib/utils";
import { BotIcon } from "lucide-react";
import type { ComponentProps, ReactNode } from "react";
import { memo } from "react";

export type AgentProps = ComponentProps<"div">;

export const Agent = memo(({ className, ...props }: AgentProps) => (
  <div
    className={cn("not-prose w-full", className)}
    {...props}
  />
));

export type AgentHeaderProps = ComponentProps<"div"> & {
  name: string;
  /** The agent's colour in this conversation. */
  color?: string;
  /** Beside the name: how the start went. */
  status?: ReactNode;
};

export const AgentHeader = memo(
  ({ className, name, color, status, children, ...props }: AgentHeaderProps) => (
    <div className={cn("agent-card-header", className)} {...props}>
      <span className="agent-card-name" style={color ? { color: `color-mix(in srgb, ${color} 68%, var(--foreground))` } : undefined}>
        <BotIcon size={16} className="shrink-0" />{name}
      </span>
      {status}
      {children}
    </div>
  )
);

export type AgentContentProps = ComponentProps<"div">;

export const AgentContent = memo(
  ({ className, ...props }: AgentContentProps) => (
    <div className={cn("agent-card-content", className)} {...props} />
  )
);

export type AgentInstructionsProps = ComponentProps<"div">;

export const AgentInstructions = memo((props: AgentInstructionsProps) => <div {...props} />);

export type AgentToolsProps = ComponentProps<"div"> & {
  tools: string[];
};

export const AgentTools = memo(({ className, tools, ...props }: AgentToolsProps) => (
  <div className={cn("flex flex-wrap items-center gap-1", className)} {...props}>
    <span>{tools.length ? "Tools" : "No inherited tools"}</span>
    {tools.map((tool) => (
      <Badge className="max-w-full font-mono text-xs whitespace-normal" key={tool} variant="outline">
        {tool}
      </Badge>
    ))}
  </div>
));

Agent.displayName = "Agent";
AgentHeader.displayName = "AgentHeader";
AgentContent.displayName = "AgentContent";
AgentInstructions.displayName = "AgentInstructions";
AgentTools.displayName = "AgentTools";
