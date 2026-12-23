import { useState, type ReactNode } from "react";
import { CheckIcon, ChevronRightIcon, SquareIcon, XIcon } from "lucide-react";
import {
  ActivityGroup_Kind as Kind,
  type ActivityCommand, type ActivityGroup, type Commit, type ExploreAction, type MessageSent, type Push, type Merge, type Schedule,
  type ScriptActivity, type SkillLoad, type TestReport,
} from "@/gen/bruh/web/v1/effects_pb";
import type { AgentSpawn, CodeExecution } from "@/lib/chat";
import type { LoggedCall } from "@/lib/execution-calls";
import { FileDiffView } from "./diff-view";
import { MoreCalls } from "./more-calls";
import { RUNNERS } from "./test-results-card";
import { toolSummary } from "@/lib/tool-summary";

/** What a script's calls produced, beside its presentation: the effect rows summarize these. */
export type ActivityEffects = {
  commits?: Commit[];
  pushes?: Push[];
  merges?: Merge[];
  tests?: TestReport[];
  messages?: MessageSent[];
  skills?: SkillLoad[];
  schedules?: Schedule[];
  spawns?: AgentSpawn[];
};

/** A group's kind as the rows and the transcript's `cards` name it. */
const KINDS: Partial<Record<Kind, string>> = {
  [Kind.EXPLORE]: "explore", [Kind.EDIT]: "edit", [Kind.COMMAND]: "command", [Kind.TEST]: "test",
  [Kind.COMMIT]: "commit", [Kind.PUSH]: "push", [Kind.MERGE]: "merge", [Kind.MESSAGE]: "message",
  [Kind.SPAWN]: "spawn", [Kind.SKILL]: "skill", [Kind.SCHEDULE]: "schedule", [Kind.BROWSER]: "browser",
  [Kind.TOOL]: "tool",
};
export const kindKey = (kind: Kind) => KINDS[kind] ?? "other";

const VERBS: Record<string, string> = {
  explore: "Explored", edit: "Edited", test: "Tested", commit: "Committed", push: "Pushed", merge: "Merged",
  message: "Messaged", spawn: "Spawned", skill: "Loaded", schedule: "Scheduled", browser: "Browsed",
  command: "Ran", tool: "Called", other: "Made",
};

const plural = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`;
const clip = (text: string, chars: number) => {
  const flat = text.replace(/\s*\n\s*/g, " ");
  return [...flat].length <= chars ? flat : [...flat].slice(0, chars - 1).join("") + "…";
};
const host = (url: string) => { try { return new URL(url).host; } catch { return url; } };

/** A row's summary: plain text with the parts that are code or counts marked. */
type Part = string | { code: string } | { add: number; del: number };

function exploreSummary(actions: ExploreAction[], omitted: number): Part[] {
  const files = new Set(actions.flatMap(({ action: a }) => (a.case === "read" || a.case === "count" ? [a.value.path] : [])));
  const searches = actions.filter((a) => a.action.case === "search").length;
  const lists = actions.filter((a) => a.action.case === "list").length;
  if (!omitted && files.size === 1 && !searches && !lists) {
    const only = actions.find((a) => a.action.case === "read" || a.action.case === "count")!.action;
    const path = only.case === "read" || only.case === "count" ? only.value.path : "";
    const lines = only.case === "read" ? only.value.lines : undefined;
    return [{ code: path + (actions.length === 1 && lines ? `:${lines}` : "") }];
  }
  if (!omitted && !files.size && searches === 1 && !lists) {
    const s = actions.find((a) => a.action.case === "search")!.action.value as { pattern: string; paths: string[] };
    return [{ code: s.pattern }, s.paths.length ? ` in ${s.paths.join(", ")}` : ""];
  }
  return [[
    files.size && plural(files.size, "file"), searches && plural(searches, "search", "searches"), lists && plural(lists, "listing"),
    omitted && `${omitted.toLocaleString()} more`,
  ].filter(Boolean).join(", ")];
}

function summary(group: ActivityGroup, presentation: ActivityPresentation, fx: ActivityEffects): Part[] {
  const calls = presentation.calls;
  switch (kindKey(group.kind)) {
    case "explore":
      return exploreSummary(group.explore, group.exploreOmitted);
    case "edit": {
      const files = presentation.files ?? [];
      const add = files.reduce((n, f) => n + f.added, 0);
      const del = files.reduce((n, f) => n + f.removed, 0);
      return files.length === 1 && files[0].path ? [{ code: files[0].path }, { add, del }] : [plural(files.length || group.calls, "file"), { add, del }];
    }
    case "command": {
      const commands = group.commands;
      if (commands.length === 1 && group.calls <= 1 && !group.commandsOmitted) {
        const exit = commands[0].exit;
        return [{ code: clip(commands[0].command, 90) }, exit ? ` · exit ${exit}` : ""];
      }
      return [plural(group.calls || commands.length + group.commandsOmitted, "command")];
    }
    case "test": {
      const reports = fx.tests ?? [];
      if (!reports.length) return [plural(group.calls, "run")];
      const passed = reports.reduce((n, r) => n + r.passed, 0);
      const failed = reports.reduce((n, r) => n + r.failed, 0);
      const runners = [...new Set(reports.map((r) => RUNNERS[r.runner] ?? "tests"))].join(", ");
      return [{ code: runners }, ` · ${passed.toLocaleString()} passed${failed ? `, ${failed.toLocaleString()} failed` : ""}`];
    }
    case "commit": {
      const commits = (fx.commits ?? []).filter((c) => !fx.merges?.some((m) => m.result === c.hash));
      if (commits.length === 1) return [{ code: commits[0].hash.slice(0, 7) }, ` ${clip(commits[0].subject, 72)}`];
      const branches = [...new Set(commits.map((c) => c.branch))];
      return [plural(commits.length, "commit"), branches.length === 1 ? ` on ${branches[0]}` : ""];
    }
    case "push": {
      const pushes = fx.pushes ?? [];
      const n = pushes.reduce((sum, p) => sum + p.commits.length + p.commitsOmitted, 0);
      return [plural(n, "commit"), " to ", { code: pushes.map((p) => `${p.remote}/${p.branch}`).join(", ") }];
    }
    case "merge":
      return (fx.merges ?? []).length === 1
        ? [{ code: fx.merges![0].from }, " into ", { code: fx.merges![0].target }]
        : [plural((fx.merges ?? []).length, "merge")];
    case "message": {
      const to = [...new Set((fx.messages ?? []).map((m) => (m.to.case === "agent" ? m.to.value : m.to.case === "session" ? m.to.value.title || "a session" : "?")))];
      return [to.length ? to.join(", ") : plural(group.calls, "message")];
    }
    case "spawn": {
      const names = (fx.spawns ?? []).map((s) => s.name);
      return [names.length ? names.join(", ") : plural(group.calls, "agent")];
    }
    case "skill":
      return [(fx.skills ?? []).map((s) => s.name).join(", ") || plural(group.calls, "skill")];
    case "schedule":
      return [plural((fx.schedules ?? []).length || group.calls, "change")];
    case "browser": {
      const pages = group.pages;
      const n = pages.length + group.pagesOmitted;
      const hosts = [...new Set(pages.map(host))];
      return n
        ? [plural(n, "page"), hosts.length ? " · " : "", hosts.slice(0, 3).join(", ") + (hosts.length > 3 || group.pagesOmitted ? ", …" : "")]
        : [plural(group.calls, "action")];
    }
    case "tool":
      return [{ code: group.name || calls[group.itemized[0]]?.name || "tool" }, group.calls > 1 ? ` ×${group.calls.toLocaleString()}` : ""];
    default:
      return [plural(group.calls, "call")];
  }
}

function Parts({ parts }: { parts: Part[] }) {
  return <>{parts.map((part, i) =>
    typeof part === "string" ? <span key={i}>{part}</span>
      : "code" in part ? <code key={i} className="activity-code">{part.code}</code>
        : <span key={i} className="activity-stat"><span className="diff-stat-add">+{part.add}</span> <span className="diff-stat-del">−{part.del}</span></span>)}</>;
}

const EXPLORE_VERBS = { read: "Read", list: "List", search: "Search", count: "Count" } as const;

/** The last line of a bounded list: how many more there were, not shown. */
const Omitted = ({ count, what }: { count: number; what: string }) => count > 0
  ? <li className="activity-omitted"><span className="activity-explore-verb" /><span className="activity-explore-what">{plural(count, `more ${what}`)}</span></li>
  : null;

/** One line per action, the verb said once for a run of the same verb. */
function ExploreDetail({ actions, omitted }: { actions: ExploreAction[]; omitted: number }) {
  return <ol className="activity-explore">
    {actions.map(({ action: a }, i) => a.case && (
      <li key={i}>
        <span className="activity-explore-verb">{actions[i - 1]?.action.case === a.case ? "" : EXPLORE_VERBS[a.case]}</span>
        <span className="activity-explore-what">
          {a.case === "read" ? <><code>{a.value.path}</code>{a.value.lines && <span className="activity-lines">:{a.value.lines}</span>}</>
            : a.case === "count" ? <code>{a.value.path}</code>
              : a.case === "list" ? <><code>{a.value.path ?? "."}</code>{a.value.pattern && <> <span className="activity-pattern">{a.value.pattern}</span></>}</>
                : <><span className="activity-pattern">{a.value.pattern}</span>{a.value.paths.length ? <> in <code>{a.value.paths.join(" ")}</code></> : null}{a.value.glob && <> <span className="activity-dim">({a.value.glob})</span></>}</>}
        </span>
      </li>
    ))}
    <Omitted count={omitted} what="action" />
  </ol>;
}

/** The commands a group ran, each with how it ended when that was not success. */
function CommandDetail({ commands, omitted }: { commands: ActivityCommand[]; omitted: number }) {
  return <ol className="activity-explore">
    {commands.map((c, i) => <li key={i}>
      <span className="activity-explore-verb">{i === 0 ? "Ran" : ""}</span>
      <span className="activity-explore-what"><code>{c.command}</code>{c.exit ? <span className="activity-exit"> · exit {c.exit}</span> : null}</span>
    </li>)}
    <Omitted count={omitted} what="command" />
  </ol>;
}

/** The pages a browser group navigated to. */
function PagesDetail({ pages, omitted }: { pages: string[]; omitted: number }) {
  return <ol className="activity-explore">
    {pages.map((page, i) => <li key={i}>
      <span className="activity-explore-verb">{i === 0 ? "Opened" : ""}</span>
      <span className="activity-explore-what"><code>{page}</code></span>
    </li>)}
    <Omitted count={omitted} what="page" />
  </ol>;
}

const EDITED_FILES = 4;

/** Which files an edit row changed, visible while it is closed: the first few, the rest counted. */
function EditedFiles({ files }: { files: NonNullable<CodeExecution["files"]> }) {
  const [all, setAll] = useState(false);
  const shown = all ? files : files.slice(0, EDITED_FILES);
  return <ul className="activity-files" aria-label="Edited files">
    {shown.map((file, i) => {
      const path = file.path ?? "file";
      const cut = path.lastIndexOf("/") + 1;
      return <li key={`${path}-${i}`} title={path}>
        <span className="activity-file-path"><span className="activity-file-dir">{path.slice(0, cut)}</span>{path.slice(cut)}</span>
        <span className="activity-stat"><span className="diff-stat-add">+{file.added}</span> <span className="diff-stat-del">−{file.removed}</span></span>
      </li>;
    })}
    {files.length > shown.length && <li className="activity-files-more">
      <button type="button" className="text-button" onClick={() => setAll(true)}>{plural(files.length - shown.length, "more file")}</button>
    </li>}
  </ul>;
}

const UNSETTLED = "[uncertain:";

/** What the rows read from the script's presentation. */
export type ActivityPresentation = Pick<CodeExecution, "calls" | "files" | "omitted">;

/**
 * A script's activity (RFC 0036): one row per kind of thing its calls did, in
 * the order each kind first appeared, opening in place to its calls. Effect rows
 * open to the cards the transcript already draws for those effects. A group's
 * calls past the itemized ones page in from the call log.
 */
export function ActivityRows({ activity, presentation, callId, effects = {}, cards = {}, renderCall, renderLogged, onShowAll }: {
  activity: ScriptActivity;
  presentation: ActivityPresentation;
  /** The script's own call id, for paging its calls. */
  callId?: string;
  effects?: ActivityEffects;
  /** The transcript's cards for each effect kind (`commit`, `test`, …). */
  cards?: Partial<Record<string, ReactNode>>;
  /** An itemized call, by index, as a list item of a `script-call-list`. */
  renderCall: (index: number) => ReactNode;
  /** A call paged from the call log, the same way. */
  renderLogged: (call: LoggedCall) => ReactNode;
  /** Show every call of the script, in order. */
  onShowAll?: () => void;
}) {
  const omitted = presentation.omitted ?? { calls: 0, failed: 0 };
  return <ol className="activity-list" aria-label="What the script did">
    {activity.groups.map((group, index) => {
      const key = kindKey(group.kind);
      const calls = group.itemized.map((i) => presentation.calls[i]).filter(Boolean);
      const unsettled = calls.some((c) => c.is_error && c.result.startsWith(UNSETTLED));
      const firstFailure = calls.find((c) => c.is_error && !c.result.startsWith(UNSETTLED));
      const lines = firstFailure?.result.split("\n").map((line) => line.trim()).filter((line) => line && !/^\(exit \d+\)$/.test(line)) ?? [];
      const message = lines.find((line) => /\berror\b|\bfail/i.test(line)) ?? lines[0];
      const failed = group.failed > 0;
      const verb = VERBS[key];
      // Every row opens to the calls behind it, whatever it shows of them first:
      // a summary never stands between the reader and what happened. Those past
      // the itemized prefix come from the call log on request.
      const callList = <ol className="script-call-list">
        {group.itemized.map(renderCall)}
        {group.calls > group.itemized.length && <MoreCalls
          callId={callId}
          selection={{ kind: group.kind, name: group.kind === Kind.TOOL ? group.name : undefined }}
          offset={group.itemized.length}
          total={group.calls}
          renderCall={renderLogged}
        />}
      </ol>;
      const own =
        key === "explore" ? <ExploreDetail actions={group.explore} omitted={group.exploreOmitted} />
          : key === "edit" ? <div className="activity-diffs">{(presentation.files ?? []).map((diff, i) => <FileDiffView key={`${diff.path}-${i}`} diff={diff} defaultOpen={i < 6} />)}</div>
            : key === "command" && group.commands.length + group.commandsOmitted > 1 ? <CommandDetail commands={group.commands} omitted={group.commandsOmitted} />
              : key === "browser" && group.pages.length ? <PagesDetail pages={group.pages} omitted={group.pagesOmitted} />
                : cards[key] || null;
      const detail = own ? <>
        {own}
        <details className="activity-calls">
          <summary>{plural(group.calls, "call")}{failed ? ` · ${group.failed} failed` : ""}</summary>
          {callList}
        </details>
      </> : callList;
      return <li key={`${key}-${group.name}-${index}`} className={`activity-row${failed ? " is-failed" : ""}`} data-kind={key}>
        <details>
          <summary>
            <ChevronRightIcon className="activity-chevron" aria-hidden />
            {unsettled ? <SquareIcon className="activity-icon" aria-hidden /> : failed ? <XIcon className="activity-icon" aria-hidden /> : <CheckIcon className="activity-icon" aria-hidden />}
            <span className="activity-verb">{verb}</span>
            <span className="activity-summary"><Parts parts={summary(group, presentation, effects)} /></span>
            {failed && <span className="activity-failed">{group.calls > 1 ? `${group.failed} failed` : "failed"}</span>}
          </summary>
          <div className="activity-detail">{detail}</div>
        </details>
        {failed && message && <p className="activity-message">
          {/* Of several calls, which one failed, before what it said. */}
          {group.calls > 1 && firstFailure && <span className="activity-message-call">{clip(toolSummary(firstFailure.name, firstFailure.arguments), 80)}: </span>}
          {clip(message, 200)}
        </p>}
        {key === "edit" && (presentation.files?.length ?? 0) > 1 && <EditedFiles files={presentation.files!} />}
      </li>;
    })}
    {omitted.calls > 0 && <li className="activity-more">
      <button type="button" className="text-button" title="Every call, in order" onClick={onShowAll}>
        {plural(omitted.calls, "more call")}{omitted.failed ? ` · ${omitted.failed} failed` : ""}
      </button>
    </li>}
  </ol>;
}
