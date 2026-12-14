"use client";

// Modified for bruh; see ../../../UPSTREAM.md for upstream provenance and changes.
// Changes: imports from this repository's ui components; an agent's tools are
// names (bruh agents take a subset of their creator's tools, not schemas), so
// they are badges rather than an accordion of schemas, and there is no output
// schema; the header takes an accent colour and a status; tighter, even padding.

import { Badge } from "@/components/ui/badge";
import { cn } from "@/lib/utils";
import { BotIcon } from "lucide-react";
import type { ComponentProps, ReactNode } from "react";
import { memo } from "react";

export type AgentProps = ComponentProps<"div">;

export const Agent = memo(({ className, ...props }: AgentProps) => (
  <div
    className={cn("not-prose w-full rounded-md border", className)}
    {...props}
  />
));

export type AgentHeaderProps = ComponentProps<"div"> & {
  name: string;
  model?: string;
  /** The agent's colour in this conversation. */
  color?: string;
  /** Beside the name: how the start went. */
  status?: ReactNode;
};

export const AgentHeader = memo(
  ({ className, name, model, color, status, ...props }: AgentHeaderProps) => (
    <div
      className={cn(
        "flex w-full items-center justify-between gap-4 px-3 py-2.5",
        className
      )}
      {...props}
    >
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <BotIcon className="size-4 shrink-0 text-muted-foreground" style={color ? { color } : undefined} />
        <span className="font-medium text-sm" style={color ? { color } : undefined}>{name}</span>
        {model && (
          <Badge className="font-mono text-xs" variant="secondary">
            {model}
          </Badge>
        )}
      </div>
      {status}
    </div>
  )
);

export type AgentContentProps = ComponentProps<"div">;

export const AgentContent = memo(
  ({ className, ...props }: AgentContentProps) => (
    <div className={cn("space-y-3 px-3 pb-3", className)} {...props} />
  )
);

export type AgentInstructionsProps = ComponentProps<"div"> & {
  children: string;
};

export const AgentInstructions = memo(
  ({ className, children, ...props }: AgentInstructionsProps) => (
    <div className={cn("space-y-1.5", className)} {...props}>
      <span className="font-medium text-muted-foreground text-xs">
        Instructions
      </span>
      <div className="rounded-md bg-muted/50 px-3 py-2 text-muted-foreground text-sm">
        <p>{children}</p>
      </div>
    </div>
  )
);

export type AgentToolsProps = ComponentProps<"div"> & {
  tools: string[];
};

export const AgentTools = memo(({ className, tools, ...props }: AgentToolsProps) => (
  <div className={cn("space-y-1.5", className)} {...props}>
    <span className="font-medium text-muted-foreground text-xs">Tools</span>
    <div className="flex flex-wrap gap-1">
      {tools.map((tool) => (
        <Badge className="font-mono text-xs" key={tool} variant="outline">
          {tool}
        </Badge>
      ))}
    </div>
  </div>
));

Agent.displayName = "Agent";
AgentHeader.displayName = "AgentHeader";
AgentContent.displayName = "AgentContent";
AgentInstructions.displayName = "AgentInstructions";
AgentTools.displayName = "AgentTools";
