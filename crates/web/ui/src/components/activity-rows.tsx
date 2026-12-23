import { useState, type ReactNode } from "react";
import { CheckIcon, ChevronRightIcon, SquareIcon, XIcon } from "lucide-react";
import type { Commit, MessageSent, Push, Merge, Schedule, SkillLoad, TestReport } from "@/gen/bruh/web/v1/effects_pb";
import type { ActivityGroup, AgentSpawn, CodeExecution, ExploreAction } from "@/lib/chat";
import { FileDiffView } from "./diff-view";
import { RUNNERS } from "./test-results-card";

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

const VERBS: Record<string, string> = {
  explore: "Explored", edit: "Edited", test: "Tested", commit: "Committed", push: "Pushed", merge: "Merged",
  message: "Messaged", spawn: "Spawned", skill: "Loaded", schedule: "Scheduled", browser: "Browsed",
  command: "Ran", tool: "Called",
};

const plural = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`;
const clip = (text: string, chars: number) => {
  const flat = text.replace(/\s*\n\s*/g, " ");
  return [...flat].length <= chars ? flat : [...flat].slice(0, chars - 1).join("") + "…";
};
const basename = (path: string) => path.replace(/\/+$/, "").split("/").pop() || path;
const host = (url: string) => { try { return new URL(url).host; } catch { return url; } };

/** A row's summary: plain text with the parts that are code or counts marked. */
type Part = string | { code: string } | { add: number; del: number };

function exploreSummary(actions: ExploreAction[]): Part[] {
  const files = new Set(actions.flatMap((a) => (a.kind === "read" || a.kind === "count" ? [a.path] : [])));
  const searches = actions.filter((a) => a.kind === "search").length;
  const lists = actions.filter((a) => a.kind === "list").length;
  if (files.size === 1 && !searches && !lists) {
    const only = actions.find((a) => a.kind === "read" || a.kind === "count") as { path: string; lines?: string };
    return [{ code: only.path + (actions.length === 1 && only.lines ? `:${only.lines}` : "") }];
  }
  if (!files.size && searches === 1 && !lists) {
    const s = actions.find((a) => a.kind === "search") as Extract<ExploreAction, { kind: "search" }>;
    return [{ code: s.pattern }, s.paths?.length ? ` in ${s.paths.join(", ")}` : ""];
  }
  return [[files.size && plural(files.size, "file"), searches && plural(searches, "search", "searches"), lists && plural(lists, "listing")].filter(Boolean).join(", ")];
}

function summary(group: ActivityGroup, presentation: CodeExecution, fx: ActivityEffects): Part[] {
  const calls = presentation.calls;
  switch (group.kind) {
    case "explore":
      return exploreSummary(group.explore ?? []);
    case "edit": {
      const files = presentation.files ?? [];
      const add = files.reduce((n, f) => n + f.added, 0);
      const del = files.reduce((n, f) => n + f.removed, 0);
      return files.length === 1 && files[0].path ? [{ code: files[0].path }, { add, del }] : [plural(files.length || group.calls.length, "file"), { add, del }];
    }
    case "command": {
      const commands = group.commands ?? [];
      if (commands.length === 1) {
        const exit = commands[0].exit;
        return [{ code: clip(commands[0].command, 90) }, exit ? ` · exit ${exit}` : ""];
      }
      return [plural(commands.length || group.calls.length, "command")];
    }
    case "test": {
      const reports = fx.tests ?? [];
      if (!reports.length) return [plural(group.calls.length, "run")];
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
      return [to.length ? to.join(", ") : plural(group.calls.length, "message")];
    }
    case "spawn": {
      const names = (fx.spawns ?? []).map((s) => s.name);
      return [names.length ? names.join(", ") : plural(group.calls.length, "agent")];
    }
    case "skill":
      return [(fx.skills ?? []).map((s) => s.name).join(", ") || plural(group.calls.length, "skill")];
    case "schedule":
      return [plural((fx.schedules ?? []).length || group.calls.length, "change")];
    case "browser": {
      const pages = group.pages ?? [];
      const hosts = [...new Set(pages.map((p) => host(p.url)))];
      return pages.length
        ? [plural(pages.length, "page"), hosts.length ? " · " : "", hosts.slice(0, 3).join(", ") + (hosts.length > 3 ? ", …" : "")]
        : [plural(group.calls.length, "action")];
    }
    case "tool":
      return [{ code: group.name ?? calls[group.calls[0]]?.name ?? "tool" }, group.calls.length > 1 ? ` ×${group.calls.length}` : ""];
    default:
      return [plural(group.calls.length, "call")];
  }
}

function Parts({ parts }: { parts: Part[] }) {
  return <>{parts.map((part, i) =>
    typeof part === "string" ? <span key={i}>{part}</span>
      : "code" in part ? <code key={i} className="activity-code">{part.code}</code>
        : <span key={i} className="activity-stat"><span className="diff-stat-add">+{part.add}</span> <span className="diff-stat-del">−{part.del}</span></span>)}</>;
}

const EXPLORE_VERBS = { read: "Read", list: "List", search: "Search", count: "Count" } as const;

/** One line per action, the verb said once for a run of the same verb. */
function ExploreDetail({ actions }: { actions: ExploreAction[] }) {
  return <ol className="activity-explore">
    {actions.map((a, i) => (
      <li key={i}>
        <span className="activity-explore-verb">{actions[i - 1]?.kind === a.kind ? "" : EXPLORE_VERBS[a.kind]}</span>
        <span className="activity-explore-what">
          {a.kind === "read" ? <><code>{a.path}</code>{a.lines && <span className="activity-lines">:{a.lines}</span>}</>
            : a.kind === "count" ? <code>{a.path}</code>
              : a.kind === "list" ? <><code>{a.path ?? "."}</code>{a.pattern && <> <span className="activity-pattern">{a.pattern}</span></>}</>
                : <><span className="activity-pattern">{a.pattern}</span>{a.paths?.length ? <> in <code>{a.paths.join(" ")}</code></> : null}{a.glob && <> <span className="activity-dim">({a.glob})</span></>}</>}
        </span>
      </li>
    ))}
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

/**
 * A script's activity (RFC 0036): one row per kind of thing its calls did, in
 * the order each kind first appeared, opening in place to its calls. Effect rows
 * open to the cards the transcript already draws for those effects.
 */
export function ActivityRows({ presentation, effects = {}, cards = {}, renderCall }: {
  presentation: CodeExecution;
  effects?: ActivityEffects;
  /** The transcript's cards for each effect kind (`commit`, `test`, …). */
  cards?: Partial<Record<string, ReactNode>>;
  /** A call as a list item of a `script-call-list`. */
  renderCall: (index: number) => ReactNode;
}) {
  const groups = presentation.activity ?? [];
  const omitted = presentation.omitted ?? { calls: 0, failed: 0 };
  return <ol className="activity-list" aria-label="What the script did">
    {groups.map((group, index) => {
      const calls = group.calls.map((i) => presentation.calls[i]).filter(Boolean);
      const unsettled = calls.some((c) => c.is_error && c.result.startsWith(UNSETTLED));
      const firstFailure = calls.find((c) => c.is_error && !c.result.startsWith(UNSETTLED));
      const lines = firstFailure?.result.split("\n").map((line) => line.trim()).filter((line) => line && !/^\(exit \d+\)$/.test(line)) ?? [];
      const message = lines.find((line) => /\berror\b|\bfail/i.test(line)) ?? lines[0];
      const failed = group.failed > 0;
      const verb = VERBS[group.kind] ?? group.kind;
      // Every row opens to the calls behind it, whatever it shows of them first:
      // a summary never stands between the reader and what happened.
      const callList = <ol className="script-call-list">{group.calls.map(renderCall)}</ol>;
      const own =
        group.kind === "explore" ? <ExploreDetail actions={group.explore ?? []} />
          : group.kind === "edit" ? <div className="activity-diffs">{(presentation.files ?? []).map((diff, i) => <FileDiffView key={`${diff.path}-${i}`} diff={diff} defaultOpen={i < 6} />)}</div>
            : cards[group.kind] || null;
      const detail = own ? <>
        {own}
        <details className="activity-calls">
          <summary>{plural(group.calls.length, "call")}{failed ? ` · ${group.failed} failed` : ""}</summary>
          {callList}
        </details>
      </> : callList;
      return <li key={`${group.kind}-${group.name ?? ""}-${index}`} className={`activity-row${failed ? " is-failed" : ""}`} data-kind={group.kind}>
        <details>
          <summary>
            <ChevronRightIcon className="activity-chevron" aria-hidden />
            {unsettled ? <SquareIcon className="activity-icon" aria-hidden /> : failed ? <XIcon className="activity-icon" aria-hidden /> : <CheckIcon className="activity-icon" aria-hidden />}
            <span className="activity-verb">{verb}</span>
            <span className="activity-summary"><Parts parts={summary(group, presentation, effects)} /></span>
            {failed && <span className="activity-failed">{group.calls.length > 1 ? `${group.failed} failed` : "failed"}</span>}
          </summary>
          <div className="activity-detail">{detail}</div>
        </details>
        {failed && message && <p className="activity-message">{clip(message, 200)}</p>}
        {group.kind === "edit" && (presentation.files?.length ?? 0) > 1 && <EditedFiles files={presentation.files!} />}
      </li>;
    })}
    {omitted.calls > 0 && <li className="activity-more">{plural(omitted.calls, "more call")}{omitted.failed ? ` · ${omitted.failed} failed` : ""} · counted, not recorded</li>}
  </ol>;
}
