import { useEffect, useState } from "react";
import { CollapsibleTrigger } from "@/components/ui/collapsible";
import { formatDuration } from "@/lib/tool-summary";
import { ChevronDownIcon, FilePenLineIcon, TerminalSquareIcon, WrenchIcon } from "lucide-react";
import { getStatusBadge, type ToolPart } from "./ai-elements/tool";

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

/** A tool card's heading: what was called and on what, how long it took, and how it ended. */
export function ToolHeading({
  title,
  kind = "tool",
  detail,
  fileSummary,
  elapsed,
  startedAt,
  state,
}: {
  title: string;
  kind?: "script" | "edit" | "tool";
  /** Arguments are set as code; prose, such as a script's call count, is not. */
  detail?: { text: string; code: boolean };
  /** File-change summary badge for direct edit/write calls. */
  fileSummary?: { files?: number; added: number; removed: number };
  elapsed?: string;
  startedAt?: number;
  state: ToolPart["state"];
}) {
  const Icon =
    kind === "script"
      ? TerminalSquareIcon
      : kind === "edit"
        ? FilePenLineIcon
        : WrenchIcon;
  return (
    <CollapsibleTrigger className="tool-heading">
      <Icon className="size-4 shrink-0 text-muted-foreground" aria-hidden />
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
      {getStatusBadge(state)}
      <ChevronDownIcon className="tool-heading-chevron size-4 shrink-0 text-muted-foreground" aria-hidden />
    </CollapsibleTrigger>
  );
}
