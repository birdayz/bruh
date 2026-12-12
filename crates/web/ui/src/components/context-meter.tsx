import { CircleGauge, X } from "lucide-react";
import { useCallback, useState } from "react";
import {
  Context,
  ContextTrigger,
  ContextContent,
  ContextContentHeader,
  ContextContentBody,
} from "./ai-elements/context";
import { contextLevel } from "@/lib/chat";
import type { AgentStatus } from "@/gen/bruh/web/v1/web_pb";

/** From these shares of the window, the meter is drawn in a warning and in an error ink. */
const WARNING_AT = 0.7;
const CRITICAL_AT = 0.9;
export function contextTone(used: number, capacity: number): "warning" | "critical" | undefined {
  const share = used / capacity;
  return share >= CRITICAL_AT ? "critical" : share >= WARNING_AT ? "warning" : undefined;
}
const percent = new Intl.NumberFormat("en-US", { maximumFractionDigits: 1, style: "percent" });

export function ContextMeter({ status }: { status: AgentStatus | undefined }) {
  const [open, setOpen] = useState(false);
  const triggerRef = useCallback((node: HTMLButtonElement | null) => {
    if (!node) return;
    // Radix prevents touch's synthetic click. Do that in a non-passive native
    // listener, rather than React's passive touch handler, and open on touch.
    const touch = (event: TouchEvent) => {
      event.preventDefault();
      setOpen(true);
    };
    node.addEventListener("touchstart", touch, { passive: false });
    return () => node.removeEventListener("touchstart", touch);
  }, []);
  const level = contextLevel(status);
  const maximum =
    status?.contextWindow === undefined ? 0 : Number(status.contextWindow);
  const cost = status?.cost;
  const n = (value: bigint | number | undefined) =>
    cost && cost.steps ? Number(value ?? 0).toLocaleString() : "—";
  if (level === null || !maximum)
    return (
      <span
        className="context-unknown"
        role="img"
        aria-label="Context usage unknown"
        title={
          maximum
            ? `Context capacity: ${maximum.toLocaleString()} tokens. Usage appears after the first model response.`
            : "This provider has not reported context capacity."
        }
      >
        <CircleGauge size={16} aria-hidden="true" />
        <span>—</span>
      </span>
    );
  const tone = contextTone(level, maximum);
  return (
    <Context
      usedTokens={level}
      maxTokens={maximum}
      open={open}
      onOpenChange={setOpen}
    >
      <ContextTrigger
        ref={triggerRef}
        className="context-trigger"
        aria-label={`Context usage ${percent.format(level / maximum)}`}
        data-level={tone}
        onClick={() => setOpen(true)}
        aria-expanded={open}
      />
      <ContextContent
        side="top"
        align="end"
        collisionPadding={12}
        className="context-popover"
        data-level={tone}
      >
        <div className="context-heading">
          Context window<span>Last measured prompt</span>
          <button
            type="button"
            className="context-close"
            aria-label="Close context details"
            onClick={() => setOpen(false)}
          >
            <X size={14} />
          </button>
        </div>
        <ContextContentHeader className="context-header" />
        <ContextContentBody className="context-body">
          <p className="context-section">Spend so far</p>
          <div className="usage-row">
            <span>Fresh input</span>
            <b>{n(cost?.freshInput)}</b>
          </div>
          <div className="usage-row">
            <span>Cached input</span>
            <b>{n(cost?.cachedInput)}</b>
          </div>
          <div className="usage-row">
            <span>Cache writes</span>
            <b>{n(cost?.cacheWrite)}</b>
          </div>
          <div className="usage-row">
            <span>Output tokens</span>
            <b>{n(cost?.output)}</b>
          </div>
          <div className="usage-row">
            <span>Model steps</span>
            <b>{n(cost?.steps)}</b>
          </div>
        </ContextContentBody>
      </ContextContent>
    </Context>
  );
}
