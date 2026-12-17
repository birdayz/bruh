import { useState, type ReactNode } from "react";
import { ArrowUp, ChevronDownIcon, CircleCheckIcon, FastForwardIcon, GitMergeIcon, TriangleAlertIcon } from "lucide-react";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import {
  CommitCopyButton,
  CommitFile,
  CommitFileAdditions,
  CommitFileChanges,
  CommitFileDeletions,
  CommitFileIcon,
  CommitFileInfo,
  CommitFilePath,
  CommitFileStatus,
  CommitTimestamp,
} from "./ai-elements/commit";
import { Merge_Outcome, Merge_Via, MergeConflict_Resolution, type MergeCommit, type MergeConflict } from "@/gen/bruh/web/v1/effects_pb";
import type { Commit, Merge } from "@/lib/chat";
import { fileStatus, isBinary } from "./commit-card";

const short = (hash: string) => hash.slice(0, 7);
const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;
const count = (n: number) => n.toLocaleString("en");

const RESOLUTIONS: Partial<Record<MergeConflict_Resolution, string>> = {
  [MergeConflict_Resolution.OURS]: "kept ours",
  [MergeConflict_Resolution.THEIRS]: "took theirs",
  [MergeConflict_Resolution.EDITED]: "combined by hand",
  [MergeConflict_Resolution.DELETED]: "deleted",
};

/** What the card draws; a newer outcome than this client knows reads as a merge. */
const outcomeOf = (merge: Merge) =>
  merge.outcome === Merge_Outcome.CONFLICTED ? "conflicted" : merge.outcome === Merge_Outcome.FAST_FORWARD ? "fast_forward" : "merged";

/**
 * One merge a command ran: which line went into which branch, a small graph of
 * where they forked and met, the commits each side brought, the conflicts and
 * what became of them, and the merge commit's changes against its first parent.
 * A stopped merge opens on its conflicts: they are what is left to do.
 */
export function MergeCard({ merge, commit, pushedTo }: { merge: Merge; commit?: Commit; pushedTo?: string }) {
  const outcome = outcomeOf(merge);
  const { from, target: into } = merge;
  const pull = merge.via === Merge_Via.PULL;
  const conflicted = outcome === "conflicted";
  const [open, setOpen] = useState(conflicted);
  const incoming = merge.incoming.length + merge.incomingOmitted;
  const diverged = merge.diverged.length + merge.divergedOmitted;
  const conflicts = merge.conflicts;
  const unresolved = conflicts.filter((c) => !c.resolution).length;
  const authors = new Set(merge.incoming.map((c) => c.author).filter(Boolean));
  const files = commit?.files ?? [];
  const fileCount = files.length + (commit?.filesOmitted ?? 0);
  const date = commit?.date ? new Date(commit.date) : null;
  const hash = merge.result ?? (conflicted ? undefined : merge.theirs);
  const Icon = conflicted ? TriangleAlertIcon : outcome === "fast_forward" ? FastForwardIcon : GitMergeIcon;
  const Ref = ({ name, side }: { name: string; side: "from" | "into" }) => <code className="merge-card-ref" data-side={side} title={name}>{name}</code>;
  const title = conflicted ? (
    <>Merging <Ref name={from} side="from" /> into <Ref name={into} side="into" /> stopped</>
  ) : outcome === "fast_forward" ? (
    pull
      ? <>Pulled <Ref name={from} side="from" /> into <Ref name={into} side="into" /></>
      : <>Fast-forwarded <Ref name={into} side="into" /> to <Ref name={from} side="from" /></>
  ) : (
    <>{pull ? "Pulled" : "Merged"} <Ref name={from} side="from" /> into <Ref name={into} side="into" /></>
  );
  const label = conflicted ? `Merge of ${from} into ${into} stopped with ${plural(unresolved, "conflict")}`
    : outcome === "fast_forward" ? `Fast-forwarded ${into} to ${from}` : `Merged ${from} into ${into}`;
  return (
    <Collapsible className="merge-card" data-outcome={outcome} open={open} onOpenChange={setOpen}>
      <div className="merge-card-header">
        <CollapsibleTrigger className="merge-card-toggle" aria-label={label}>
          <span className="merge-card-icon" aria-hidden><Icon size={15} /></span>
          <span className="merge-card-title">
            <span className="merge-card-headline">{title}</span>
            <span className="merge-card-meta">
              {hash && <span className="merge-card-hash">{short(hash)}</span>}
              {outcome === "fast_forward" && <span>fast-forward</span>}
              {incoming > 0 && <span>{plural(incoming, "commit")} in</span>}
              {authors.size > 1 && <span>{plural(authors.size, "author")}</span>}
              {diverged > 0 && <span title={`${into} gained ${plural(diverged, "commit")} after they forked`}>{into} +{diverged} since fork</span>}
              {conflicts.length > 0 && (
                <span className="merge-card-conflict-count" data-unresolved={unresolved > 0 || undefined}>
                  {unresolved > 0 ? plural(unresolved, "conflict") + " to resolve" : plural(conflicts.length, "conflict") + " resolved"}
                </span>
              )}
              {fileCount > 0 && (
                <span className="merge-card-files">
                  {plural(fileCount, "file")}
                  <CommitFileChanges>
                    <CommitFileAdditions count={commit?.added ?? 0} />
                    <CommitFileDeletions count={commit?.removed ?? 0} />
                  </CommitFileChanges>
                </span>
              )}
              {pushedTo && (
                <span className="commit-card-pushed" title={`Pushed to ${pushedTo}`}>
                  <ArrowUp size={12} aria-hidden />{pushedTo}
                </span>
              )}
              {date && !Number.isNaN(date.getTime()) && <CommitTimestamp date={date} title={date.toLocaleString()} />}
            </span>
          </span>
          <ChevronDownIcon className="merge-card-chevron" size={15} aria-hidden />
        </CollapsibleTrigger>
        {hash && (
          <CommitCopyButton hash={hash} aria-label={outcome === "merged" ? "Copy merge commit hash" : "Copy commit hash"} title={outcome === "merged" ? "Copy merge commit hash" : "Copy commit hash"} />
        )}
      </div>
      <MergeGraph merge={merge} />
      <CollapsibleContent className="merge-card-content">
        {conflicts.length > 0 && <Conflicts conflicts={conflicts} />}
        {conflicted && (
          <p className="merge-card-hint">
            Resolve {unresolved === 1 ? "it" : "them"}, <code>git add</code> and <code>git commit</code>; or <code>git merge --abort</code> to go back to <span className="merge-card-hash">{short(merge.ours)}</span>.
          </p>
        )}
        {incoming > 0 && (
          <CommitList title={<>{plural(incoming, "commit")} from <Ref name={from} side="from" /></>} side="from" commits={merge.incoming} omitted={merge.incomingOmitted} />
        )}
        {diverged > 0 && (
          <CommitList title={<>{plural(diverged, "commit")} on <Ref name={into} side="into" /> since the fork</>} side="into" commits={merge.diverged} omitted={merge.divergedOmitted} />
        )}
        {fileCount > 0 && commit && <Files commit={commit} into={into} />}
      </CollapsibleContent>
    </Collapsible>
  );
}

const PREVIEW = 5;

function CommitList({ title, side, commits, omitted }: { title: ReactNode; side: "from" | "into"; commits: MergeCommit[]; omitted: number }) {
  const [all, setAll] = useState(false);
  const shown = all ? commits : commits.slice(0, PREVIEW);
  const hidden = commits.length - shown.length;
  return (
    <section className="merge-card-section">
      <h4 className="merge-card-section-title">{title}</h4>
      <ol className="merge-card-commits" data-side={side}>
        {shown.map((c) => {
          const date = c.date ? new Date(c.date) : null;
          return (
            <li key={c.hash} className="merge-card-commit">
              <span className="merge-card-commit-dot" aria-hidden />
              <span className="merge-card-hash">{short(c.hash)}</span>
              <span className="merge-card-commit-subject" title={c.subject}>{c.subject}</span>
              <span className="merge-card-commit-meta">
                {c.author && <span>{c.author}</span>}
                {date && !Number.isNaN(date.getTime()) && <CommitTimestamp date={date} title={date.toLocaleString()} />}
              </span>
            </li>
          );
        })}
      </ol>
      {(hidden > 0 || omitted > 0) && (
        <p className="merge-card-more">
          {hidden > 0 && <button type="button" className="text-button" onClick={() => setAll(true)}>Show {hidden} more</button>}
          {omitted > 0 && <span>{hidden > 0 ? "; " : ""}{plural(omitted, "older commit")} not listed</span>}
        </p>
      )}
    </section>
  );
}

function Conflicts({ conflicts }: { conflicts: MergeConflict[] }) {
  return (
    <section className="merge-card-section">
      <h4 className="merge-card-section-title">Conflicts</h4>
      <ul className="merge-card-conflicts">
        {conflicts.map((c) => (
          <li key={c.path} className="merge-card-conflict" data-resolved={c.resolution ? "" : undefined}>
            {c.resolution
              ? <CircleCheckIcon size={14} className="merge-card-conflict-icon" aria-label="Resolved" />
              : <TriangleAlertIcon size={14} className="merge-card-conflict-icon" aria-label="Unresolved" />}
            <CommitFilePath className="merge-card-conflict-path" title={c.path}>{c.path}</CommitFilePath>
            {c.kind && <span className="merge-card-conflict-kind">{c.kind}</span>}
            {c.hunks != null && c.hunks > 0 && <span className="merge-card-conflict-hunks">{plural(c.hunks, "region")}</span>}
            <span className="merge-card-conflict-resolution">{c.resolution ? RESOLUTIONS[c.resolution] ?? "resolved" : "unresolved"}</span>
          </li>
        ))}
      </ul>
    </section>
  );
}

const FILE_PREVIEW = 8;

function Files({ commit, into }: { commit: Commit; into: string }) {
  const [all, setAll] = useState(false);
  const files = commit.files;
  const shown = all ? files : files.slice(0, FILE_PREVIEW);
  const hidden = files.length - shown.length;
  const omitted = commit.filesOmitted;
  return (
    <section className="merge-card-section">
      <h4 className="merge-card-section-title">What it changed on <code className="merge-card-ref" data-side="into">{into}</code></h4>
      <div className="merge-card-file-list">
        {shown.map((file) => (
          <CommitFile key={`${file.from ?? ""}>${file.path}`}>
            <CommitFileInfo>
              <CommitFileStatus status={fileStatus(file.status)} />
              <CommitFileIcon />
              <CommitFilePath title={file.from ? `${file.from} → ${file.path}` : file.path}>
                {file.from ? `${file.from} → ${file.path}` : file.path}
              </CommitFilePath>
            </CommitFileInfo>
            <CommitFileChanges>
              {isBinary(file) ? (
                <span className="text-muted-foreground">binary</span>
              ) : (
                <>
                  <CommitFileAdditions count={file.added ?? 0} />
                  <CommitFileDeletions count={file.removed ?? 0} />
                </>
              )}
            </CommitFileChanges>
          </CommitFile>
        ))}
      </div>
      {(hidden > 0 || omitted > 0) && (
        <p className="merge-card-more">
          {hidden > 0 && <button type="button" className="text-button" onClick={() => setAll(true)}>Show {hidden} more</button>}
          {omitted > 0 && <span>{hidden > 0 ? "; " : ""}{count(omitted)} more file{omitted === 1 ? "" : "s"} not listed</span>}
        </p>
      )}
    </section>
  );
}

// The graph: two lanes, `into` on top and `from` below, oldest left.
const STEP = 20;
const LANE = [12, 36];
const MAX_DOTS = 7;
const MORE = 1.6;
type Dot = { commit?: MergeCommit } | { more: number };

/** A lane's dots, oldest first: the newest listed ones, older ones folded into one "+N". */
function laneOf(commits: MergeCommit[], omitted: number, max = MAX_DOTS): Dot[] {
  const oldest = [...commits].reverse();
  const total = commits.length + omitted;
  if (total <= max) return [...Array.from({ length: omitted }, () => ({})), ...oldest.map((commit) => ({ commit }))];
  const keep = oldest.slice(-(max - 1));
  return [{ more: total - keep.length }, ...keep.map((commit) => ({ commit }))];
}

const tip = (c: MergeCommit | undefined) => c ? `${short(c.hash)} ${c.subject}${c.author ? ` — ${c.author}` : ""}` : "An older commit";

function MergeGraph({ merge }: { merge: Merge }) {
  const outcome = outcomeOf(merge);
  const ff = outcome === "fast_forward";
  const into = merge.target;
  const theirs = laneOf(merge.incoming, merge.incomingOmitted);
  const ours = ff ? [] : laneOf(merge.diverged, merge.divergedOmitted, 4);
  // A folded "+N" is wider than a dot.
  const size = (dot: Dot) => ("more" in dot ? MORE : 1);
  const units = (lane: Dot[]) => lane.reduce((sum, dot) => sum + size(dot), 0);
  const span = Math.ceil(Math.max(units(theirs), units(ours), 1));
  const x0 = 26;
  const end = x0 + (span + 1) * STEP;
  const width = end + 26;
  const at = (lane: Dot[], i: number) => {
    let center = size(lane[0]) / 2;
    for (let j = 1; j <= i; j++) center += (size(lane[j - 1]) + size(lane[j])) / 2;
    return x0 + (STEP * (center + 0.5) * (span + 1)) / (units(lane) + 1);
  };
  const [top, bottom] = LANE;
  const pending = outcome === "conflicted";
  const dots = (lane: Dot[], y: number, side: string) => lane.map((dot, i) => {
    const x = at(lane, i);
    if ("more" in dot)
      return <text key={i} x={x} y={y} className="merge-graph-more" data-side={side} textAnchor="middle" dominantBaseline="central">+{dot.more}</text>;
    return (
      <circle key={i} cx={x} cy={y} r={3.5} className="merge-graph-dot" data-side={side}>
        <title>{tip(dot.commit)}</title>
      </circle>
    );
  });
  if (ff) {
    // One line: where `into` was, what it moved over, where it is now.
    const y = 14;
    const lane = theirs.map((dot, i) => ({ dot, x: at(theirs, i) }));
    return (
      <div className="merge-graph" data-outcome="fast_forward">
        <span className="merge-graph-label" data-side="into" style={{ gridRow: 1 }}>{into}</span>
        <svg width={width} height={28} viewBox={`0 0 ${width} 28`} role="img" aria-label={`${into} moved from ${short(merge.ours)} over ${plural(theirs.length, "commit")} to ${short(merge.theirs)}`} style={{ gridRow: 1 }}>
          <line x1={0} y1={y} x2={x0} y2={y} className="merge-graph-line" data-side="into" />
          <line x1={x0} y1={y} x2={end} y2={y} className="merge-graph-line" data-side="from" />
          <circle cx={x0} cy={y} r={4} className="merge-graph-was"><title>{`${into} was at ${short(merge.ours)}`}</title></circle>
          {lane.map(({ dot, x }, i) => "more" in dot
            ? <text key={i} x={x} y={y} className="merge-graph-more" data-side="from" textAnchor="middle" dominantBaseline="central">+{dot.more}</text>
            : <circle key={i} cx={x} cy={y} r={3.5} className="merge-graph-dot" data-side="from"><title>{tip(dot.commit)}</title></circle>)}
          <circle cx={end} cy={y} r={6} className="merge-graph-node" />
          <circle cx={end} cy={y} r={2.2} className="merge-graph-node-core"><title>{`${into} is now at ${short(merge.theirs)}`}</title></circle>
        </svg>
      </div>
    );
  }
  const curve = (x1: number, y1: number, x2: number, y2: number) => {
    const mid = (x1 + x2) / 2;
    return `M${x1} ${y1} C${mid} ${y1} ${mid} ${y2} ${x2} ${y2}`;
  };
  const firstTheirs = theirs.length ? at(theirs, 0) - ("more" in theirs[0] ? STEP * 0.5 : 0) : end - STEP;
  const lastTheirs = theirs.length ? at(theirs, theirs.length - 1) : x0 + STEP;
  const fork = Math.min(firstTheirs - STEP * 0.15, x0 + STEP * 0.9);
  const join = Math.max(lastTheirs + STEP * 0.15, end - STEP * 0.9);
  return (
    <div className="merge-graph" data-outcome={outcome}>
      <span className="merge-graph-label" data-side="into" style={{ gridRow: 1 }}>{into}</span>
      <span className="merge-graph-label" data-side="from" style={{ gridRow: 2 }}>{merge.from}</span>
      <svg width={width} height={48} viewBox={`0 0 ${width} 48`} role="img"
        aria-label={`${merge.from} forked from ${into} at ${merge.base ? short(merge.base) : "an earlier commit"}; ${plural(merge.incoming.length + merge.incomingOmitted, "commit")} on ${merge.from}, ${plural(merge.diverged.length + merge.divergedOmitted, "commit")} on ${into}`}
        style={{ gridRow: "1 / span 2" }}>
        <line x1={0} y1={top} x2={x0} y2={top} className="merge-graph-line merge-graph-lead" data-side="into" />
        <line x1={x0} y1={top} x2={end} y2={top} className="merge-graph-line" data-side="into" />
        <path d={`${curve(x0, top, fork, bottom)} L${join} ${bottom}`} className="merge-graph-line" data-side="from" fill="none" />
        <path d={curve(join, bottom, end, top)} className="merge-graph-line merge-graph-join" data-side="from" data-pending={pending || undefined} fill="none" />
        <circle cx={x0} cy={top} r={3.5} className="merge-graph-base">
          <title>{merge.base ? `Forked at ${short(merge.base)}` : "Where they forked"}</title>
        </circle>
        {dots(ours, top, "into")}
        {dots(theirs, bottom, "from")}
        {pending ? (
          <circle cx={end} cy={top} r={6} className="merge-graph-node" data-pending><title>Not committed: conflicts to resolve</title></circle>
        ) : (
          <>
            <circle cx={end} cy={top} r={6} className="merge-graph-node" />
            <circle cx={end} cy={top} r={2.2} className="merge-graph-node-core">
              <title>{merge.result ? `Merge commit ${short(merge.result)}` : "The merge"}</title>
            </circle>
          </>
        )}
      </svg>
    </div>
  );
}
