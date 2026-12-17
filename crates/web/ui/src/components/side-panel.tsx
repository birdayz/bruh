/**
 * PROTOTYPE. The right-hand panel: the conversation's agents as a tree, with
 * what each is doing, then whatever the agents publish to keep the human
 * posted (lib/side-panel.ts). Collapsible like the sidebar; a drawer on a phone.
 */
import { Fragment, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import {
  Check,
  ChevronDown,
  Circle,
  CircleAlert,
  CircleX,
  LoaderCircle,
  Minus,
  PanelRightClose,
  Trash2,
  X,
} from "lucide-react";
import { AgentState, type AgentStatus } from "@/gen/bruh/web/v1/web_pb";
import type { AgentView } from "@/lib/chat";
import { agentColor, formatSpend, summarizeAgentActivity } from "@/lib/agents";
import {
  ago,
  clock,
  panelText,
  type PanelBlock,
  type PanelDoc,
  type PanelSection,
  type StepState,
} from "@/lib/side-panel";
import "./side-panel.css";

export const SIDE_PANEL_MIN = 280;
export const SIDE_PANEL_MAX = 560;
export const SIDE_PANEL_DEFAULT = 340;

const compact = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });

/** Re-renders every `ms` while `on`: running clocks and "3m ago". */
function useNow(ms: number, on = true): number {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!on) return;
    const t = setInterval(() => setNow(Date.now()), ms);
    return () => clearInterval(t);
  }, [ms, on]);
  return now;
}

/** When each status object arrived: a turn's time counts on from there. */
const arrived = new WeakMap<AgentStatus, number>();
function arrival(status: AgentStatus): number {
  let at = arrived.get(status);
  if (at === undefined) arrived.set(status, (at = Date.now()));
  return at;
}

type View = "panel" | "terminal" | "json";

export function SidePanel({
  agents,
  viewing,
  onView,
  onDelete,
  canDelete,
  doc,
  width,
  onWidth,
  drawer,
  inert,
  onClose,
}: {
  agents: AgentView[];
  viewing: string;
  onView: (name: string) => void;
  onDelete: (name: string) => void;
  canDelete: boolean;
  doc: PanelDoc | null;
  width: number;
  onWidth: (width: number) => void;
  drawer: boolean;
  inert: boolean;
  onClose: () => void;
}) {
  const [view, setView] = useState<View>("panel");
  const running = agents.some((a) => a.status.state === AgentState.RUNNING);
  const now = useNow(1000, running || !!doc);
  return (
    <aside className="side-panel" aria-label="Session panel" inert={inert}>
      {!drawer && <ResizeHandle width={width} onWidth={onWidth} />}
      <div className="sp-head">
        <span className="sp-head-title">Session</span>
        <div className="sp-views" role="group" aria-label="Prototype: render as" title="Prototype only: the same data as the web, the terminal and the model see it">
          {(["panel", "terminal", "json"] as const).map((v) => (
            <button key={v} aria-pressed={view === v} onClick={() => setView(v)}>
              {v === "panel" ? "Web" : v === "terminal" ? "TUI" : "JSON"}
            </button>
          ))}
        </div>
        {drawer && (
          <button className="icon-button" aria-label="Close panel" onClick={onClose}>
            <PanelRightClose size={17} />
          </button>
        )}
      </div>
      <div className="sp-scroll">
        {view === "panel" ? (
          <>
            <AgentTree agents={agents} viewing={viewing} onView={onView} onDelete={onDelete} canDelete={canDelete} now={now} />
            {doc && doc.sections.length ? (
              doc.sections.map((s) => <Section key={`${s.agent}/${s.id}`} section={s} agents={agents} now={now} />)
            ) : (
              <div className="sp-empty">
                <strong>Nothing published yet</strong>
                <span>
                  Agents can keep you posted here: progress, plans, findings. From a script:{" "}
                  <code>panel.set({"{"} id, title, blocks {"}"})</code>
                </span>
              </div>
            )}
          </>
        ) : view === "terminal" ? (
          <pre className="sp-pre sp-tui">
            {agentsText(agents, now)}
            {"\n\n"}
            {doc ? panelText(doc, Math.max(30, Math.floor((width - 40) / 7.3)), now) : "(nothing published)"}
          </pre>
        ) : (
          <pre className="sp-pre">{JSON.stringify(doc ?? { sections: [] }, null, 2)}</pre>
        )}
      </div>
    </aside>
  );
}

function ResizeHandle({ width, onWidth }: { width: number; onWidth: (w: number) => void }) {
  const start = useRef<{ x: number; w: number } | null>(null);
  return (
    <div
      className="sp-resize"
      role="separator"
      aria-orientation="vertical"
      aria-label="Resize panel"
      aria-valuemin={SIDE_PANEL_MIN}
      aria-valuemax={SIDE_PANEL_MAX}
      aria-valuenow={width}
      tabIndex={0}
      onDoubleClick={() => onWidth(SIDE_PANEL_DEFAULT)}
      onKeyDown={(e) => {
        if (e.key === "ArrowLeft") onWidth(Math.min(SIDE_PANEL_MAX, width + 16));
        if (e.key === "ArrowRight") onWidth(Math.max(SIDE_PANEL_MIN, width - 16));
      }}
      onPointerDown={(e) => {
        e.currentTarget.setPointerCapture(e.pointerId);
        start.current = { x: e.clientX, w: width };
      }}
      onPointerMove={(e) => {
        if (!start.current) return;
        const w = start.current.w + start.current.x - e.clientX;
        onWidth(Math.round(Math.min(SIDE_PANEL_MAX, Math.max(SIDE_PANEL_MIN, w))));
      }}
      onPointerUp={() => (start.current = null)}
      onPointerCancel={() => (start.current = null)}
    />
  );
}

/** For each row, which tree lines run beside it: ancestors that have more children below. */
function treeLines(agents: AgentView[]): { through: boolean[]; last: boolean }[] {
  return agents.map((a, i) => {
    const d = a.status.depth;
    const through: boolean[] = [];
    for (let k = 1; k < d; k++) {
      let more = false;
      for (let j = i + 1; j < agents.length; j++) {
        const dj = agents[j].status.depth;
        if (dj < k) break;
        if (dj === k) {
          more = true;
          break;
        }
      }
      through.push(more);
    }
    let last = true;
    for (let j = i + 1; j < agents.length; j++) {
      const dj = agents[j].status.depth;
      if (dj < d) break;
      if (dj === d) {
        last = false;
        break;
      }
    }
    return { through, last };
  });
}

function StateIcon({ status }: { status: AgentStatus }) {
  if (status.state === AgentState.RUNNING)
    return <LoaderCircle size={13} className="sp-state animate-spin" aria-label="Running" />;
  if (status.state === AgentState.PAUSED)
    return <CircleAlert size={13} className="sp-state paused" aria-label="Paused" />;
  if (status.lastError) return <CircleX size={13} className="sp-state failed" aria-label="Last turn failed" />;
  return <i className="sp-state idle" aria-label="Idle" />;
}

function AgentTree({
  agents,
  viewing,
  onView,
  onDelete,
  canDelete,
  now,
}: {
  agents: AgentView[];
  viewing: string;
  onView: (name: string) => void;
  onDelete: (name: string) => void;
  canDelete: boolean;
  now: number;
}) {
  const [open, setOpen] = useState(true);
  const lines = useMemo(() => treeLines(agents), [agents]);
  if (!agents.length) return null;
  const root = agents[0].name;
  const count = (f: (s: AgentStatus) => boolean) => agents.filter((a) => f(a.status)).length;
  const running = count((s) => s.state === AgentState.RUNNING);
  const paused = count((s) => s.state === AgentState.PAUSED);
  const failed = count((s) => !!s.lastError && s.state === AgentState.IDLE);
  const tokens = agents.reduce((n, a) => {
    const c = a.status.cost;
    return c ? n + Number(c.freshInput + c.cachedInput + c.cacheWrite + c.output) : n;
  }, 0);
  return (
    <section className="sp-section sp-agents">
      <button className="sp-section-head" aria-expanded={open} onClick={() => setOpen(!open)}>
        <ChevronDown size={13} className={open ? "" : "-rotate-90"} />
        <span className="sp-section-title">Agents</span>
        <span className="sp-counts">
          {agents.length}
          {running > 0 && <span className="run"> · {running} running</span>}
          {paused > 0 && <span className="warn"> · {paused} paused</span>}
          {failed > 0 && <span className="bad"> · {failed} failed</span>}
        </span>
        {tokens > 0 && <span className="sp-section-meta" title="Tokens, all agents">{compact.format(tokens)} tok</span>}
      </button>
      {open && (
        <ul className="sp-tree">
          {agents.map((agent, i) => {
            const s = agent.status;
            const isRoot = agent.name === root;
            const activity = summarizeAgentActivity(s);
            const spend = formatSpend(s.cost);
            const ctx = s.contextTokens !== undefined && s.contextWindow ? Number(s.contextTokens) / Number(s.contextWindow) : null;
            const elapsed =
              s.state === AgentState.RUNNING && s.turnElapsedMs !== undefined
                ? clock(Number(s.turnElapsedMs) + now - arrival(s))
                : null;
            const line = activity
              ? { text: activity, cls: "" }
              : s.state === AgentState.PAUSED
                ? { text: s.pausedReason || "waiting for you", cls: "warn" }
                : s.lastError
                  ? { text: s.lastError, cls: "bad" }
                  : s.lastReply
                    ? { text: s.lastReply, cls: "quiet" }
                    : { text: "idle", cls: "quiet" };
            const { through, last } = lines[i];
            const parent = (agents[i + 1]?.status.depth ?? 0) > s.depth;
            return (
              <li
                key={agent.name}
                className={`sp-agent ${agent.name === viewing ? "selected" : ""}`}
                style={{ "--agent-color": agentColor(agent.name, isRoot), "--depth": s.depth } as React.CSSProperties}
              >
                <span className="sp-guides" aria-hidden="true">
                  {through.map((t, k) => (
                    <i key={k} className={t ? "through" : ""} style={{ "--level": k } as React.CSSProperties} />
                  ))}
                  {s.depth > 0 && <i className={last ? "elbow" : "tee"} style={{ "--level": s.depth - 1 } as React.CSSProperties} />}
                  {parent && <i className="stem" style={{ "--level": s.depth } as React.CSSProperties} />}
                </span>
                <button
                  className="sp-agent-main"
                  onClick={() => onView(agent.name)}
                  aria-current={agent.name === viewing}
                  title={`Show ${agent.name}’s conversation`}
                >
                  <span className="sp-agent-top">
                    <StateIcon status={s} />
                    <span className="sp-agent-name">{agent.name}</span>
                    {s.model && (
                      <span className="sp-model" title={`${s.model}${s.effort ? `, ${s.effort} effort` : ""}`}>
                        {s.model}
                        {s.effort && <span className="sp-effort">{s.effort}</span>}
                      </span>
                    )}
                    {elapsed && <span className="sp-elapsed">{elapsed}</span>}
                  </span>
                  <span className={`sp-activity ${line.cls}`} title={line.text}>
                    {line.text}
                  </span>
                  <span className="sp-agent-meta">
                    {ctx !== null && (
                      <span className="sp-ctx" title={`Context ${compact.format(Number(s.contextTokens))} of ${compact.format(Number(s.contextWindow))}`}>
                        <span className={`sp-ctx-bar ${ctx >= 0.9 ? "bad" : ctx >= 0.7 ? "warn" : ""}`}>
                          <i style={{ width: `${Math.min(100, ctx * 100)}%` }} />
                        </span>
                        {Math.round(ctx * 100)}%
                      </span>
                    )}
                    {spend.short && <span title={spend.long}>{spend.short}</span>}
                    {!!s.turnCalls && s.state === AgentState.RUNNING && <span>{s.turnCalls} calls</span>}
                    {!!s.bgTasks && <span>{s.bgTasks} bg</span>}
                    {s.answering.length > 0 && <span title={`Waiting for its answer: ${s.answering.join(", ")}`}>for {s.answering.join(", ")}</span>}
                  </span>
                </button>
                {!isRoot && (
                  <button
                    className="icon-button sp-agent-delete"
                    aria-label={`Delete ${agent.name}`}
                    title="Delete agent"
                    disabled={!canDelete}
                    onClick={() => {
                      if (window.confirm(`Delete ${agent.name}? Its conversation is gone for good.`)) onDelete(agent.name);
                    }}
                  >
                    <Trash2 size={13} />
                  </button>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}

function Section({ section, agents, now }: { section: PanelSection; agents: AgentView[]; now: number }) {
  const [open, setOpen] = useState(true);
  const root = agents[0]?.name;
  const known = agents.some((a) => a.name === section.agent);
  return (
    <section
      className="sp-section sp-card"
      style={{ "--agent-color": agentColor(section.agent, section.agent === root) } as React.CSSProperties}
    >
      <button className="sp-section-head" aria-expanded={open} onClick={() => setOpen(!open)}>
        <ChevronDown size={13} className={open ? "" : "-rotate-90"} />
        <span className="sp-section-title">{section.title}</span>
        {section.badge && <span className={`sp-badge ${section.badge.tone ?? ""}`}>{section.badge.text}</span>}
        <span className="sp-section-meta" title={`Published by ${section.agent}${known ? "" : " (gone)"}, ${new Date(section.updatedAt).toLocaleTimeString()}`}>
          <i className="sp-owner-dot" />
          {section.agent} · {ago(section.updatedAt, now)}
        </span>
      </button>
      {open && (
        <div className="sp-blocks">
          {section.blocks.map((b, i) => (
            <Block key={i} block={b} />
          ))}
        </div>
      )}
    </section>
  );
}

const STEP_ICON: Record<StepState, ReactNode> = {
  done: <Check size={13} strokeWidth={2.6} />,
  doing: <LoaderCircle size={13} className="animate-spin" />,
  todo: <Circle size={11} />,
  failed: <X size={13} strokeWidth={2.6} />,
  skipped: <Minus size={13} />,
};

function Block({ block }: { block: PanelBlock }) {
  switch (block.type) {
    case "checklist": {
      const done = block.items.filter((i) => i.state === "done").length;
      return (
        <ol className="sp-checklist" aria-label={`${done} of ${block.items.length} done`}>
          {block.items.map((item, i) => (
            <li key={i} className={item.state}>
              <span className="sp-step-icon">{STEP_ICON[item.state]}</span>
              <span className="sp-step-text">{item.text}</span>
              {item.note && <span className="sp-step-note">{item.note}</span>}
            </li>
          ))}
        </ol>
      );
    }
    case "progress": {
      const share = block.max > 0 ? Math.min(1, Math.max(0, block.value / block.max)) : 0;
      return (
        <div className={`sp-progress ${block.tone ?? ""}`}>
          <div className="sp-progress-top">
            <span>{block.label}</span>
            <span className="num">
              {block.value.toLocaleString()} / {block.max.toLocaleString()}
            </span>
          </div>
          <div className="sp-bar" role="progressbar" aria-valuenow={block.value} aria-valuemax={block.max} aria-label={block.label}>
            <i style={{ width: `${share * 100}%` }} />
          </div>
          {block.note && <div className="sp-note">{block.note}</div>}
        </div>
      );
    }
    case "stats":
      return (
        <div className="sp-stats">
          {block.items.map((s, i) => (
            <div key={i} className={`sp-stat ${s.tone ?? ""}`}>
              <span className="v">{s.value}</span>
              <span className="l">{s.label}</span>
            </div>
          ))}
        </div>
      );
    case "fields":
      return (
        <dl className="sp-fields">
          {block.rows.map((r, i) => (
            <Fragment key={i}>
              <dt>{r.label}</dt>
              <dd className={`${r.tone ?? ""} ${r.mono ? "mono" : ""}`}>{r.value}</dd>
            </Fragment>
          ))}
        </dl>
      );
    case "list":
      return (
        <ul className="sp-list">
          {block.items.map((item, i) => (
            <li key={i} className={item.tone ?? ""}>
              <i />
              <span>
                {inline(item.text)}
                {item.note && <span className="sp-note"> {item.note}</span>}
              </span>
            </li>
          ))}
        </ul>
      );
    case "text":
      return <p className="sp-text">{inline(block.text)}</p>;
    case "table":
      return (
        <div className="sp-table-wrap">
          <table className="sp-table">
            <thead>
              <tr>
                {block.columns.map((c, i) => (
                  <th key={i} className={block.align?.[i] === "right" ? "r" : ""}>{c}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {block.rows.map((r, i) => (
                <tr key={i}>
                  {r.map((c, j) => (
                    <td key={j} className={block.align?.[j] === "right" ? "r" : ""}>{c}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      );
  }
}

/** **bold** and `code`, nothing else: text stays text. */
function inline(text: string): ReactNode[] {
  return text.split(/(\*\*[^*]+\*\*|`[^`]+`)/g).map((part, i) =>
    part.startsWith("**") && part.endsWith("**") && part.length > 4 ? (
      <strong key={i}>{part.slice(2, -2)}</strong>
    ) : part.startsWith("`") && part.endsWith("`") && part.length > 2 ? (
      <code key={i}>{part.slice(1, -1)}</code>
    ) : (
      part
    ),
  );
}

/** The agent tree as the terminal might draw it. */
function agentsText(agents: AgentView[], now: number): string {
  const lines = treeLines(agents);
  return agents
    .map((a, i) => {
      const s = a.status;
      const guide = s.depth
        ? lines[i].through.map((t) => (t ? "│ " : "  ")).join("") + (lines[i].last ? "└ " : "├ ")
        : "";
      const mark = s.state === AgentState.RUNNING ? "◐" : s.state === AgentState.PAUSED ? "!" : s.lastError ? "✗" : "·";
      const time = s.state === AgentState.RUNNING && s.turnElapsedMs !== undefined ? ` ${clock(Number(s.turnElapsedMs) + now - arrival(s))}` : "";
      const what = summarizeAgentActivity(s) || (s.state === AgentState.PAUSED ? s.pausedReason : s.lastError) || "idle";
      const pad = " ".repeat(guide.length + 2);
      return `${guide}${mark} ${a.name}  ${s.model}${s.effort ? `/${s.effort}` : ""}${time}\n${pad}${what}`;
    })
    .join("\n");
}
