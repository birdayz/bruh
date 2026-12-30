import { useEffect, useRef, useState, type ReactNode } from "react";
import {
  CheckIcon,
  ChevronDownIcon,
  SquareIcon,
  TerminalSquareIcon,
  XIcon,
} from "lucide-react";
import { CodeBlock } from "./ai-elements/code-block";
import type { ToolPart } from "./ai-elements/tool";
import { FileDiffView } from "./diff-view";
import { RunningToolTime, ToolStatus } from "./tool-heading";
import { copyText } from "@/lib/clipboard";
import type { CodeExecution, ScriptActivity } from "@/lib/chat";
import { UNSETTLED, type LoggedCall } from "@/lib/execution-calls";
import { MoreCalls } from "./more-calls";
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

function isStructuredCallOutput(raw: string): boolean {
  try {
    const v: unknown = JSON.parse(raw);
    return typeof v === "object" && v !== null && !(record(v) && typeof v.text === "string");
  } catch {
    return false;
  }
}

function CallRow({ call }: { call: Trace }) {
  // Its arguments and result are highlighted once first opened, then kept.
  const [open, setOpen] = useState(false);
  const [built, setBuilt] = useState(false);
  if (open && !built) setBuilt(true);
  const failed = call.result.is_error;
  const unsettled = failed && call.result.text.startsWith(UNSETTLED);
  const result = readableCallResult(call.result.text);
  const structured = isStructuredCallOutput(call.result.text);
  const status = unsettled ? "Did not finish" : failed ? "Failed" : "Completed";
  const message = unsettled ? "Did not finish before the script ended." : failed ? result.split("\n").find(line => line.trim()) ?? "" : "";
  return <li className={`script-call${failed ? " script-call-failed" : ""}`}>
    <details open={open} onToggle={(event) => { if (event.target === event.currentTarget) setOpen(event.currentTarget.open); }}>
      <summary>
        {unsettled ? <SquareIcon className="script-call-icon" aria-hidden /> : failed ? <XIcon className="script-call-icon" aria-hidden /> : <CheckIcon className="script-call-icon" aria-hidden />}
        <span className="script-call-name">{call.name}</span>
        <span className="script-call-args">{toolSummary(call.name, call.arguments)}</span>
        {call.computer && <span className="script-call-computer">Computer: {call.computer}</span>}
        {call.elapsed_ms != null && <span className="script-call-time">{formatDuration(call.elapsed_ms)}</span>}
        <span className="sr-only">{status}</span>
      </summary>
      {(open || built) && <div className="script-call-detail">
        <ScriptSection title="Arguments" label={`${call.name} arguments`} text={prettyJson(call.arguments)} language="json" />
        {!unsettled && <ScriptSection title={failed ? "Error" : "Result"} label={`${call.name} ${failed ? "error" : "result"}`} text={result} language={structured && !failed ? "json" : "text"} error={failed} />}
      </div>}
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
  if (omitted.calls > 0) rows.push(<MoreCalls key="more" callId={callId} offset={trace.length} total={total} expectedTotal={total} renderCall={loggedCallRow} autoLoad={loadRest} />);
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

/**
 * A script as one card (RFC 0036): a heading whose chevron opens the source,
 * the full call list, logs and outcome (the `script` tab), and under it, open
 * or not, one row per kind of thing its calls did. A script that made no calls
 * is the heading alone, its source and return value a click away.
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
  /** What the calls produced, for the activity rows' summaries. */
  effects?: ActivityEffects;
  /** The transcript's cards for each effect kind, shown inside their activity rows. */
  cards?: Partial<Record<string, ReactNode>>;
  /** What the calls amounted to (RFC 0036): one row per group. */
  activity?: ScriptActivity;
  /** The script's own call id, for paging its calls past the itemized ones. */
  callId?: string;
}) {
  const [open, setOpen] = useState(false);
  const calls = presentation?.calls ?? [];
  const uncaughtError = presentation?.error ?? null;
  return (
    <div className={`w-full rounded-md border tool-card script-workbench${open ? " is-open" : ""}`} data-status={state}>
      <div className="script-tabbar">
        <ToolStatus state={state} />
        <div className="script-tablist" role="tablist" aria-label={`${title} views`}>
          <button type="button" role="tab" aria-selected={open} data-state={open ? "active" : "inactive"} className="script-tab" onClick={() => setOpen(!open)}>
            <TerminalSquareIcon className="script-tab-icon" aria-hidden />
            <span className="tool-heading-name">{title}</span>
          </button>
        </div>
        <button type="button" className="script-tabbar-meta" aria-label={open ? `Hide ${title} source` : `Show ${title} source`} onClick={() => setOpen(!open)}>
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
          <ScriptTool source={source} texts={texts} output={output} isError={isError} elapsed={elapsed} presentation={presentation} showSource={showSource} showFiles={!activity?.groups.length} callId={callId} />
          {media}
        </div>
      )}
      {!open && uncaughtError && (
        <div className="script-error-callout" role="alert">
          <span>{uncaughtError.trimStart().split(/[\r\n]/, 1)[0].trimEnd() || "Script failed"}</span>
          <button type="button" className="text-button" onClick={() => setOpen(true)}>Show error</button>
        </div>
      )}
      {!!activity?.groups.length && (
        <ActivityRows
          activity={activity}
          presentation={{ calls, files: presentation?.files ?? [], omitted: presentation?.omitted ?? { calls: 0, failed: 0 } }}
          callId={callId}
          renderLogged={loggedCallRow}
          effects={effects}
          cards={cards}
          renderCall={(index) => {
            const call = calls[index];
            return call ? <CallRow key={index} call={{ id: String(index), name: call.name, arguments: call.arguments, computer: call.computer, elapsed_ms: call.elapsed_ms, result: { text: call.result, is_error: call.is_error } }} /> : null;
          }}
        />
      )}
    </div>
  );
}
