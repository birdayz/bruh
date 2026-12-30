import { useRef, useState, type ReactNode } from "react";
import { CheckIcon, ChevronDownIcon, ChevronRightIcon, SquareIcon, XIcon } from "lucide-react";
import {
  ActivityGroup_Kind as Kind,
  type ActivityCommand, type ActivityGroup, type Commit, type ExploreAction, type MessageSent, type Push, type Merge, type Schedule,
  type ScriptActivity, type SkillLoad, type TestReport,
} from "@/gen/bruh/web/v1/effects_pb";
import type { AgentSpawn, CodeExecution } from "@/lib/chat";
import { UNSETTLED, type LoggedCall } from "@/lib/execution-calls";
import { pushRange } from "./commit-card";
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
type Part = string | { code: string } | { dim: string } | { add: number; del: number };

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
      // A commit pushed to two branches is one commit.
      const n = new Set(pushes.flatMap((p) => p.commits)).size + pushes.reduce((sum, p) => sum + p.commitsOmitted, 0);
      const where = [plural(n, "commit"), " to ", { code: [...new Set(pushes.map((p) => `${p.remote}/${p.branch}`))].join(", ") }];
      // One push is said whole, range and all: its row is its push line.
      return pushes.length === 1 ? [...where, " ", { dim: pushRange(pushes[0]) }] : where;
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

/** How many cards of one-line effects (messages, skills, schedules) a row shows without a click. */
const CARDS_SHOWN = 4;

/**
 * Whether a row shows its cards without a click. A commit, a merge, a push and
 * a test report are what the reader came for; a few messages, skills or
 * schedule changes are a line each. An agent's card carries its whole task, so
 * a spawn row waits for its click, as does a long list of one-liners.
 */
function shownOpen(key: string, fx: ActivityEffects): boolean {
  switch (key) {
    case "commit": case "merge": case "push": case "test": return true;
    case "message": return (fx.messages?.length ?? 0) <= CARDS_SHOWN;
    case "skill": return (fx.skills?.length ?? 0) <= CARDS_SHOWN;
    case "schedule": return (fx.schedules?.length ?? 0) <= CARDS_SHOWN;
    default: return false;
  }
}

/**
 * An effect row's summary while its cards are in view: only what no single
 * card says (a total over several), so the row does not repeat the card under it.
 */
function openSummary(key: string, fx: ActivityEffects): Part[] {
  switch (key) {
    case "commit": {
      const commits = (fx.commits ?? []).filter((c) => !fx.merges?.some((m) => m.result === c.hash));
      const branches = [...new Set(commits.map((c) => c.branch))];
      return commits.length > 1 ? [plural(commits.length, "commit"), branches.length === 1 ? ` on ${branches[0]}` : ""] : [];
    }
    case "test": {
      const reports = fx.tests ?? [];
      if (reports.length < 2) return [];
      const passed = reports.reduce((n, r) => n + r.passed, 0);
      const failed = reports.reduce((n, r) => n + r.failed, 0);
      return [`${plural(reports.length, "run")} · ${passed.toLocaleString()} passed${failed ? `, ${failed.toLocaleString()} failed` : ""}`];
    }
    default:
      return [];
  }
}

function Parts({ parts }: { parts: Part[] }) {
  return <>{parts.map((part, i) =>
    typeof part === "string" ? <span key={i}>{part}</span>
      : "code" in part ? <code key={i} className="activity-code">{part.code}</code>
        : "dim" in part ? <code key={i} className="activity-range">{part.dim}</code>
        : <span key={i} className="activity-stat"><span className="diff-stat-add">+{part.add}</span> <span className="diff-stat-del">−{part.del}</span></span>)}</>;
}

const EXPLORE_VERBS = { read: "Read", list: "List", search: "Search", count: "Count" } as const;

/**
 * The last line of a bounded list: how many more there were. The summary does
 * not carry them, the calls do: it opens the row's calls, paging in the rest.
 */
const Omitted = ({ count, what, verbs = true, onShow }: { count: number; what: string; verbs?: boolean; onShow: () => void }) => count > 0
  ? <li className="activity-omitted">{verbs && <span className="activity-explore-verb" />}<span className="activity-explore-what">
    <button type="button" className="text-button" title="In the calls below" onClick={onShow}>{plural(count, `more ${what}`)}</button>
  </span></li>
  : null;

/** One line per action, the verb said once for a run of the same verb. */
function ExploreDetail({ actions, omitted, onShow }: { actions: ExploreAction[]; omitted: number; onShow: () => void }) {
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
    <Omitted count={omitted} what="action" onShow={onShow} />
  </ol>;
}

/** The commands a group ran, each with how it ended when that was not success. */
function CommandDetail({ commands, omitted, onShow }: { commands: ActivityCommand[]; omitted: number; onShow: () => void }) {
  // No verb column: the row already says `Ran`, and a command wants the width.
  return <ol className="activity-explore activity-commands">
    {commands.map((c, i) => <li key={i}>
      <span className="activity-explore-what"><code>{c.command}</code>{c.exit ? <span className="activity-exit"> · exit {c.exit}</span> : null}</span>
    </li>)}
    <Omitted count={omitted} what="command" verbs={false} onShow={onShow} />
  </ol>;
}

/** The pages a browser group navigated to. */
function PagesDetail({ pages, omitted, onShow }: { pages: string[]; omitted: number; onShow: () => void }) {
  return <ol className="activity-explore">
    {pages.map((page, i) => <li key={i}>
      <span className="activity-explore-verb">{i === 0 ? "Opened" : ""}</span>
      <span className="activity-explore-what"><code>{page}</code></span>
    </li>)}
    <Omitted count={omitted} what="page" onShow={onShow} />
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


/** The line of a failed call's output that says what failed: the first that names an error, else the first. */
function failureLine(result: string): string | undefined {
  const lines = result.split("\n").map((line) => line.trim()).filter((line) => line && !/^\(exit \d+\)$/.test(line));
  return lines.find((line) => /\berror\b|\bfail/i.test(line)) ?? lines[0];
}

/** What the rows read from the script's presentation. */
export type ActivityPresentation = Pick<CodeExecution, "calls" | "files" | "omitted">;

/** One group of a script's calls: what it did on a line, opening to its detail and its calls. */
function ActivityRow({ group, presentation, callId, effects, cards, renderCall, renderLogged }: {
  group: ActivityGroup;
  presentation: ActivityPresentation;
  callId?: string;
  effects: ActivityEffects;
  cards: Partial<Record<string, ReactNode>>;
  renderCall: (index: number) => ReactNode;
  renderLogged: (call: LoggedCall) => ReactNode;
}) {
  const key = kindKey(group.kind);
  const calls = group.itemized.map((i) => presentation.calls[i]).filter(Boolean);
  const unsettled = calls.some((c) => c.is_error && c.result.startsWith(UNSETTLED));
  const firstFailure = calls.find((c) => c.is_error && !c.result.startsWith(UNSETTLED));
  const message = firstFailure && failureLine(firstFailure.result);
  const failed = group.failed > 0;
  // One push is its row's own line; several are their push lines.
  const card = key === "push" && (effects.pushes?.length ?? 0) < 2 ? null : cards[key] || null;
  const [callsOpen, setCallsOpen] = useState(false);
  // Asked for what a bounded list left out: open the calls and page the rest in.
  const [fetchRest, setFetchRest] = useState(false);
  const callsRef = useRef<HTMLDetailsElement>(null);
  const showCalls = () => {
    setCallsOpen(true);
    setFetchRest(true);
    requestAnimationFrame(() => callsRef.current?.scrollIntoView?.({ block: "nearest", behavior: "smooth" }));
  };
  const own =
    key === "explore" ? <ExploreDetail actions={group.explore} omitted={group.exploreOmitted} onShow={showCalls} />
      : key === "edit" ? <div className="activity-diffs">{(presentation.files ?? []).map((diff, i) => <FileDiffView key={`${diff.path}-${i}`} diff={diff} defaultOpen={i < 6} />)}</div>
        : key === "command" && group.commands.length + group.commandsOmitted > 1 ? <CommandDetail commands={group.commands} omitted={group.commandsOmitted} onShow={showCalls} />
          : key === "browser" && group.pages.length ? <PagesDetail pages={group.pages} omitted={group.pagesOmitted} onShow={showCalls} />
            : card;
  // An effect's cards are in view until the reader closes the row; what the
  // reader chose stands, whatever arrives later.
  const [chosen, setChosen] = useState<boolean>();
  const open = chosen ?? (!!card && shownOpen(key, effects));
  // Built on first open and kept: closing again keeps the calls paged in and
  // what the reader opened inside.
  const [built, setBuilt] = useState(false);
  if (open && !built) setBuilt(true);
  const [callsBuilt, setCallsBuilt] = useState(false);
  if (callsOpen && !callsBuilt) setCallsBuilt(true);
  // Every row opens to the calls behind it, whatever it shows of them first:
  // a summary never stands between the reader and what happened. Those past
  // the itemized prefix come from the call log on request.
  const callList = <ol className="script-call-list">
    {group.itemized.map(renderCall)}
    {group.calls > group.itemized.length && <MoreCalls
      callId={callId}
      selection={{ kind: group.kind, name: group.kind === Kind.TOOL ? group.name : undefined }}
      offset={group.itemized.length}
      expectedTotal={presentation.calls.length + (presentation.omitted?.calls ?? 0)}
      total={group.calls}
      renderCall={renderLogged}
      autoLoad={fetchRest}
    />}
  </ol>;
  // What failed stays in view until the calls themselves say it.
  const note = failed && message && !(open && (!own || callsOpen)) && <p className="activity-message">
    {/* Of several calls, which one failed, before what it said. */}
    {group.calls > 1 && firstFailure && <span className="activity-message-call">{clip(toolSummary(firstFailure.name, firstFailure.arguments), 80)}: </span>}
    {clip(message, 200)}
  </p>;
  return <li className={`activity-row${failed ? " is-failed" : ""}`} data-kind={key}>
    <details open={open} onToggle={(event) => { if (event.target === event.currentTarget && event.currentTarget.open !== open) setChosen(event.currentTarget.open); }}>
      <summary>
        {unsettled ? <SquareIcon className="activity-icon" aria-hidden /> : failed ? <XIcon className="activity-icon" aria-hidden /> : <CheckIcon className="activity-icon" aria-hidden />}
        <span className="activity-verb">{VERBS[key]}</span>
        <span className="activity-summary"><Parts parts={open && card ? openSummary(key, effects) : summary(group, presentation, effects)} /></span>
        {failed && <span className="activity-failed">{group.calls > 1 ? `${group.failed} failed` : "failed"}</span>}
        <ChevronDownIcon className="activity-chevron" aria-hidden />
      </summary>
      {/* Built once opened: a row never opened costs its summary line, not its
          calls' highlighted arguments and results or its diffs. */}
      {(open || built) && <div className="activity-detail">
        {open && note}
        {own ? <>
          {own}
          <details ref={callsRef} className="activity-calls" open={callsOpen} onToggle={(event) => { if (event.target === event.currentTarget) setCallsOpen(event.currentTarget.open); }}>
            <summary><ChevronRightIcon className="activity-calls-chevron" aria-hidden />{plural(group.calls, "call")}{failed ? ` · ${group.failed} failed` : ""}</summary>
            {(callsOpen || callsBuilt) && callList}
          </details>
        </> : callList}
      </div>}
    </details>
    {!open && note}
    {key === "edit" && (presentation.files?.length ?? 0) > 1 && <EditedFiles files={presentation.files!} />}
  </li>;
}

/**
 * A script's activity (RFC 0036): one row per kind of thing its calls did, in
 * the order each kind first appeared, opening in place to its calls. Effect rows
 * open to the cards the transcript already draws for those effects. A group's
 * calls past the itemized ones page in from the call log.
 */
export function ActivityRows({ activity, presentation, callId, effects = {}, cards = {}, renderCall, renderLogged }: {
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
}) {
  const omitted = presentation.omitted ?? { calls: 0, failed: 0 };
  const itemized = presentation.calls.length;
  const total = itemized + omitted.calls;
  const [allOpen, setAllOpen] = useState(false);
  return <ol className="activity-list" aria-label="What the script did">
    {activity.groups.map((group, index) => <ActivityRow
      key={`${kindKey(group.kind)}-${group.name}-${index}`}
      group={group} presentation={presentation} callId={callId} effects={effects} cards={cards} renderCall={renderCall} renderLogged={renderLogged}
    />)}
    {/* Every call, in the order it ran, right here: the rows group them by kind. */}
    {omitted.calls > 0 && <li className="activity-more">
      <details className="activity-calls" open={allOpen} onToggle={(event) => { if (event.target === event.currentTarget) setAllOpen(event.currentTarget.open); }}>
        <summary><ChevronRightIcon className="activity-calls-chevron" aria-hidden />All {plural(total, "call")}, in order{omitted.failed ? ` · ${omitted.failed} failed past the first ${itemized}` : ""}</summary>
        {allOpen && <ol className="script-call-list">
          {presentation.calls.map((_, i) => renderCall(i))}
          <MoreCalls callId={callId} offset={itemized} total={total} expectedTotal={total} renderCall={renderLogged} autoLoad />
        </ol>}
      </details>
    </li>}
  </ol>;
}
