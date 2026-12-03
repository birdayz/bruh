import { memo, useState } from "react";
import { Check, Copy, Download, FileText, ArrowUpRight, Globe, MapPin } from "lucide-react";
import {
  Message,
  MessageContent,
  MessageResponse,
} from "./ai-elements/message";
import {
  Reasoning,
  ReasoningContent,
  ReasoningTrigger,
} from "./ai-elements/reasoning";
import { Tool, ToolContent, ToolInput } from "./ai-elements/tool";
import { BrandMark } from "./brand";
import { FileDiffView } from "./diff-view";
import { ScriptWorkbench, parseScriptResult } from "./script-tool";
import { ToolImages } from "./tool-images";
import { WidgetView } from "./widget-block";
import { widgetResult, type WidgetSpec } from "@/lib/widget";
import { ToolHeading } from "./tool-heading";
import { formatDuration, toolSummary } from "@/lib/tool-summary";
import { type Attachment, type Block, type BrowserActivity } from "@/lib/chat";
import { OutputKind } from "@/gen/bruh/web/v1/web_pb";

async function copyText(text: string) {
  if (navigator.clipboard && window.isSecureContext)
    return navigator.clipboard.writeText(text);
  const field = document.createElement("textarea");
  field.value = text;
  field.style.position = "fixed";
  field.style.opacity = "0";
  document.body.append(field);
  field.select();
  const copied = document.execCommand("copy");
  field.remove();
  if (!copied) throw new Error("Clipboard unavailable");
}
function CopyButton({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);
  const [failed, setFailed] = useState(false);
  return (
    <button
      className="icon-button copy-button"
      aria-label={
        copied
          ? "Copied"
          : failed
            ? "Copy failed — select text to copy"
            : "Copy message"
      }
      title={
        copied
          ? "Copied!"
          : failed
            ? "Select the message and copy manually"
            : "Copy message"
      }
      onClick={() => {
        copyText(text)
          .then(() => {
            setCopied(true);
            setTimeout(() => setCopied(false), 1800);
          })
          .catch(() => setFailed(true));
      }}
    >
      {copied ? <Check size={15} /> : <Copy size={15} />}
    </button>
  );
}
export function AttachmentCard({
  file,
  onPreview,
}: {
  file: Attachment;
  onPreview: (file: Attachment) => void;
}) {
  const url = `/api/uploads/${file.id}`;
  const image = file.media_type === "image/jpeg";
  return (
    <div className={`attachment-card ${image ? "image-card" : ""}`}>
      {image ? (
        <button
          type="button"
          className="image-preview"
          onClick={() => onPreview(file)}
          aria-label={`Preview ${file.name}`}
        >
          <img src={url} loading="lazy" alt={file.name} />
          <span>
            <ArrowUpRight size={16} />
          </span>
        </button>
      ) : (
        <span className="attachment-icon">
          <FileText size={22} />
        </span>
      )}
      <div className="attachment-details">
        <strong title={file.name}>{file.name}</strong>
        <span>
          {image
            ? "Image"
            : file.media_type === "application/pdf"
              ? "PDF document"
              : "File"}{" "}
          ·{" "}
          {file.size > 1024 * 1024
            ? `${(file.size / 1024 / 1024).toFixed(1)} MB`
            : `${Math.max(1, Math.round(file.size / 1024))} KB`}
        </span>
      </div>
      <a
        href={url}
        download={file.name}
        className="icon-button"
        aria-label={`Download ${file.name}`}
      >
        <Download size={15} />
      </a>
    </div>
  );
}
const markdownComponents = {
  img: ({ alt }: { alt?: string }) => (
    <span className="remote-image">
      [External image{alt ? `: ${alt}` : ""} — not loaded for privacy]
    </span>
  ),
};
function geolocTitle(raw: string): string {
  try {
    const parsed = JSON.parse(raw) as { lat?: number; lon?: number; tz?: string };
    if (typeof parsed.lat === "number" && typeof parsed.lon === "number") {
      return `Location included: ${parsed.lat}, ${parsed.lon}${parsed.tz ? ` · ${parsed.tz}` : ""}`;
    }
  } catch {
    /* ignore */
  }
  return `Location included: ${raw}`;
}
/** A collapsed card's summary: what a script did, or what any other call was on. */
function toolDetail(block: Block): { text: string; code: boolean } | undefined {
  const calls = block.presentation?.calls;
  if (calls) {
    const total = calls.length + (block.presentation?.omitted?.calls ?? 0);
    const failed = calls.filter(call => call.is_error).length + (block.presentation?.omitted?.failed ?? 0);
    if (total > 0) return { text: `${total.toLocaleString()} tool call${total === 1 ? "" : "s"}${failed ? ` · ${failed.toLocaleString()} failed` : ""}`, code: false };
  }
  const text = toolSummary(block.name ?? "", block.args);
  return text ? { text, code: block.name !== "script" } : undefined;
}
/** Recorded calls are authoritative; a script's return value may repeat or omit them. */
function toolWidgets(block: Block): WidgetSpec[] {
  if (block.name === "widgets") {
    const widget = !block.isError && block.output !== undefined ? widgetResult(block.output) : undefined;
    return widget ? [widget] : [];
  }
  const calls = block.presentation?.calls ?? (block.name === "script" && block.output !== undefined
    ? parseScriptResult(block.output)?.trace.map(call => ({ name: call.name, result: call.result.text, is_error: call.result.is_error }))
    : undefined);
  return calls?.flatMap(call => {
    const widget = call.name === "widgets" && !call.is_error ? widgetResult(call.result) : undefined;
    return widget ? [widget] : [];
  }) ?? [];
}

/** Whose voice the assistant's blocks are in: the root is bruh. */
export type Speaker = { name: string; color: string } | null;
export const TranscriptBlock = memo(function TranscriptBlock({
  block,
  onPreview,
  showIdentity,
  speaker,
  colorOf,
}: {
  block: Block;
  onPreview: (file: Attachment) => void;
  showIdentity: boolean;
  speaker: Speaker;
  /** An agent's colour, by name. */
  colorOf: (name: string) => string;
}) {
  const [expanded, setExpanded] = useState(false);
  const identity = <Identity speaker={speaker} />;
  if (block.kind === "tool") {
    let input: unknown = block.args;
    try {
      input = JSON.parse(block.args ?? "{}");
    } catch {
      /* partial or non-JSON arguments stay text */
    }
    const argPath =
      typeof input === "object" && input !== null && "path" in input && typeof input.path === "string"
        ? input.path
        : undefined;
    const source = typeof input === "object" && input !== null && "source" in input && typeof input.source === "string" ? input.source : undefined;
    const legacyOutput = (block.outputKind == null || block.outputKind === OutputKind.UNSPECIFIED || block.outputKind === OutputKind.TEXT) && !block.metadata?.computer && !block.metadata?.read && !block.metadata?.notes?.length;
    const codeExecution = block.presentation !== undefined || (legacyOutput && block.name === "script" && source !== undefined);
    const directDiff = !codeExecution ? block.diff : undefined;
    const headingTitle = block.name === "tasks" && block.presentation ? "Script report" : block.name ?? "Tool";
    const headingDetail = toolDetail(block);
    const toolState =
      block.output === undefined
        ? "input-available"
        : block.isError
          ? "output-error"
          : "output-available";
    const widgets = toolWidgets(block);
    const sharedMedia = (
      <>
        {block.images && <ToolImages images={block.images} />}
        {!!block.attachments?.length && (
          <div className="message-attachments">
            {block.attachments.map((file) => (
              <AttachmentCard key={file.id} file={file} onPreview={onPreview} />
            ))}
          </div>
        )}
      </>
    );

    if (codeExecution) {
      return (
        <div className="assistant-tool">
          {showIdentity && identity}
          <ScriptWorkbench
            title={headingTitle}
            detail={headingDetail}
            source={source ?? ""}
            output={block.output}
            isError={block.isError}
            elapsed={block.elapsed}
            startedAt={block.startedAt}
            state={toolState}
            presentation={block.presentation}
            showSource={block.name !== "tasks"}
            notes={block.metadata?.notes}
            computer={block.metadata?.computer}
            media={sharedMedia}
            images={block.images}
          />
          {widgets.length > 0 && (
            <div className="tool-widgets">
              {widgets.map((widget, index) => (
                <WidgetView key={index} widget={widget} />
              ))}
            </div>
          )}
        </div>
      );
    }

    return (
      <div className="assistant-tool">
        {showIdentity && identity}
        <Tool className="tool-card">
          <ToolHeading
            title={headingTitle}
            kind={directDiff || block.name === "edit" || block.name === "write" ? "edit" : "tool"}
            detail={headingDetail}
            fileSummary={directDiff ? { added: directDiff.added, removed: directDiff.removed } : undefined}
            elapsed={block.elapsed != null ? formatDuration(block.elapsed) : undefined}
            startedAt={block.startedAt}
            state={toolState}
          />
          <ToolContent>
            {block.metadata?.notes?.map((note, index) => <div className="tool-result-heading" key={index}>{note}</div>)}
            {block.metadata?.computer && <div className="tool-result-heading">Computer: {block.metadata.computer}</div>}
            {block.metadata?.read && <div className="tool-result-heading">{block.metadata.read.path} · line {block.metadata.read.start_line} · bytes {block.metadata.read.start_byte}–{block.metadata.read.end_byte}{block.metadata.read.truncated ? " · truncated" : ""}</div>}
            <ToolInput input={input} />
            {block.output !== undefined && (
              <div className="tool-result">
                <div className="tool-result-heading">
                  <span>{block.isError ? "Error" : "Result"}</span>
                  <CopyButton text={block.output} />
                </div>
                <pre>
                  {expanded ? block.output : block.output.slice(0, 12000)}
                </pre>
                {block.output.length > 12000 && (
                  <button
                    className="text-button"
                    onClick={() => setExpanded(!expanded)}
                  >
                    {expanded
                      ? "Show less"
                      : `Show full result (${block.output.length.toLocaleString()} characters)`}
                  </button>
                )}
              </div>
            )}
            {sharedMedia}
          </ToolContent>
        </Tool>
        {directDiff && (
          <div className="direct-diff-panel">
            <FileDiffView diff={directDiff} fallbackPath={argPath} defaultOpen />
          </div>
        )}
        {widgets.length > 0 && <div className="tool-widgets">
          {widgets.map((widget, index) => <WidgetView key={index} widget={widget} />)}
        </div>}
      </div>
    );
  }
  if (block.kind === "reasoning")
    return (
      <div className="assistant-reasoning">
        {showIdentity && identity}
        <Reasoning isStreaming={block.streaming} defaultOpen={false}>
          <ReasoningTrigger>
            {block.streaming ? "Thinking it through…" : "Thought process"}
          </ReasoningTrigger>
          <ReasoningContent>{block.text}</ReasoningContent>
        </Reasoning>
      </div>
    );
  if (block.sender)
    return (
      <AgentMessage
        block={block}
        color={colorOf(block.sender.name)}
        onPreview={onPreview}
      />
    );
  if (block.origin === "runtime" || block.origin === "compaction")
    return <SystemMessage block={block} />;
  const user = block.kind === "user";
  return (
    <Message
      from={user ? "user" : "assistant"}
      className={user ? "user-message" : "assistant-message"}
    >
      {!user && showIdentity && identity}
      {!!block.attachments?.length && (
        <div className="message-attachments">
          {block.attachments.map((file) => (
            <AttachmentCard key={file.id} file={file} onPreview={onPreview} />
          ))}
        </div>
      )}
      {user && block.browserActivity && (
        <BrowserActivityCard activity={block.browserActivity} />
      )}
      {!!block.text && (
        <MessageContent className={user ? "user-bubble" : "assistant-prose"}>
          {user ? (
            <div className="whitespace-pre-wrap">
              {block.text}
              {block.geoloc && (
                <span
                  className="user-geoloc"
                  title={geolocTitle(block.geoloc)}
                  aria-label={geolocTitle(block.geoloc)}
                >
                  <MapPin size={11} />
                </span>
              )}
            </div>
          ) : (
            <MessageResponse
              isAnimating={!!block.streaming}
              components={markdownComponents}
            >
              {block.text}
            </MessageResponse>
          )}
        </MessageContent>
      )}
      {!block.streaming && block.text && (
        <div className="message-actions">
          <CopyButton text={block.text} />
        </div>
      )}
    </Message>
  );
});

/** What the human did in a browser, handed over with this message. */
function BrowserActivityCard({ activity }: { activity: BrowserActivity }) {
  const more = activity.total - activity.steps.length;
  return (
    <details className="browser-activity">
      <summary>
        <Globe size={13} aria-hidden="true" />
        <span>
          Browser activity · {activity.total.toLocaleString()} step
          {activity.total === 1 ? "" : "s"}
        </span>
        {activity.agent && <em>{activity.agent}</em>}
      </summary>
      <ol>
        {activity.steps.map((step, i) => (
          <li key={i}>{step}</li>
        ))}
      </ol>
      {more > 0 && (
        <p>
          …and {more.toLocaleString()} more step{more === 1 ? "" : "s"}
        </p>
      )}
    </details>
  );
}

function Identity({ speaker }: { speaker: Speaker }) {
  if (speaker)
    return (
      <div
        className="assistant-identity"
        style={{ "--agent-color": speaker.color } as React.CSSProperties}
      >
        <i className="agent-dot" />
        <span>{speaker.name}</span>
      </div>
    );
  return (
    <div className="assistant-identity">
      <BrandMark small />
      <span>bruh</span>
    </div>
  );
}

/** A request, note, or reply from another agent: not the human's words. */
function AgentMessage({
  block,
  color,
  onPreview,
}: {
  block: Block;
  color: string;
  onPreview: (file: Attachment) => void;
}) {
  const sender = block.sender!;
  return (
    <div
      className="agent-message"
      style={{ "--agent-color": color } as React.CSSProperties}
    >
      <div className="agent-message-heading">
        <i className="agent-dot" />
        <strong>{sender.name}</strong>
        <span className={`agent-badge ${sender.kind}`}>
          {sender.kind === "request"
            ? `REQUEST${sender.number !== undefined ? ` #${sender.number}` : ""}`
            : sender.kind === "handoff"
              ? "HANDOFF"
              : sender.kind === "reply"
                ? "REPLY"
                : "NOTE"}
        </span>
        <CopyButton text={block.text} />
      </div>
      {!!block.attachments?.length && (
        <div className="message-attachments">
          {block.attachments.map((file) => (
            <AttachmentCard key={file.id} file={file} onPreview={onPreview} />
          ))}
        </div>
      )}
      <div className="agent-message-body assistant-prose">
        <MessageResponse components={markdownComponents}>
          {block.text}
        </MessageResponse>
      </div>
    </div>
  );
}

/** Words from bruh itself, or a compaction summary: context, not dialogue. */
function SystemMessage({ block }: { block: Block }) {
  const compaction = block.origin === "compaction";
  return (
    <details className="system-message" open={!compaction && block.text.length < 400}>
      <summary>
        {compaction ? "Earlier conversation, summarized" : "From bruh"}
      </summary>
      <div className="whitespace-pre-wrap">{block.text}</div>
    </details>
  );
}
