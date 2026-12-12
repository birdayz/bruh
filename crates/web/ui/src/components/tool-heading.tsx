import { useEffect, useState } from "react";
import { CheckIcon, ChevronDownIcon, ClockIcon, XIcon } from "lucide-react";
import { CollapsibleTrigger } from "@/components/ui/collapsible";
import { formatDuration } from "@/lib/tool-summary";
import type { ToolPart } from "./ai-elements/tool";

/**
 * Only the live counter rerenders on each tick, not the tool's input or output.
 * Tenths are shown for the first minute; after that whole seconds, so a long
 * build ticks once a second instead of ten times.
 */
export function RunningToolTime({ startedAt }: { startedAt: number }) {
  const [now, setNow] = useState(() => performance.now());
  const minutes = now - startedAt >= 60_000;
  useEffect(() => {
    const timer = window.setInterval(() => setNow(performance.now()), minutes ? 1000 : 100);
    return () => window.clearInterval(timer);
  }, [minutes]);
  const elapsed = now - startedAt;
  return elapsed >= 1000 ? <span className="tool-heading-elapsed">{formatDuration(elapsed)}</span> : null;
}

const STATUS_LABELS: Record<ToolPart["state"], string> = {
  "approval-requested": "Awaiting approval",
  "approval-responded": "Responded",
  "input-streaming": "Pending",
  "input-available": "Running",
  "output-available": "Completed",
  "output-denied": "Denied",
  "output-error": "Error",
};

/**
 * Where a call stands, legible without colour: a ring while it runs, a tick or
 * a cross once it has ended. The word is there for assistive technology.
 */
export function ToolStatus({ state }: { state: ToolPart["state"] }) {
  const running = state === "input-available" || state === "input-streaming" || state === "approval-responded";
  const icon = running ? (
    <span className="tool-spinner" aria-hidden />
  ) : state === "output-error" || state === "output-denied" ? (
    <XIcon aria-hidden />
  ) : state === "approval-requested" ? (
    <ClockIcon aria-hidden />
  ) : (
    <CheckIcon aria-hidden />
  );
  return (
    <span className="tool-status" data-status={state}>
      {icon}
      <span className="sr-only">{STATUS_LABELS[state]}</span>
    </span>
  );
}

/** A tool card's heading: how the call stands, what was called and on what, and how long it took. */
export function ToolHeading({
  title,
  detail,
  fileSummary,
  elapsed,
  startedAt,
  state,
}: {
  title: string;
  /** Arguments are set as code; prose, such as a script's call count, is not. */
  detail?: { text: string; code: boolean };
  /** File-change summary badge for direct edit/write calls. */
  fileSummary?: { files?: number; added: number; removed: number };
  elapsed?: string;
  startedAt?: number;
  state: ToolPart["state"];
}) {
  return (
    <CollapsibleTrigger className="tool-heading" data-status={state}>
      <ToolStatus state={state} />
      <span className="tool-heading-name">{title}</span>
      {detail && (
        <span
          className={`tool-heading-detail${detail.code ? " tool-heading-code" : ""}`}
          title={detail.text}
        >
          {detail.text}
        </span>
      )}
      {fileSummary && (
        <span className="tool-heading-files">
          {fileSummary.files !== undefined && (
            <span className="tool-heading-files-count">
              {fileSummary.files} file{fileSummary.files === 1 ? "" : "s"}
            </span>
          )}
          <span className="diff-stat-add">+{fileSummary.added}</span>
          <span className="diff-stat-del">−{fileSummary.removed}</span>
        </span>
      )}
      {elapsed ? (
        <span className="tool-heading-elapsed">{elapsed}</span>
      ) : state === "input-available" && startedAt !== undefined ? (
        <RunningToolTime startedAt={startedAt} />
      ) : null}
      <ChevronDownIcon className="tool-heading-chevron" aria-hidden />
    </CollapsibleTrigger>
  );
}
