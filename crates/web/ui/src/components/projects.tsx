import { memo, useCallback, useEffect, useId, useRef, useState } from "react";
import {
  ChevronDown,
  ChevronUp,
  CornerDownRight,
  Ellipsis,
  LayoutGrid,
  PenLine,
  Pin,
  PinOff,
  Plus,
  Star,
} from "lucide-react";
import type { Chat } from "@/lib/chat";
import { ago, colorStyle, period, pinnedFirst, type Project } from "@/lib/projects";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "./ui/dropdown-menu";
import "./home-page.css";

type Look = Pick<Project, "name" | "color" | "icon">;

/** A project's colour and shape, in a rounded square. */
export function ProjectBadge({
  project,
  size = 16,
  className = "",
}: {
  project: Look;
  size?: number;
  className?: string;
}) {
  const Icon = project.icon;
  return (
    <i
      className={`project-badge ${className}`}
      style={colorStyle(project.color)}
      aria-hidden="true"
    >
      <Icon size={size} strokeWidth={2.2} />
    </i>
  );
}

/**
 * A project's star: starred projects come first, in the sidebar and on the
 * home page. Only this browser keeps it, so it is never disabled.
 */
export function StarButton({
  project,
  starred,
  onToggle,
  className = "",
}: {
  project: Pick<Project, "cwd" | "name">;
  starred: boolean;
  onToggle: (cwd: string) => void;
  className?: string;
}) {
  return (
    <button
      type="button"
      className={`star-button ${starred ? "starred" : ""} ${className}`}
      aria-pressed={starred}
      aria-label={`Star ${project.name}`}
      title={starred ? "Unstar project" : "Star project: list it first"}
      onClick={() => onToggle(project.cwd)}
    >
      <Star size={15} strokeWidth={2} fill={starred ? "currentColor" : "none"} />
    </button>
  );
}

/**
 * Projects shown before "all": with All, three full rows. A host with thirty
 * projects must not push its conversations away; the starred ones, though,
 * always show.
 */
const SHOWN = 5;

/** One tile per project, to pick it in a click: its colour, shape, name. */
export function ProjectTiles({
  projects,
  selected,
  total,
  disabled,
  onSelect,
}: {
  projects: Project[];
  selected: string | null;
  total: number;
  disabled: boolean;
  onSelect: (cwd: string | null) => void;
}) {
  const [open, setOpen] = useState(
    () => localStorage.getItem("bruh-projects-open") === "1",
  );
  const grid = useRef<HTMLDivElement>(null);
  const gridId = useId();
  const toggle = () => {
    localStorage.setItem("bruh-projects-open", open ? "0" : "1");
    setOpen(!open);
  };
  const first = Math.max(SHOWN, projects.filter((p) => p.starred).length);
  const folded = projects.length > first;
  let shown = open || !folded ? projects : projects.slice(0, first);
  // The selected one stays in view, even when it is not a busy one: in place
  // of the last, so that picking a project never changes how many tiles, or
  // rows of them, there are. Nothing around them may move for a click.
  const chosen = projects.find((p) => p.cwd === selected);
  if (chosen && !shown.includes(chosen)) shown = [...shown.slice(0, -1), chosen];
  // An opened list scrolls: when it opens, or first shows, its selected tile
  // is brought into view. Never because of a click on one: what was clicked is
  // where it is, and a list that moves under the pointer is not one to trust.
  useEffect(() => {
    const list = grid.current;
    const tile = list?.querySelector<HTMLElement>(".tile.selected");
    if (!list || !tile || list.scrollHeight <= list.clientHeight) return;
    if (tile.offsetTop < list.scrollTop) list.scrollTop = tile.offsetTop;
    else if (tile.offsetTop + tile.offsetHeight > list.scrollTop + list.clientHeight)
      list.scrollTop = tile.offsetTop + tile.offsetHeight - list.clientHeight;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);
  return (
    <section className="project-tiles" aria-label="Projects">
      {folded ? (
        <button
          className="history-heading tiles-toggle"
          aria-expanded={open}
          aria-controls={gridId}
          title={open ? "Show fewer projects" : `Show all ${projects.length} projects`}
          onClick={toggle}
        >
          <span>Projects</span>
          <span className="count">
            {projects.length}
            {open ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
          </span>
        </button>
      ) : (
        <div className="history-heading">
          <span>Projects</span>
          <span className="count">{projects.length || ""}</span>
        </div>
      )}
      <div id={gridId} ref={grid} className={`tile-grid ${open ? "open" : ""}`}>
        <button
          className={`tile tile-all ${selected ? "" : "selected"}`}
          aria-pressed={!selected}
          disabled={disabled}
          onClick={() => onSelect(null)}
          title="Every conversation"
        >
          <i className="project-badge" aria-hidden="true">
            <LayoutGrid size={12} strokeWidth={2.2} />
          </i>
          <span>All</span>
          <small>{total}</small>
        </button>
        {shown.map((p) => (
          <button
            key={p.cwd}
            className={`tile ${p.cwd === selected ? "selected" : ""}`}
            style={colorStyle(p.color)}
            aria-pressed={p.cwd === selected}
            disabled={disabled}
            onClick={() => onSelect(p.cwd)}
            title={p.cwd}
          >
            <ProjectBadge project={p} size={12} />
            <span>{p.name}</span>
            {p.starred && (
              <>
                <Star className="tile-star" size={11} fill="currentColor" aria-hidden="true" />
                <span className="sr-only">, starred</span>
              </>
            )}
            <small>{p.chats.length || ""}</small>
          </button>
        ))}
      </div>
    </section>
  );
}

/**
 * A conversation's pin: pinned conversations come first, in the sidebar and on
 * their project's page. Only this browser keeps it, so it is never disabled.
 */
function PinButton({
  chat,
  pinned,
  onPin,
  tabbable = true,
  className,
}: {
  chat: Chat;
  pinned: boolean;
  onPin: (id: string) => void;
  tabbable?: boolean;
  className: string;
}) {
  return (
    <button
      type="button"
      className={`${className} ${pinned ? "pinned" : ""}`}
      aria-pressed={pinned}
      aria-label={`Pin ${chat.title}`}
      title={pinned ? "Unpin" : "Pin to the top"}
      tabIndex={tabbable ? 0 : -1}
      onClick={() => onPin(chat.id)}
    >
      <Pin size={13} strokeWidth={2} fill={pinned ? "currentColor" : "none"} />
    </button>
  );
}

/** The heading pinned conversations are listed under, above the periods. */
const PINNED = "Pinned";

/** Rows rendered at first, and how many more each time the end comes near. */
const FIRST_ROWS = 60;
const MORE_ROWS = 150;

/**
 * Conversations under Today, Yesterday, …; each in its project's colours.
 * The pinned come first, under a heading of their own.
 *
 * A host can have a thousand conversations. Rows are rendered as the list is
 * scrolled toward its end rather than all at once, and the list and each row
 * are memoized: nothing in it changes while a response streams.
 *
 * One row at a time takes Tab (the one last used, else the open one, else the
 * first); the sidebar moves between rows with the arrow keys. A thousand
 * rows are not a thousand tab stops.
 */
export const ChatList = memo(function ChatList({
  chats,
  current,
  projectOf,
  showProject,
  disabled,
  pinned,
  onOpen,
  onRename,
  onPin,
}: {
  chats: Chat[];
  current: string | null;
  projectOf: (chat: Chat) => Look;
  showProject: boolean;
  disabled: boolean;
  /** Pinned conversations, by ID. */
  pinned: ReadonlySet<string>;
  onOpen: (id: string) => void;
  onRename: (chat: Chat) => void;
  onPin: (id: string) => void;
}) {
  chats = pinnedFirst(chats, pinned);
  const [limit, setLimit] = useState(FIRST_ROWS);
  const [active, setActive] = useState<string | null>(null);
  const more = useRef<HTMLDivElement>(null);
  const hidden = chats.length > limit;
  useEffect(() => {
    const sentinel = more.current;
    if (!hidden || !sentinel) return;
    if (typeof IntersectionObserver === "undefined") {
      setLimit(Infinity);
      return;
    }
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting))
          setLimit((limit) => limit + MORE_ROWS);
      },
      { root: sentinel.closest(".chat-list"), rootMargin: "600px 0px" },
    );
    observer.observe(sentinel);
    return () => observer.disconnect();
  }, [hidden, limit]);
  const activate = useCallback((id: string) => setActive(id), []);
  const rendered = hidden ? chats.slice(0, limit) : chats;
  const tabbable = (
    rendered.find((c) => c.id === active) ??
    rendered.find((c) => c.id === current) ??
    rendered[0]
  )?.id;
  const now = new Date();
  const nowMs = now.getTime();
  const groups: [string, Chat[]][] = [];
  for (const chat of rendered) {
    const name = pinned.has(chat.id) ? PINNED : period(chat.activity, now);
    const last = groups.at(-1);
    if (last?.[0] === name) last[1].push(chat);
    else groups.push([name, [chat]]);
  }
  return (
    <>
      {groups.map(([name, list]) => (
        <div className="chat-group" key={name}>
          <div className="chat-period">{name}</div>
          {list.map((c) => (
            <ChatRow
              key={c.id}
              chat={c}
              selected={current === c.id}
              tabbable={tabbable === c.id}
              project={projectOf(c)}
              showProject={showProject}
              disabled={disabled}
              pinned={pinned.has(c.id)}
              age={ago(c.activity, nowMs)}
              onOpen={onOpen}
              onActivate={activate}
              onRename={onRename}
              onPin={onPin}
            />
          ))}
        </div>
      ))}
      {hidden && <div ref={more} className="chat-list-more" aria-hidden="true" />}
    </>
  );
});

type RowProps = {
  chat: Chat;
  selected: boolean;
  /** The one row Tab reaches. */
  tabbable: boolean;
  project: Look;
  showProject: boolean;
  disabled: boolean;
  pinned: boolean;
  age: string;
  onOpen: (id: string) => void;
  /** Focus came to this row. */
  onActivate: (id: string) => void;
  onRename: (chat: Chat) => void;
  onPin: (id: string) => void;
};

const ChatRow = memo(
  function ChatRow({
    chat: c,
    selected,
    tabbable,
    project,
    showProject,
    disabled,
    pinned,
    age,
    onOpen,
    onActivate,
    onRename,
    onPin,
  }: RowProps) {
    return (
      <div
        className={`chat-row ${selected ? "selected" : ""}`}
        style={colorStyle(project.color)}
        onFocus={() => onActivate(c.id)}
      >
        <button
          className="chat-select"
          disabled={disabled}
          tabIndex={tabbable ? 0 : -1}
          aria-current={selected ? "true" : undefined}
          onClick={() => onOpen(c.id)}
          title={`${project.name} · ${c.title}`}
        >
          <ProjectBadge project={project} size={12} />
          <span className="chat-title">{c.title}</span>
          {/* The badge says it to the eye; the tooltip and this to the rest. */}
          {showProject && <span className="sr-only">, {project.name}</span>}
          <span className="chat-age">{age}</span>
        </button>
        <PinButton chat={c} pinned={pinned} onPin={onPin} tabbable={tabbable} className="chat-pin icon-button" />
        <RowMenu chat={c} tabbable={tabbable} pinned={pinned} onRename={onRename} onPin={onPin} />
      </div>
    );
  },
  // A project's look is its name, colour and shape; the object holding them is
  // rebuilt whenever any conversation changes, and must not redraw every row.
  (a, b) =>
    a.chat === b.chat &&
    a.selected === b.selected &&
    a.tabbable === b.tabbable &&
    a.showProject === b.showProject &&
    a.disabled === b.disabled &&
    a.pinned === b.pinned &&
    a.age === b.age &&
    a.onOpen === b.onOpen &&
    a.onActivate === b.onActivate &&
    a.onRename === b.onRename &&
    a.onPin === b.onPin &&
    a.project.name === b.project.name &&
    a.project.color === b.project.color &&
    a.project.icon === b.project.icon,
);

/**
 * A row's options. The menu is a plain button until first used: a thousand
 * idle dropdowns, each with its own popper, scopes and presence, cost more
 * than the whole rest of the sidebar.
 */
function RowMenu({
  chat,
  tabbable,
  pinned,
  onRename,
  onPin,
}: {
  chat: Chat;
  tabbable: boolean;
  pinned: boolean;
  onRename: (chat: Chat) => void;
  onPin: (id: string) => void;
}) {
  const [armed, setArmed] = useState(false);
  const trigger = (
    <button
      className="chat-menu icon-button"
      aria-label={`Options for ${chat.title}`}
      tabIndex={tabbable ? 0 : -1}
      {...(armed
        ? {}
        : {
            "aria-haspopup": "menu" as const,
            onPointerDown: (e: React.PointerEvent) => {
              if (e.button === 0 && !e.ctrlKey) setArmed(true);
            },
            onKeyDown: (e: React.KeyboardEvent) => {
              if (["Enter", " ", "ArrowDown"].includes(e.key)) {
                e.preventDefault();
                setArmed(true);
              }
            },
          })}
    >
      <Ellipsis size={16} />
    </button>
  );
  if (!armed) return trigger;
  return (
    <DropdownMenu defaultOpen>
      <DropdownMenuTrigger asChild>{trigger}</DropdownMenuTrigger>
      <DropdownMenuContent align="end" collisionPadding={12}>
        <DropdownMenuItem onClick={() => onRename(chat)}>
          <PenLine size={15} />
          Rename conversation
        </DropdownMenuItem>
        <DropdownMenuItem onClick={() => onPin(chat.id)}>
          {pinned ? <PinOff size={15} /> : <Pin size={15} />}
          {pinned ? "Unpin conversation" : "Pin conversation"}
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/** "3h", and on hover the time it stands for. */
function Age({ at, now }: { at: number; now: number }) {
  if (!at) return null;
  return <small title={new Date(at).toLocaleString()}>{ago(at, now)}</small>;
}

/** Projects the home page shows before "Show all". */
const FIRST_PROJECTS = 6;

/**
 * The home page's projects, one card each. The head starts a conversation
 * there; the row below picks up the latest one again.
 */
export function ProjectBoard({
  projects,
  disabled,
  onSelect,
  onOpen,
  onStar,
}: {
  projects: Project[];
  disabled: boolean;
  onSelect: (cwd: string) => void;
  onOpen: (id: string) => void;
  onStar: (cwd: string) => void;
}) {
  const [all, setAll] = useState(false);
  const now = Date.now();
  // The starred lead and always show.
  const first = Math.max(FIRST_PROJECTS, projects.filter((p) => p.starred).length);
  // Hiding one or two projects would cost a click and save nothing.
  const folds = projects.length > first + 2;
  const shown = folds && !all ? projects.slice(0, first) : projects;
  return (
    <>
      <ul className="board">
        {shown.map((p) => {
          const latest = p.chats[0];
          return (
            <li className="board-tile" key={p.cwd} style={colorStyle(p.color)}>
              <div className="board-top">
                <button
                  className="board-head"
                  disabled={disabled}
                  onClick={() => onSelect(p.cwd)}
                  title={p.cwd}
                  aria-label={`New conversation in ${p.name}`}
                >
                  <ProjectBadge project={p} size={19} className="board-badge" />
                  <span className="board-name">
                    <strong>{p.name}</strong>
                    <small>
                      {p.chats.length
                        ? `${p.chats.length} conversation${p.chats.length === 1 ? "" : "s"}`
                        : "No conversations yet"}
                    </small>
                  </span>
                  <span className="board-add" aria-hidden="true">
                    <Plus size={15} />
                  </span>
                </button>
                <StarButton project={p} starred={p.starred} onToggle={onStar} className="board-star" />
              </div>
              {latest && (
                <button
                  className="board-latest"
                  disabled={disabled}
                  onClick={() => onOpen(latest.id)}
                  aria-label={`Resume ${latest.title}`}
                >
                  <CornerDownRight size={14} aria-hidden="true" />
                  <span>{latest.title}</span>
                  <Age at={latest.activity} now={now} />
                </button>
              )}
            </li>
          );
        })}
      </ul>
      {folds && (
        <button className="board-more" aria-expanded={all} onClick={() => setAll(!all)}>
          {all ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
          {all ? "Show fewer projects" : `Show all ${projects.length} projects`}
        </button>
      )}
    </>
  );
}

/** How many of its conversations a project's page lists before "Show all". */
const FIRST_CHATS = 12;

/**
 * A project's page: its conversations, the pinned first and then the latest,
 * to pick one up again. The pinned always show.
 */
export function ProjectChats({
  project,
  chats,
  projectOf,
  disabled,
  pinned = NONE,
  onOpen,
  onPin,
}: {
  project: Look;
  chats: Chat[];
  projectOf: (chat: Chat) => Look;
  disabled: boolean;
  pinned?: ReadonlySet<string>;
  onOpen: (id: string) => void;
  onPin?: (id: string) => void;
}) {
  const [all, setAll] = useState(false);
  chats = pinnedFirst(chats, pinned);
  const first = Math.max(FIRST_CHATS, chats.filter((c) => pinned.has(c.id)).length);
  return (
    <section aria-label={`Conversations in ${project.name}`}>
      <h2 className="home-heading">
        Conversations in {project.name} <span>{chats.length || ""}</span>
      </h2>
      <RecentChats
        chats={all ? chats : chats.slice(0, first)}
        projectOf={projectOf}
        showProject={false}
        disabled={disabled}
        pinned={pinned}
        onOpen={onOpen}
        onPin={onPin}
      />
      {chats.length > first && (
        <button className="board-more" aria-expanded={all} onClick={() => setAll(!all)}>
          {all ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
          {all ? "Show fewer conversations" : `Show all ${chats.length} conversations`}
        </button>
      )}
    </section>
  );
}

const NONE: ReadonlySet<string> = new Set();

/** A project's recent conversations, as rows to pick up again; with `onPin`, each with its pin. */
export function RecentChats({
  chats,
  projectOf,
  showProject,
  disabled,
  pinned = NONE,
  onOpen,
  onPin,
}: {
  chats: Chat[];
  projectOf: (chat: Chat) => Look;
  showProject: boolean;
  disabled: boolean;
  pinned?: ReadonlySet<string>;
  onOpen: (id: string) => void;
  onPin?: (id: string) => void;
}) {
  const now = Date.now();
  if (!chats.length) return <p className="recent-empty">No conversations yet.</p>;
  return (
    <ul className="recent-list">
      {chats.map((c) => {
        const project = projectOf(c);
        return (
          <li key={c.id} style={colorStyle(project.color)}>
            <button
              className="recent-row"
              disabled={disabled}
              onClick={() => onOpen(c.id)}
              title={c.title}
            >
              {showProject && <ProjectBadge project={project} size={13} />}
              <span className="recent-title">{c.title}</span>
              {showProject && <b>{project.name}</b>}
              <Age at={c.activity} now={now} />
            </button>
            {onPin && (
              <PinButton chat={c} pinned={pinned.has(c.id)} onPin={onPin} className="recent-pin" />
            )}
          </li>
        );
      })}
    </ul>
  );
}
