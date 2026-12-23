import { cloneElement, isValidElement, memo, useEffect, useRef, useState, type ReactNode } from "react";
import { ArrowUpRight, Check, Copy, Download, FileText, Globe, MapPin, MessagesSquare } from "lucide-react";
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
import { Shimmer } from "./ai-elements/shimmer";
import { CommitCard, PushLine } from "./commit-card";
import { MergeCard } from "./merge-card";
import { ScheduleCard } from "./schedule-card";
import { SkillCard } from "./skill-card";
import { MessageCard } from "./message-card";
import { Merge_Outcome } from "@/gen/bruh/web/v1/effects_pb";
import { TestResultsCard } from "./test-results-card";
import { AgentCard } from "./agent-card";
import { Tool, ToolContent } from "./ai-elements/tool";
import { FileDiffView } from "./diff-view";
import { ScriptSection, ScriptWorkbench, parseScriptResult, prettyJson } from "./script-tool";
import { ToolImages } from "./tool-images";
import { WidgetView } from "./widget-block";
import { widgetResult, type WidgetSpec } from "@/lib/widget";
import { ToolHeading } from "./tool-heading";
import { copyText } from "@/lib/clipboard";
import { formatDuration, toolSummary } from "@/lib/tool-summary";
import { agentSpawns, sentAnchor, spawnAnchor, type Attachment, type Block, type BrowserActivity } from "@/lib/chat";
import { OutputKind } from "@/gen/bruh/web/v1/web_pb";

function CopyButton({ text }: { text: string }) {
  const [state, setState] = useState<"idle" | "copied" | "failed">("idle");
  const timer = useRef(0);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  const name =
    state === "copied" ? "Copied" : state === "failed" ? "Copy failed — select the text to copy it" : "Copy message";
  return (
    <button
      type="button"
      className="icon-button copy-button"
      data-state={state}
      aria-label={name}
      title={name}
      onClick={() => {
        void copyText(text).then((copied) => {
          setState(copied ? "copied" : "failed");
          window.clearTimeout(timer.current);
          timer.current = window.setTimeout(() => setState("idle"), copied ? 1800 : 3500);
        });
      }}
    >
      {state === "copied" ? <Check size={16} aria-hidden /> : <Copy size={16} aria-hidden />}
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
          <span aria-hidden="true">
            <ArrowUpRight size={16} />
          </span>
        </button>
      ) : (
        <span className="attachment-icon" aria-hidden="true">
          <FileText size={20} />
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
        <Download size={16} aria-hidden="true" />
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
  /**
   * Wide code scrolls sideways in a box with nothing focusable in it, which the
   * keyboard cannot reach. Streamdown marks a block through `pre` and gives the
   * code element's other props (`CodeBlock` takes HTML attributes) to that box,
   * so it is made a labelled, focusable group here.
   */
  pre: ({ children }: { children?: ReactNode }) => {
    if (!isValidElement<Record<string, unknown>>(children)) return children;
    const language = /language-(\S+)/.exec(String(children.props.className ?? ""))?.[1];
    return cloneElement(children, {
      "data-block": "true",
      tabIndex: 0,
      role: "group",
      "aria-label": language ? `${language} code` : "Code",
    });
  },
  /** A task-list checkbox is read-only and has no label of its own. */
  input: ({ checked, type }: { checked?: boolean; type?: string }) =>
    type === "checkbox" ? <input type="checkbox" checked={!!checked} readOnly disabled aria-label="Done" /> : null,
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
/** A script call's text blocks (its `text` argument), named raw strings shown beside the source. */
function scriptTexts(input: unknown): Record<string, string> | undefined {
  if (typeof input !== "object" || input === null || !("text" in input)) return undefined;
  const text = input.text;
  if (typeof text !== "object" || text === null || Array.isArray(text)) return undefined;
  const entries = Object.entries(text).filter((entry): entry is [string, string] => typeof entry[1] === "string");
  return entries.length ? Object.fromEntries(entries) : undefined;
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
  creatorModel = "",
  creatorEffort = "",
  pushed,
  requestTarget,
}: {
  block: Block;
  onPreview: (file: Attachment) => void;
  showIdentity: boolean;
  speaker: Speaker;
  /** An agent's colour, by name. */
  colorOf: (name: string) => string;
  /** The model and effort of the agent this transcript is of: what agents it starts inherit. */
  creatorModel?: string;
  creatorEffort?: string;
  /** Where each of its commits was pushed, one line per commit (`pushedLines`). */
  pushed?: string;
  /** For a reply, where the card of the request it answers is (`requestTargets`). */
  requestTarget?: string;
}) {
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
    const texts = block.name === "script" ? scriptTexts(input) : undefined;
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
    // Commits a command made, or a script's commands: under the call either way.
    // A push it sent, and every commit card a push in the conversation covers.
    const pushedTo = pushed?.split("\n");
    // A merge commit is its merge's card, not a commit card of its own.
    const mergeCommits = new Set(block.merges?.flatMap((merge) => merge.outcome === Merge_Outcome.MERGED && merge.result ? [merge.result] : []));
    const commitIndex = (hash?: string) => (hash ? block.commits?.findIndex((commit) => commit.hash === hash) ?? -1 : -1);
    const commits = ((block.commits && block.commits.length > 0) || (block.pushes && block.pushes.length > 0) || (block.merges && block.merges.length > 0)) && (
      <div className="tool-commits">
        {block.commits?.map((commit, i) => mergeCommits.has(commit.hash) ? null : <CommitCard key={commit.hash} commit={commit} pushedTo={pushedTo?.[i] || undefined} />)}
        {block.merges?.map((merge, i) => {
          const at = merge.outcome === Merge_Outcome.MERGED ? commitIndex(merge.result) : -1;
          return <MergeCard key={`${i}/${merge.ours}/${merge.theirs}`} merge={merge} commit={at >= 0 ? block.commits![at] : undefined} pushedTo={at >= 0 ? pushedTo?.[at] || undefined : undefined} />;
        })}
        {block.pushes?.map((push, i) => <PushLine key={`${i}/${push.remote}/${push.branch}/${push.to}`} push={push} />)}
      </div>
    );
    // Agents it started, from what it asked for.
    const spawns = agentSpawns(block);
    const agents = spawns.length > 0 && (
      <div className="tool-agents">
        {spawns.map((spawn, index) => <AgentCard key={`${spawn.name}\u0000${index}`} spawn={spawn} color={colorOf(spawn.name)} creator={{ model: creatorModel, effort: creatorEffort }} anchor={spawn.request ? spawnAnchor(block.key, index) : undefined} />)}
      </div>
    );
    // Schedules it created, changed or deleted; any past the limit, counted.
    const moreSchedules = block.schedulesOmitted ?? 0;
    const schedules = ((block.schedules && block.schedules.length > 0) || moreSchedules > 0) && (
      <div className="tool-schedules">
        {block.schedules?.map((schedule, index) => <ScheduleCard key={`${index}/${schedule.id}`} schedule={schedule} />)}
        {moreSchedules > 0 && (
          <p className="schedule-card-more">{moreSchedules} more schedule change{moreSchedules === 1 ? "" : "s"} not shown</p>
        )}
      </div>
    );
    // Skills it loaded.
    const moreSkills = block.skillsOmitted ?? 0;
    const skills = ((block.skills && block.skills.length > 0) || moreSkills > 0) && (
      <div className="tool-skills">
        {block.skills?.map((skill, index) => <SkillCard key={`${index}/${skill.id}`} skill={skill} />)}
        {moreSkills > 0 && <p className="effect-card-more">{moreSkills} more skill load{moreSkills === 1 ? "" : "s"} not shown</p>}
      </div>
    );
    // Messages it sent.
    const moreMessages = block.messagesOmitted ?? 0;
    const messages = ((block.messages && block.messages.length > 0) || moreMessages > 0) && (
      <div className="tool-messages">
        {block.messages?.map((message, index) => (
          <MessageCard key={index} message={message} color={message.to.case === "agent" ? colorOf(message.to.value) : undefined} anchor={sentAnchor(block.key, index)} />
        ))}
        {moreMessages > 0 && <p className="effect-card-more">{moreMessages} more message{moreMessages === 1 ? "" : "s"} not shown</p>}
      </div>
    );
    // Test runs it reported, the same way.
    const tests = block.tests && block.tests.length > 0 && (
      <div className="tool-tests">
        {block.tests.map((report, index) => <TestResultsCard key={index} report={report} />)}
      </div>
    );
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
      // With an activity summary, each effect's cards open from its row instead
      // of hanging below the card (RFC 0036).
      const activity = !!block.activity?.groups.length;
      const wrap = (className: string, nodes: ReactNode) => <div className={className}>{nodes}</div>;
      const cards = activity ? {
        commit: !!block.commits?.length && wrap("tool-commits", block.commits.map((commit, i) => mergeCommits.has(commit.hash) ? null : <CommitCard key={commit.hash} commit={commit} pushedTo={pushedTo?.[i] || undefined} />)),
        merge: !!block.merges?.length && wrap("tool-commits", block.merges.map((merge, i) => {
          const at = merge.outcome === Merge_Outcome.MERGED ? commitIndex(merge.result) : -1;
          return <MergeCard key={`${i}/${merge.ours}/${merge.theirs}`} merge={merge} commit={at >= 0 ? block.commits![at] : undefined} pushedTo={at >= 0 ? pushedTo?.[at] || undefined : undefined} />;
        })),
        push: !!block.pushes?.length && wrap("tool-commits", block.pushes.map((push, i) => <PushLine key={`${i}/${push.remote}/${push.branch}/${push.to}`} push={push} />)),
        spawn: agents, schedule: schedules, skill: skills, message: messages, test: tests,
      } : undefined;
      return (
        <div className="assistant-tool">
          {showIdentity && identity}
          <ScriptWorkbench
            title={headingTitle}
            detail={headingDetail}
            source={source ?? ""}
            texts={texts}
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
            effects={activity ? { commits: block.commits, pushes: block.pushes, merges: block.merges, tests: block.tests, messages: block.messages, skills: block.skills, schedules: block.schedules, spawns } : undefined}
            cards={cards}
            activity={block.activity}
            callId={block.toolId}
          />
          {widgets.length > 0 && (
            <div className="tool-widgets">
              {widgets.map((widget, index) => (
                <WidgetView key={index} widget={widget} />
              ))}
            </div>
          )}
          {!activity && <>
            {agents}
            {commits}
            {schedules}
            {skills}
            {messages}
            {tests}
          </>}
        </div>
      );
    }

    const callName = block.name ?? "tool";
    const argText = block.args?.trim() ?? "";
    const fields = typeof input === "object" && input !== null && !Array.isArray(input) ? Object.keys(input) : [];
    const command =
      block.name === "bash" && fields.length === 1 && typeof (input as { command?: unknown }).command === "string"
        ? (input as { command: string }).command
        : undefined;
    return (
      <div className="assistant-tool">
        {showIdentity && identity}
        <Tool className="tool-card" data-status={toolState}>
          <ToolHeading
            title={headingTitle}
            detail={headingDetail}
            fileSummary={directDiff ? { added: directDiff.added, removed: directDiff.removed } : undefined}
            elapsed={block.elapsed != null ? formatDuration(block.elapsed) : undefined}
            startedAt={block.startedAt}
            state={toolState}
          />
          <ToolContent>
            {block.metadata?.notes?.map((note, index) => <p className="tool-note" key={index}>{note}</p>)}
            {block.metadata?.computer && <p className="tool-note">Computer: {block.metadata.computer}</p>}
            {block.metadata?.read && <p className="tool-note">{block.metadata.read.path} · line {block.metadata.read.start_line} · bytes {block.metadata.read.start_byte}–{block.metadata.read.end_byte}{block.metadata.read.truncated ? " · truncated" : ""}</p>}
            {command !== undefined ? (
              <ScriptSection title="Command" label={`${callName} command`} text={command} language="bash" />
            ) : (
              argText !== "" && argText !== "{}" && (
                <ScriptSection title="Arguments" label={`${callName} arguments`} text={prettyJson(argText)} language="json" />
              )
            )}
            {block.output === "" && !block.isError ? (
              <p className="tool-empty">No output</p>
            ) : (
              block.output !== undefined && (
                <ScriptSection
                  title={block.isError ? "Error" : "Result"}
                  label={`${callName} ${block.isError ? "error" : "result"}`}
                  text={block.output}
                  error={block.isError}
                />
              )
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
        {agents}
        {commits}
        {schedules}
        {skills}
        {messages}
        {tests}
      </div>
    );
  }
  if (block.kind === "reasoning")
    return (
      <div className="assistant-reasoning">
        {showIdentity && identity}
        <Reasoning isStreaming={block.streaming} defaultOpen={false}>
          <ReasoningTrigger getThinkingMessage={(streaming) => thinkingLabel(streaming, block.thinkingMs)} />
          <ReasoningContent tabIndex={0} role="group" aria-label="Reasoning">
            {block.text}
          </ReasoningContent>
        </Reasoning>
      </div>
    );
  if (block.sender)
    return (
      <AgentMessage
        block={block}
        color={colorOf(block.sender.name)}
        onPreview={onPreview}
        requestTarget={requestTarget}
      />
    );
  if (block.origin === "runtime" || block.origin === "compaction")
    return <SystemMessage block={block} />;
  const user = block.kind === "user";
  const bubble = !!block.text && (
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
  );
  const actions = !block.streaming && !!block.text && (
    <div className="message-actions">
      <CopyButton text={block.text} />
    </div>
  );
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
      {user ? (
        bubble && (
          <div className="user-turn">
            {actions}
            {bubble}
          </div>
        )
      ) : (
        <>
          {bubble}
          {actions}
        </>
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
      <ol tabIndex={0} aria-label="Steps">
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

/** "Thinking…" while it streams; then how long, as measured, or just "Thought". */
function thinkingLabel(streaming: boolean, ms: number | undefined) {
  if (streaming) return <Shimmer duration={1}>Thinking...</Shimmer>;
  return <p>{ms === undefined ? "Thought" : `Thought for ${formatDuration(ms)}`}</p>;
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
  // The main agent's turns need no name above them; only other agents do.
  return null;
}

/** A request, note, or reply from another agent: not the human's words. */
function AgentMessage({
  block,
  color,
  onPreview,
  requestTarget,
}: {
  block: Block;
  color: string;
  onPreview: (file: Attachment) => void;
  requestTarget?: string;
}) {
  const sender = block.sender!;
  const remote = sender.remote || !!sender.session;
  return (
    <div
      className="agent-message"
      data-remote={remote || undefined}
      style={remote ? undefined : ({ "--agent-color": color } as React.CSSProperties)}
    >
      <div className="agent-message-heading">
        {remote ? <MessagesSquare size={13} aria-label="Session" /> : <i className="agent-dot" />}
        <strong>{sender.name}</strong>
        {sender.session && <code className="agent-message-session" title={`session ${sender.session}`}>{sender.session.slice(0, 8)}</code>}
        {sender.request && <code className="agent-message-request" title="The sender's request id">{sender.request}</code>}
        <span className={`agent-badge ${sender.kind}`}>
          {sender.kind === "request"
            ? `REQUEST${sender.number !== undefined ? ` #${sender.number}` : ""}`
            : sender.kind === "handoff"
              ? "HANDOFF"
              : sender.kind === "reply"
                ? "REPLY"
                : "NOTE"}
        </span>
        {sender.answers && (requestTarget ? (
          <button
            type="button"
            className="agent-message-answers"
            title="Show the request"
            onClick={() => document.getElementById(requestTarget)?.scrollIntoView({ behavior: "smooth", block: "center" })}
          >
            to #{sender.answers}
          </button>
        ) : (
          // Its card is not on this page (or there is none): said, not linked.
          <span className="agent-message-answers" title="The request is not shown here">to #{sender.answers}</span>
        ))}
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
      <div className="whitespace-pre-wrap" tabIndex={0} role="group" aria-label={compaction ? "Summary" : "Message from bruh"}>
        {block.text}
      </div>
    </details>
  );
}
