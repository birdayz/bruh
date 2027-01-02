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
  Rows2,
  Rows3,
  Trash2,
  X,
} from "lucide-react";
import { AgentLiveStep_Kind, AgentState, type AgentStatus } from "@/gen/bruh/web/v1/web_pb";
import {
  PanelStep_State, PanelTable_Align, PanelTone, type Panel, type PanelBlock, type PanelSection,
} from "@/gen/bruh/web/v1/panel_pb";
import type { AgentView, Tasks } from "@/lib/chat";
import { agentColor, formatSpend, summarizeAgentActivity } from "@/lib/agents";
import { ago, clock } from "@/lib/side-panel";
import { TasksSection } from "./tasks";
import { SchedulesSection } from "./panel-schedules";
import { WidgetView } from "./widget-block";
import { isWidgetId } from "@/lib/widget";
import "./side-panel.css";

export const SIDE_PANEL_MIN = 280;
export const SIDE_PANEL_MAX = 560;
export const SIDE_PANEL_DEFAULT = 340;
/** The narrowest window that has the panel beside an open browser or phone pane. */
export const SIDE_PANEL_BESIDE_PANE = 1800;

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

function toolTime({ status, blocks }: AgentView): string | null {
  const call = status.activity;
  if (!call) return null;
  // Status refreshes can omit the live event's ID. Never guess between
  // identical parallel calls, or borrow a different call's clock for a known ID.
  const pending = blocks.filter(b => b.kind === "tool" && b.output === undefined &&
    (call.id !== undefined ? b.toolId === call.id : b.name === call.tool && b.args === call.args));
  const start = pending.length === 1 ? pending[0].startedAt : undefined;
  return start === undefined ? null : `tool ${clock(performance.now() - start)}`;
}

export function SidePanel({
  agents,
  viewing,
  onView,
  onDelete,
  canDelete,
  doc,
  tasks,
  conversationId,
  project,
  onOpenConversation,
  shown,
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
  doc: Panel | null;
  /** The root's background tasks, listed below the agents. */
  tasks: Tasks;
  conversationId: string;
  /** The conversation's saved project, whose schedules are listed below the tasks. */
  project: string;
  onOpenConversation: (id: string) => void;
  /** On screen: an open task streams its output only then. */
  shown: boolean;
  width: number;
  onWidth: (width: number) => void;
  drawer: boolean;
  inert: boolean;
  onClose: () => void;
}) {
  const running = agents.some((a) => a.status.state === AgentState.RUNNING);
  const now = useNow(1000, running || !!doc);
  return (
    <aside className="side-panel" aria-label="Session panel" inert={inert}>
      {!drawer && <ResizeHandle width={width} onWidth={onWidth} />}
      {drawer && (
        <div className="sp-head">
          <button className="icon-button" aria-label="Close panel" onClick={onClose}>
            <PanelRightClose size={17} />
          </button>
        </div>
      )}
      <div className="sp-scroll">
        <AgentTree agents={agents} viewing={viewing} onView={onView} onDelete={onDelete} canDelete={canDelete} now={now} />
        {/* Keyed: another conversation's task 1 is another task. */}
        <TasksSection key={conversationId} tasks={tasks} conversationId={conversationId} shown={shown} />
        <SchedulesSection
          project={project}
          conversationId={conversationId}
          shown={shown}
          refresh={agents[0]?.status.state}
          onOpen={onOpenConversation}
        />
        {doc?.sections.map((s) => <Section key={`${s.agent}/${s.id}`} section={s} agents={agents} now={now} />)}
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
  if (status.lastError)
    return <CircleX size={13} className="sp-state failed" aria-label={`Last turn failed: ${status.lastError}`} />;
  return <i className="sp-state idle" aria-label="Idle" />;
}

/** A number that runs up to its new value rather than jumping, and glows as it does. */
function Tween({ value, format }: { value: number; format: (n: number) => string }) {
  const [shown, setShown] = useState(value);
  const from = useRef(value);
  const [bumped, setBumped] = useState(0);
  useEffect(() => {
    const start = from.current;
    if (start === value) return;
    setBumped((b) => b + 1);
    const t0 = performance.now();
    let raf = 0;
    const step = (t: number) => {
      const k = Math.min(1, (t - t0) / 450);
      const v = start + (value - start) * (1 - (1 - k) ** 3);
      from.current = v;
      setShown(v);
      if (k < 1) raf = requestAnimationFrame(step);
    };
    raf = requestAnimationFrame(step);
    return () => cancelAnimationFrame(raf);
  }, [value]);
  return (
    <span key={bumped} className={bumped ? "sp-tween bump" : "sp-tween"}>
      {format(shown)}
    </span>
  );
}

const tok = (n: number) => `${compact.format(Math.round(n))} tok`;
const totalTokens = (s: AgentStatus) => {
  const c = s.cost;
  return c ? Number(c.freshInput + c.cachedInput + c.cacheWrite + c.output) : 0;
};
const streaming = (s: AgentStatus) =>
  s.state === AgentState.RUNNING &&
  !s.activity &&
  (s.liveStep?.kind === AgentLiveStep_Kind.REASONING || s.liveStep?.kind === AgentLiveStep_Kind.RESPONDING);

type Density = "1" | "2";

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
  const [density, setDensityState] = useState<Density>(() => (localStorage.getItem("bruh-agent-density") === "2" ? "2" : "1"));
  const setDensity = (d: Density) => {
    setDensityState(d);
    localStorage.setItem("bruh-agent-density", d);
  };
  /** Agents whose subtree is folded away. */
  const [folded, setFolded] = useState<ReadonlySet<string>>(new Set());
  const fold = (name: string) =>
    setFolded((f) => {
      const next = new Set(f);
      if (!next.delete(name)) next.add(name);
      return next;
    });
  // What shows: everything not below a folded agent; a folded one carries what it hides.
  const visible = useMemo(() => {
    const out: { agent: AgentView; parent: boolean; hidden: AgentView[] }[] = [];
    for (let i = 0; i < agents.length; i++) {
      const a = agents[i];
      const d = a.status.depth;
      let end = i + 1;
      while (end < agents.length && agents[end].status.depth > d) end++;
      const below = agents.slice(i + 1, end);
      const isFolded = folded.has(a.name) && below.length > 0;
      out.push({ agent: a, parent: below.length > 0, hidden: isFolded ? below : [] });
      if (isFolded) i = end - 1;
    }
    return out;
  }, [agents, folded]);
  const lines = useMemo(() => treeLines(visible.map((v) => v.agent)), [visible]);
  if (!agents.length) return null;
  const root = agents[0].name;
  const count = (f: (s: AgentStatus) => boolean) => agents.filter((a) => f(a.status)).length;
  const running = count((s) => s.state === AgentState.RUNNING);
  const paused = count((s) => s.state === AgentState.PAUSED);
  const failed = count((s) => !!s.lastError && s.state === AgentState.IDLE);
  const tokens = agents.reduce((n, a) => n + totalTokens(a.status), 0);
  return (
    <section className={`sp-section sp-card sp-agents d${density}`}>
      <div className="sp-section-row">
        <button className="sp-section-head" aria-expanded={open} onClick={() => setOpen(!open)}>
          <ChevronDown size={13} className={open ? "" : "-rotate-90"} />
          <span className="sp-section-title">Agents</span>
          <span className="sp-counts">
            {agents.length}
            {running > 0 && <span className="run"> · {running} running</span>}
            {paused > 0 && <span className="warn"> · {paused} paused</span>}
            {failed > 0 && <span className="bad"> · {failed} failed</span>}
          </span>
          {tokens > 0 && (
            <span className="sp-section-meta" title="Tokens, all agents">
              <Tween value={tokens} format={tok} />
            </span>
          )}
        </button>
        <div className="sp-density" role="group" aria-label="Lines per agent">
          {(["1", "2"] as const).map((d) => (
            <button key={d} aria-pressed={density === d} onClick={() => setDensity(d)} title={`${d} line${d === "1" ? "" : "s"} per agent`}>
              {d === "1" ? <Rows2 size={12} /> : <Rows3 size={12} />}
            </button>
          ))}
        </div>
      </div>
      {open && (
        <ul className="sp-tree" role="tree">
          {visible.map(({ agent, parent, hidden }, i) => {
            const s = agent.status;
            const isRoot = agent.name === root;
            const isFolded = hidden.length > 0;
            const expanded = parent && !isFolded;
            const activity = summarizeAgentActivity(s);
            const spend = formatSpend(s.cost);
            const ctx = s.contextTokens !== undefined && s.contextWindow ? Number(s.contextTokens) / Number(s.contextWindow) : null;
            const run = s.state === AgentState.RUNNING;
            const held = s.heldTask
              ? `waiting on task ${s.heldTask} for ${s.heldRequests.length === 1 ? "request" : "requests"} ${s.heldRequests.map((id) => `#${id}`).join(", ")}`
              : "";
            const turn = run && s.turnElapsedMs !== undefined ? `turn ${clock(Number(s.turnElapsedMs) + now - arrival(s))}` : null;
            const tool = run ? toolTime(agent) : null;
            const elapsed = density === "1" ? tool ?? turn : turn;
            const line = activity
              ? { text: activity, cls: streaming(s) ? "live streaming" : run ? "live" : "" }
              : s.state === AgentState.PAUSED
                ? { text: s.pausedReason || "waiting for you", cls: "warn" }
                : held
                  ? { text: held, cls: "quiet" }
                  : s.lastError
                    ? { text: s.lastError, cls: "bad" }
                    : s.lastReply
                      ? { text: s.lastReply, cls: "quiet" }
                      : { text: "idle", cls: "quiet" };
            const hiddenRunning = hidden.filter((h) => h.status.state === AgentState.RUNNING).length;
            const hiddenAttention = hidden.some((h) => h.status.state === AgentState.PAUSED || !!h.status.lastError);
            const { through, last } = lines[i];
            const details = [
              `${agent.name}: ${s.model}${s.effort ? `, ${s.effort} effort` : ""}`,
              ctx !== null ? `context ${compact.format(Number(s.contextTokens))} of ${compact.format(Number(s.contextWindow))} (${Math.round(ctx * 100)}%)` : "",
              spend.long,
              turn,
              s.turnCalls ? `${s.turnCalls} calls this turn` : "",
              s.answering.length ? `${s.answering.join(", ")} waiting for its answer` : "",
              held,
            ].filter(Boolean).join("\n");
            const ctxBar = ctx !== null && (
              <span className="sp-ctx">
                <span className={`sp-ctx-bar ${ctx >= 0.9 ? "bad" : ctx >= 0.7 ? "warn" : ""}`}>
                  <i style={{ width: `${Math.min(100, ctx * 100)}%` }} />
                </span>
                {Math.round(ctx * 100)}%
              </span>
            );
            return (
              <li
                key={agent.name}
                role="treeitem"
                aria-expanded={parent ? expanded : undefined}
                aria-level={s.depth + 1}
                className={`sp-agent ${agent.name === viewing ? "selected" : ""} ${run ? "running" : ""}`}
                style={{ "--agent-color": agentColor(agent.name, isRoot), "--depth": s.depth } as React.CSSProperties}
              >
                <span className="sp-guides" aria-hidden="true">
                  {through.map((t, k) => (
                    <i key={k} className={t ? "through" : ""} style={{ "--level": k } as React.CSSProperties} />
                  ))}
                  {s.depth > 0 && (
                    <i className={`${last ? "elbow" : "tee"} ${parent ? "" : "leaf"}`} style={{ "--level": s.depth - 1 } as React.CSSProperties} />
                  )}
                  {expanded && <i className="stem" style={{ "--level": s.depth } as React.CSSProperties} />}
                </span>
                {parent ? (
                  <button
                    className="sp-fold"
                    onClick={() => fold(agent.name)}
                    aria-label={`${isFolded ? "Expand" : "Collapse"} ${agent.name}’s agents`}
                  >
                    <ChevronDown size={12} className={isFolded ? "-rotate-90" : ""} />
                  </button>
                ) : (
                  <span className="sp-fold-space" />
                )}
                <button
                  className="sp-agent-main"
                  onClick={() => onView(agent.name)}
                  aria-current={agent.name === viewing}
                  title={details}
                >
                  <span className="sp-agent-top">
                    <StateIcon status={s} />
                    <span className="sp-agent-name">{agent.name}</span>
                    {isFolded && (
                      <span className={`sp-hidden ${hiddenAttention ? "warn" : ""}`} title={hidden.map((h) => h.name).join(", ")}>
                        {hiddenRunning > 0 && <LoaderCircle size={10} className="animate-spin" />}+{hidden.length}
                      </span>
                    )}
                    {s.model && (
                      <span className="sp-model">
                        <span className="sp-model-name">{s.model}</span>
                        {s.effort && <span className="sp-effort">{s.effort}</span>}
                      </span>
                    )}
                    {density === "1" && (
                      <span key={line.text.split(" (")[0]} className={`sp-activity ${line.cls}`}>
                        {line.text}
                      </span>
                    )}
                    <span className="sp-right">
                      {elapsed ?? (density === "1" && totalTokens(s) > 0 ? <Tween value={totalTokens(s)} format={tok} /> : null)}
                    </span>
                  </span>
                  {density === "2" && (
                    <span className="sp-agent-second">
                      <span key={line.text.split(" (")[0]} className={`sp-activity ${line.cls}`}>
                        {line.text}
                      </span>
                      {tool && <span className="sp-right">{tool}</span>}
                      {ctxBar}
                      {totalTokens(s) > 0 && <Tween value={totalTokens(s)} format={tok} />}
                    </span>
                  )}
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
                    <Trash2 size={12} />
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
  const updatedAt = Number(section.updatedAt);
  const known = agents.some((a) => a.name === section.agent);
  return (
    <section
      className="sp-section sp-card"
      style={{ "--agent-color": agentColor(section.agent, section.agent === root) } as React.CSSProperties}
    >
      <button className="sp-section-head" aria-expanded={open} onClick={() => setOpen(!open)}>
        <ChevronDown size={13} className={open ? "" : "-rotate-90"} />
        <span className="sp-section-title">{section.title}</span>
        {section.badge && <span className={`sp-badge ${toneClass(section.badge.tone)}`}>{section.badge.text}</span>}
        <span className="sp-section-meta" title={`Published by ${section.agent}${known ? "" : " (gone)"}, ${new Date(updatedAt).toLocaleTimeString()}`}>
          <i className="sp-owner-dot" />
          {section.agent} · {ago(updatedAt, now)}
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

const TONE_CLASS: Record<PanelTone, string> = {
  [PanelTone.UNSPECIFIED]: "",
  [PanelTone.NEUTRAL]: "neutral",
  [PanelTone.GOOD]: "good",
  [PanelTone.WARN]: "warn",
  [PanelTone.BAD]: "bad",
  [PanelTone.INFO]: "info",
};

const toneClass = (tone: PanelTone) => TONE_CLASS[tone] ?? "";

const TODO_STEP = { className: "todo", icon: <Circle size={11} /> };
const STEP: Record<PanelStep_State, { className: string; icon: ReactNode }> = {
  [PanelStep_State.UNSPECIFIED]: TODO_STEP,
  [PanelStep_State.TODO]: TODO_STEP,
  [PanelStep_State.DOING]: { className: "doing", icon: <LoaderCircle size={13} className="animate-spin" /> },
  [PanelStep_State.DONE]: { className: "done", icon: <Check size={13} strokeWidth={2.6} /> },
  [PanelStep_State.FAILED]: { className: "failed", icon: <X size={13} strokeWidth={2.6} /> },
  [PanelStep_State.SKIPPED]: { className: "skipped", icon: <Minus size={13} /> },
};

function Block({ block: { kind } }: { block: PanelBlock }) {
  const { case: type, value: block } = kind;
  switch (type) {
    case "checklist": {
      const done = block.items.filter((i) => i.state === PanelStep_State.DONE).length;
      return (
        <ol className="sp-checklist" aria-label={`${done} of ${block.items.length} done`}>
          {block.items.map((item, i) => {
            const step = STEP[item.state] ?? TODO_STEP;
            return (
              <li key={i} className={step.className}>
                <span className="sp-step-icon">{step.icon}</span>
                <span className="sp-step-text">{item.text}</span>
                {item.note && <span className="sp-step-note" title={item.note}>{item.note}</span>}
              </li>
            );
          })}
        </ol>
      );
    }
    case "progress": {
      const share = block.max > 0 ? Math.min(1, Math.max(0, block.value / block.max)) : 0;
      return (
        <div className={`sp-progress ${toneClass(block.tone)}`}>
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
            <div key={i} className={`sp-stat ${toneClass(s.tone)}`}>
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
              <dd className={`${toneClass(r.tone)} ${r.mono ? "mono" : ""}`}>{r.value}</dd>
            </Fragment>
          ))}
        </dl>
      );
    case "list":
      return (
        <ul className="sp-list">
          {block.items.map((item, i) => (
            <li key={i} className={toneClass(item.tone)}>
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
    case "widget":
      if (!isWidgetId(block.id)) return null;
      return (
        <div className="sp-widget">
          {block.data === undefined ? (
            <p className="widget-status widget-error" role="alert">Widget unavailable.</p>
          ) : (
            <WidgetView widget={{ kind: "widget", id: block.id, title: block.title, data: block.data }} />
          )}
        </div>
      );
    case "table":
      return (
        <div className="sp-table-wrap">
          <table className="sp-table">
            <thead>
              <tr>
                {block.columns.map((c, i) => (
                  <th key={i} className={block.align[i] === PanelTable_Align.RIGHT ? "r" : ""}>{c}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {block.rows.map((r, i) => (
                <tr key={i}>
                  {r.cells.map((c, j) => (
                    <td key={j} className={block.align[j] === PanelTable_Align.RIGHT ? "r" : ""}>{c}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      );
    default:
      return null;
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
