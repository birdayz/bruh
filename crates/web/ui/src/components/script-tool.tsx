import { useEffect, useRef, useState, type ReactNode } from "react";
import {
  CheckIcon,
  ChevronDownIcon,
  FilePenLineIcon,
  SquareIcon,
  TerminalIcon,
  TerminalSquareIcon,
  XIcon,
} from "lucide-react";
import { CodeBlock } from "./ai-elements/code-block";
import type { ToolPart } from "./ai-elements/tool";
import { FileDiffView } from "./diff-view";
import { RunningToolTime, ToolStatus } from "./tool-heading";
import { copyText } from "@/lib/clipboard";
import type { CodeExecution, ScriptActivity, ToolImage } from "@/lib/chat";
import type { LoggedCall } from "@/lib/execution-calls";
import { MoreCalls } from "./more-calls";
import { ToolImages } from "./tool-images";
import { ActivityRows, type ActivityEffects } from "./activity-rows";
import { formatDuration, sampleCalls, toolSummary } from "@/lib/tool-summary";

const PREVIEW_CHARS = 6000;
const PREVIEW_LINES = 40;

type Trace = { id: string; name: string; arguments: string; computer?: string; elapsed_ms?: number; result: { text: string; is_error: boolean } };
type ScriptResult = { result: { value: unknown; logs: string[] } | null; error: string | null; trace: Trace[] };
const record = (value: unknown): value is Record<string, unknown> => !!value && typeof value === "object" && !Array.isArray(value);

/** Reject unfamiliar envelopes rather than hiding any part of their output. */
export function parseScriptResult(text: string): ScriptResult | null {
  try {
    const value: unknown = JSON.parse(text);
    if (!record(value) || !(value.error === null || typeof value.error === "string") || !Array.isArray(value.trace)) return null;
    if (value.result !== null && (!record(value.result) || !("value" in value.result) || !Array.isArray(value.result.logs) || !value.result.logs.every((log: unknown) => typeof log === "string"))) return null;
    if (!value.trace.every((call: unknown) => record(call) && typeof call.id === "string" && typeof call.name === "string" && typeof call.arguments === "string" && record(call.result) && typeof call.result.text === "string" && typeof call.result.is_error === "boolean")) return null;
    return value as ScriptResult;
  } catch { return null; }
}

function pendingTask(text?: string): string | undefined {
  try {
    const value: unknown = JSON.parse(text ?? "");
    if (record(value) && ((typeof value.future_id === "number" && Number.isSafeInteger(value.future_id) && value.future_id >= 0) || (typeof value.future_id === "string" && /^(?:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}:)?\d+$/.test(value.future_id)))) return String(value.future_id);
  } catch { /* Not a task receipt. */ }
  return undefined;
}

function readable(value: unknown): string {
  return typeof value === "string" ? value : JSON.stringify(value, null, 2) ?? "undefined";
}
export function prettyJson(text: string): string {
  try { return JSON.stringify(JSON.parse(text), null, 2); } catch { return text; }
}
function readableCallResult(text: string): string {
  try {
    const value: unknown = JSON.parse(text);
    if (record(value) && typeof value.text === "string") return value.text;
    return readable(value);
  } catch { return text; }
}

/** Preview size bounds both DOM work and highlighting; copy always uses the original. */
export function ScriptSection({ title, label = title, text, language = "text", error = false }: {
  /** The visible heading; `label` names the section for assistive technology when the heading alone is ambiguous. */
  title: string; label?: string; text: string; language?: "typescript" | "bash" | "json" | "text"; error?: boolean;
}) {
  const [expanded, setExpanded] = useState(false);
  const [copyState, setCopyState] = useState("");
  const timer = useRef(0);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  const preview = text.slice(0, PREVIEW_CHARS).split("\n").slice(0, PREVIEW_LINES).join("\n");
  const long = preview.length < text.length;
  return (
    <section className={`script-section${error ? " script-error" : ""}`} role="group" aria-label={label}>
      <div className="script-section-header">
        <span className="script-section-title">{title}</span>
        <span className="script-copy-status" role="status">{copyState}</span>
        <button type="button" className="text-button script-copy" aria-label={`Copy ${label.toLowerCase()}`} onClick={async () => {
          const copied = await copyText(text);
          setCopyState(copied ? "Copied" : "Copy unavailable — select text to copy");
          window.clearTimeout(timer.current);
          timer.current = window.setTimeout(() => setCopyState(""), copied ? 2000 : 4000);
        }}>Copy</button>
      </div>
      <div className={`script-code-viewport${language === "typescript" ? "" : " script-wrap"}`} tabIndex={0} role="group" aria-label={`${label} content`}>
        {language === "text" ? <pre>{expanded ? text : preview}</pre> : <CodeBlock code={expanded ? text : preview} language={language} showLineNumbers={language === "typescript"} />}
      </div>
      {long && <button type="button" className="text-button" aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
        {expanded ? `Show less ${label.toLowerCase()}` : `Show full ${label.toLowerCase()} (${text.length.toLocaleString()} characters)`}
      </button>}
    </section>
  );
}

/** Rows shown before "Show all", at most this many of them failures. */
const CALL_ROWS = 12;
const FAILED_ROWS = 3;
/** The audit's marker for a call still running when its script ended. */
const UNSETTLED = "[uncertain:";

function isStructuredCallOutput(raw: string): boolean {
  try {
    const v: unknown = JSON.parse(raw);
    return typeof v === "object" && v !== null && !(record(v) && typeof v.text === "string");
  } catch {
    return false;
  }
}

function CallRow({ call }: { call: Trace }) {
  const failed = call.result.is_error;
  const unsettled = failed && call.result.text.startsWith(UNSETTLED);
  const result = readableCallResult(call.result.text);
  const structured = isStructuredCallOutput(call.result.text);
  const status = unsettled ? "Did not finish" : failed ? "Failed" : "Completed";
  const message = unsettled ? "Did not finish before the script ended." : failed ? result.split("\n").find(line => line.trim()) ?? "" : "";
  return <li className={`script-call${failed ? " script-call-failed" : ""}`}>
    <details>
      <summary>
        {unsettled ? <SquareIcon className="script-call-icon" aria-hidden /> : failed ? <XIcon className="script-call-icon" aria-hidden /> : <CheckIcon className="script-call-icon" aria-hidden />}
        <span className="script-call-name">{call.name}</span>
        <span className="script-call-args">{toolSummary(call.name, call.arguments)}</span>
        {call.computer && <span className="script-call-computer">Computer: {call.computer}</span>}
        {call.elapsed_ms != null && <span className="script-call-time">{formatDuration(call.elapsed_ms)}</span>}
        <span className="sr-only">{status}</span>
      </summary>
      <div className="script-call-detail">
        <ScriptSection title="Arguments" label={`${call.name} arguments`} text={prettyJson(call.arguments)} language="json" />
        {!unsettled && <ScriptSection title={failed ? "Error" : "Result"} label={`${call.name} ${failed ? "error" : "result"}`} text={result} language={structured && !failed ? "json" : "text"} error={failed} />}
      </div>
    </details>
    {message && <p className="script-call-message">{message}</p>}
  </li>;
}

/** A call paged from the call log, as a row like the itemized ones. */
export const loggedCallRow = (call: LoggedCall) => <CallRow key={`log-${call.ordinal}`} call={{ id: String(call.ordinal), name: call.name, arguments: call.arguments, computer: call.computer, elapsed_ms: call.elapsed_ms, result: { text: call.result, is_error: call.is_error } }} />;

/**
 * The calls a script made, in order: failures kept in view, the rest a click
 * away, and those past the itemized ones paged from the call log.
 */
function ScriptCalls({ trace, omitted, callId, loadRest = false }: { trace: Trace[]; omitted: { calls: number; failed: number }; callId?: string; loadRest?: boolean }) {
  const [all, setAll] = useState(false);
  const total = trace.length + omitted.calls;
  if (total === 0) return null;
  const failed = trace.filter(call => call.result.is_error).length + omitted.failed;
  const shown = all ? trace.map((_, index) => index) : sampleCalls(trace.map(call => call.result.is_error), CALL_ROWS, FAILED_ROWS);
  const rows: ReactNode[] = [];
  let next = 0;
  const gap = (count: number, key: string) => <li key={key} className="script-call-gap">{count.toLocaleString()} more call{count === 1 ? "" : "s"}</li>;
  for (const index of shown) {
    if (index > next) rows.push(gap(index - next, `gap-${index}`));
    rows.push(<CallRow key={`${trace[index].id}-${index}`} call={trace[index]} />);
    next = index + 1;
  }
  if (trace.length > next) rows.push(gap(trace.length - next, "gap-end"));
  if (omitted.calls > 0) rows.push(<MoreCalls key="more" callId={callId} offset={trace.length} total={total} renderCall={loggedCallRow} autoLoad={loadRest} />);
  return <section className="script-calls" role="group" aria-label="Tool calls">
    <div className="tool-result-heading">
      <span>Tool calls</span>
      <span className="script-calls-count">{total.toLocaleString()}{failed > 0 && <span className="script-calls-failed"> · {failed.toLocaleString()} failed</span>}</span>
    </div>
    <ol className="script-call-list">{rows}</ol>
    {shown.length < trace.length && <button type="button" className="text-button" onClick={() => setAll(true)}>{omitted.calls ? `Show the first ${trace.length.toLocaleString()} calls` : `Show all ${trace.length.toLocaleString()} calls`}</button>}
  </section>;
}

/** A script as it happened: its source, the calls it made, its logs, then its outcome. */
export function ScriptTool({
  source,
  texts,
  output,
  isError,
  presentation,
  showSource = true,
  showFiles = true,
  callId,
  loadRest,
}: {
  source: string;
  /** The call's text blocks, `T.name` in the script. */
  texts?: Record<string, string>;
  output?: string;
  isError?: boolean;
  elapsed?: number;
  presentation?: CodeExecution;
  showSource?: boolean;
  showFiles?: boolean;
  /** The script's own call id, for paging its calls past the itemized ones. */
  callId?: string;
  /** Page them in at once. */
  loadRest?: boolean;
}) {
  const result: ScriptResult | null = presentation ? {
    result: { value: presentation.value, logs: presentation.logs },
    error: presentation.error ?? null,
    trace: presentation.calls.map((call, index) => ({ id: String(index), name: call.name, arguments: call.arguments, computer: call.computer, elapsed_ms: call.elapsed_ms, result: { text: call.result, is_error: call.is_error } })),
  } : output === undefined ? null : parseScriptResult(output);
  const taskId = !presentation && !isError ? pendingTask(output) : undefined;
  const value = result?.result?.value;
  return <div className="script-tool">
    {showSource && <ScriptSection title={presentation && !["typescript", "ts"].includes(presentation.language) ? `${presentation.language} source` : "TypeScript source"} text={presentation?.source ?? source} language={!presentation || ["typescript", "ts"].includes(presentation.language) ? "typescript" : "text"} />}
    {showSource && texts && Object.entries(texts).map(([name, text]) => <ScriptSection key={name} title={`T.${name}`} label={`Text block ${name}`} text={text} />)}
    {result ? <>
      <ScriptCalls trace={result.trace} omitted={presentation?.omitted ?? { calls: 0, failed: 0 }} callId={callId} loadRest={loadRest} />
      {showFiles && presentation?.files?.map((diff, index) => <FileDiffView key={`${diff.path}-${index}`} diff={diff} defaultOpen={index < 6} />)}
      {!!result.result?.logs.length && <ScriptSection title="Logs" label="Console logs" text={result.result.logs.join("\n")} />}
      {value != null && <ScriptSection title="Return value" text={readable(value)} language={typeof value === "string" ? "text" : "json"} />}
      {result.error !== null && <ScriptSection title="Error" text={result.error} error />}
    </> : output !== undefined && (taskId !== undefined ? <div>
      <p role="status">Running as task {taskId} · collect when ready</p>
      <details className="script-trace"><summary>Task receipt</summary><ScriptSection title="Receipt" text={prettyJson(output)} language="json" /></details>
    </div> : <ScriptSection title={isError ? "Error" : "Result"} text={output} error={isError} />)}
  </div>;
}

const MAX_CALL_TABS = 8;

function shortTarget(name: string, args: string): string {
  const summary = toolSummary(name, args);
  if (!summary) return "";
  if (name === "read" || name === "edit" || name === "write" || name.startsWith("fs.")) {
    const clean = summary.split(/\s+/)[0] ?? summary;
    const parts = clean.split("/").filter(Boolean);
    return parts.length > 2 ? `…/${parts.slice(-2).join("/")}` : clean;
  }
  return summary.length > 28 ? `${summary.slice(0, 27)}…` : summary;
}

function shortCallName(name: string): string {
  const mcpMatch = /^mcp\.([^.]+)\.tools\.(.+)$/.exec(name);
  if (mcpMatch) return `${mcpMatch[1]}/${mcpMatch[2]}`;
  if (name === "child_process.exec" || name === "child_process.spawn") return "exec";
  return name;
}

function bashCommandText(args: string): string | null {
  try {
    const parsed: unknown = JSON.parse(args);
    if (record(parsed) && typeof parsed.command === "string") return parsed.command;
  } catch {
    /* fall through */
  }
  return null;
}

function ScriptSingleCallView({ call, images, firstImage }: { call: CodeExecution["calls"][number]; images: ToolImage[]; firstImage: number }) {
  const unsettled = call.is_error && call.result.startsWith(UNSETTLED);
  const resultText = readableCallResult(call.result);
  const structured = isStructuredCallOutput(call.result);
  const bashCmd = call.name === "bash" || call.name.startsWith("child_process.") ? bashCommandText(call.arguments) : null;
  return (
    <div className="script-call-panel" aria-label={`Step: ${call.name}`}>
      <div className="script-call-panel-meta">
        <span className="script-call-panel-name">{call.name}</span>
        {call.computer && <span className="script-call-computer">Computer: {call.computer}</span>}
        {call.elapsed_ms != null && <span className="script-call-time">{formatDuration(call.elapsed_ms)}</span>}
      </div>
      {bashCmd !== null ? (
        <ScriptSection title="Command" label={`${call.name} command`} text={bashCmd} language="bash" />
      ) : (
        <ScriptSection title="Arguments" label={`${call.name} arguments`} text={prettyJson(call.arguments)} language="json" />
      )}
      {unsettled ? (
        <p className="script-call-message">Did not finish before the script ended.</p>
      ) : (
        <ScriptSection
          title={call.is_error ? "Error" : "Result"}
          label={`${call.name} ${call.is_error ? "error" : "result"}`}
          text={resultText}
          language={structured && !call.is_error ? "json" : "text"}
          error={call.is_error}
        />
      )}
      <ToolImages images={images} first={firstImage} />
    </div>
  );
}

/**
 * Tabbed script workbench:
 * - Tab 0 (`script`): full script level (source, call trace, logs, return value, errors, media).
 *   A call's own images also show in its tab.
 * - Tab 1 (`edits`, when files changed — active by default): all changed-file colored diffs together.
 * - Tabs 2..N: one tab per detected non-edit call (`bash`, `read`, MCP, `agents`, etc.), plus any failed edit.
 * Content swaps directly below the top tab bar so the tab bar itself never moves under the cursor.
 */
export function ScriptWorkbench({
  title,
  detail,
  source,
  texts,
  output,
  isError,
  elapsed,
  startedAt,
  state,
  presentation,
  showSource,
  notes,
  computer,
  media,
  images = [],
  effects,
  cards,
  activity,
  callId,
}: {
  title: string;
  detail?: { text: string; code: boolean };
  source: string;
  texts?: Record<string, string>;
  output?: string;
  isError?: boolean;
  elapsed?: number;
  startedAt?: number;
  state: ToolPart["state"];
  presentation?: CodeExecution;
  showSource: boolean;
  notes?: string[];
  computer?: string;
  media?: ReactNode;
  /** The result's images, in call order; `calls[i].images` says which are whose. */
  images?: ToolImage[];
  /** What the calls produced, for the activity rows' summaries. */
  effects?: ActivityEffects;
  /** The transcript's cards for each effect kind, shown inside their activity rows. */
  cards?: Partial<Record<string, ReactNode>>;
  /** What the calls amounted to (RFC 0036): with groups, rows replace the per-call tabs. */
  activity?: ScriptActivity;
  /** The script's own call id, for paging its calls past the itemized ones. */
  callId?: string;
}) {
  const files = presentation?.files ?? [];
  const calls: CodeExecution["calls"] =
    presentation?.calls ??
    (output !== undefined
      ? parseScriptResult(output)?.trace.map((c) => ({
          name: c.name,
          arguments: c.arguments,
          result: c.result.text,
          is_error: c.result.is_error,
          computer: c.computer,
          elapsed_ms: c.elapsed_ms,
        })) ?? []
      : []);
  const omitted = presentation?.omitted ?? { calls: 0, failed: 0 };
  // Where each call's images start in `images`; the last entry ends them.
  const firstImage = [0];
  for (const call of calls) firstImage.push(firstImage[firstImage.length - 1] + (call.images ?? 0));

  // Non-edit calls (plus any failed edit/write/fs call) get their own detected tab;
  // successful file mutations are grouped together under the dedicated "Edits" tab.
  const detectedCallIndices = calls.flatMap((call, idx) => {
    const isFileMutation =
      call.name === "edit" || call.name === "write" || call.name.startsWith("fs.");
    if (files.length > 0 && isFileMutation && !call.is_error) return [];
    return [idx];
  });
  const sampledLocal = sampleCalls(
    detectedCallIndices.map((idx) => calls[idx].is_error),
    MAX_CALL_TABS,
    FAILED_ROWS,
  );
  const shownCallIndices = sampledLocal.map((pos) => detectedCallIndices[pos]);
  const extraCalls = detectedCallIndices.length - shownCallIndices.length + omitted.calls;

  const totalAdded = files.reduce((sum, d) => sum + d.added, 0);
  const totalRemoved = files.reduce((sum, d) => sum + d.removed, 0);
  const uncaughtError = presentation?.error ?? null;

  // Automatic default tab: "edits" whenever files changed, otherwise collapsed (null).
  const defaultTab = files.length > 0 ? "edits" : null;
  const [selectedTab, setSelectedTab] = useState<string | null | undefined>(undefined);
  // The script tab pages in every call at once when opened to show them all.
  const [loadRest, setLoadRest] = useState(false);
  const rawTab = selectedTab === undefined ? defaultTab : selectedTab;
  const activeTab =
    rawTab === "edits" && files.length === 0
      ? "script"
      : rawTab?.startsWith("call-") && !calls[Number(rawTab.slice(5))]
        ? "script"
        : rawTab;

  const callTab = activeTab?.startsWith("call-") ? Number(activeTab.slice(5)) : undefined;

  const toggleTab = (id: string) => {
    setSelectedTab(activeTab === id ? null : id);
  };

  // With an activity summary (RFC 0036) its rows replace the per-call tabs and
  // the Edits tab: the card reads as what the script did, the source a click away.
  if (activity?.groups.length) {
    const open = activeTab === "script";
    return (
      <div className={`w-full rounded-md border tool-card script-workbench has-activity${open ? " is-open" : ""}`} data-status={state}>
        <div className="script-tabbar">
          <ToolStatus state={state} />
          <div className="script-tablist" role="tablist" aria-label={`${title} views`}>
            <button type="button" role="tab" aria-selected={open} data-state={open ? "active" : "inactive"} className="script-tab" onClick={() => toggleTab("script")}>
              <TerminalSquareIcon className="script-tab-icon" aria-hidden />
              <span className="tool-heading-name">{title}</span>
            </button>
          </div>
          <button type="button" className="script-tabbar-meta" aria-label={open ? `Hide ${title} source` : `Show ${title} source`} onClick={() => toggleTab("script")}>
            {detail && <span className={`tool-heading-detail${detail.code ? " tool-heading-code" : ""}`} title={detail.text}>{detail.text}</span>}
            {elapsed != null ? <span className="tool-heading-elapsed">{formatDuration(elapsed)}</span>
              : state === "input-available" && startedAt !== undefined ? <RunningToolTime startedAt={startedAt} /> : null}
            <ChevronDownIcon className={`tool-heading-chevron${open ? " is-open" : ""}`} aria-hidden />
          </button>
        </div>
        {open && (
          <div className="script-tab-panel" role="tabpanel">
            {notes?.map((note, index) => <div className="tool-result-heading" key={index}>{note}</div>)}
            {computer && <div className="tool-result-heading">Computer: {computer}</div>}
            <ScriptTool source={source} texts={texts} output={output} isError={isError} elapsed={elapsed} presentation={presentation} showSource={showSource} showFiles={false} callId={callId} loadRest={loadRest} />
            {media}
          </div>
        )}
        {!open && uncaughtError && (
          <div className="script-error-callout" role="alert">
            <span>{uncaughtError.trimStart().split(/[\r\n]/, 1)[0].trimEnd() || "Script failed"}</span>
            <button type="button" className="text-button" onClick={() => setSelectedTab("script")}>Show error</button>
          </div>
        )}
        <ActivityRows
          activity={activity}
          presentation={{ calls, files, omitted }}
          callId={callId}
          renderLogged={loggedCallRow}
          onShowAll={() => { setLoadRest(true); setSelectedTab("script"); }}
          effects={effects}
          cards={cards}
          renderCall={(index) => {
            const call = calls[index];
            return call ? <CallRow key={index} call={{ id: String(index), name: call.name, arguments: call.arguments, computer: call.computer, elapsed_ms: call.elapsed_ms, result: { text: call.result, is_error: call.is_error } }} /> : null;
          }}
        />
      </div>
    );
  }

  return (
    <div className={`w-full rounded-md border tool-card script-workbench${activeTab ? " is-open" : ""}`} data-status={state}>
      <div className="script-tabbar">
        <ToolStatus state={state} />
        <div className="script-tablist" role="tablist" aria-label={`${title} views`}>
          <button
            type="button"
            role="tab"
            aria-selected={activeTab === "script"}
            data-state={activeTab === "script" ? "active" : "inactive"}
            className="script-tab"
            onClick={() => toggleTab("script")}
          >
            <TerminalSquareIcon className="script-tab-icon" aria-hidden />
            <span className="tool-heading-name">{title}</span>
          </button>

          {files.length > 0 && (
            <button
              type="button"
              role="tab"
              aria-selected={activeTab === "edits"}
              data-state={activeTab === "edits" ? "active" : "inactive"}
              className="script-tab script-tab-edits"
              onClick={() => toggleTab("edits")}
            >
              <FilePenLineIcon className="script-tab-icon" aria-hidden />
              <span className="script-tab-label">Edits</span>
              {files.length > 1 ? (
                <span className="script-tab-count">{files.length}</span>
              ) : files[0]?.path ? (
                <span className="script-tab-target">{shortTarget("edit", JSON.stringify({ path: files[0].path }))}</span>
              ) : null}
              <span className="diff-stat-add">+{totalAdded}</span>
              <span className="diff-stat-del">−{totalRemoved}</span>
            </button>
          )}

          {shownCallIndices.map((callIdx) => {
            const call = calls[callIdx];
            const tabId = `call-${callIdx}`;
            const unsettled = call.is_error && call.result.startsWith(UNSETTLED);
            const isBash = call.name === "bash" || call.name.startsWith("child_process.");
            const target = shortTarget(call.name, call.arguments);
            const fullSummary = toolSummary(call.name, call.arguments);
            return (
              <button
                key={tabId}
                type="button"
                role="tab"
                aria-selected={activeTab === tabId}
                data-state={activeTab === tabId ? "active" : "inactive"}
                className={`script-tab${call.is_error ? " is-failed" : ""}`}
                title={`${call.name}${fullSummary ? ` ${fullSummary}` : ""}`}
                onClick={() => toggleTab(tabId)}
              >
                {unsettled ? (
                  <SquareIcon className="script-tab-icon" aria-hidden />
                ) : call.is_error ? (
                  <XIcon className="script-tab-icon" aria-hidden />
                ) : isBash ? (
                  <TerminalIcon className="script-tab-icon" aria-hidden />
                ) : (
                  <CheckIcon className="script-tab-icon" aria-hidden />
                )}
                <span className="script-tab-label">{shortCallName(call.name)}</span>
                {target && <span className="script-tab-target">{target}</span>}
              </button>
            );
          })}

          {extraCalls > 0 && (
            <button
              type="button"
              className="script-tab script-tab-more"
              title="Inspect all calls in script view"
              onClick={() => setSelectedTab("script")}
            >
              +{extraCalls.toLocaleString()} more
            </button>
          )}
        </div>

        <button
          type="button"
          className="script-tabbar-meta"
          aria-label={activeTab ? `Collapse ${title}` : `Expand ${title}`}
          onClick={() => setSelectedTab(activeTab ? null : defaultTab ?? "script")}
        >
          {detail && (
            <span
              className={`tool-heading-detail${detail.code ? " tool-heading-code" : ""}`}
              title={detail.text}
            >
              {detail.text}
            </span>
          )}
          {elapsed != null ? (
            <span className="tool-heading-elapsed">{formatDuration(elapsed)}</span>
          ) : state === "input-available" && startedAt !== undefined ? (
            <RunningToolTime startedAt={startedAt} />
          ) : null}
          <ChevronDownIcon
            className={`tool-heading-chevron${activeTab ? " is-open" : ""}`}
            aria-hidden
          />
        </button>
      </div>

      {activeTab === null && uncaughtError && (
        <div className="script-error-callout" role="alert">
          <span>{uncaughtError.trimStart().split(/[\r\n]/, 1)[0].trimEnd() || "Script failed"}</span>
          <button type="button" className="text-button" onClick={() => setSelectedTab("script")}>
            Show error
          </button>
        </div>
      )}

      {activeTab !== null && (
        <div
          className={`script-tab-panel${activeTab === "edits" ? " is-edits" : ""}`}
          role="tabpanel"
        >
          {activeTab === "script" && (
            <>
              {notes?.map((note, index) => (
                <div className="tool-result-heading" key={index}>
                  {note}
                </div>
              ))}
              {computer && <div className="tool-result-heading">Computer: {computer}</div>}
              <ScriptTool
                source={source}
                texts={texts}
                output={output}
                isError={isError}
                elapsed={elapsed}
                presentation={presentation}
                showSource={showSource}
                showFiles={false}
                callId={callId}
              />
              {media}
            </>
          )}

          {activeTab === "edits" && (
            <div className="script-edits-list" aria-label="Edited files">
              {files.map((diff, index) => (
                <FileDiffView
                  key={`${diff.path ?? "file"}-${index}`}
                  diff={diff}
                  defaultOpen={index < 8}
                />
              ))}
            </div>
          )}

          {callTab !== undefined && calls[callTab] && (
            <ScriptSingleCallView
              call={calls[callTab]}
              images={images.slice(firstImage[callTab], firstImage[callTab + 1])}
              firstImage={firstImage[callTab]}
            />
          )}
        </div>
      )}
    </div>
  );
}
