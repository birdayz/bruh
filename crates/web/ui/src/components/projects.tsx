import { memo, useEffect, useRef, useState } from "react";
import {
  ChevronDown,
  ChevronUp,
  Ellipsis,
  LayoutGrid,
  MessageCircle,
  PenLine,
} from "lucide-react";
import type { Chat } from "@/lib/chat";
import { ago, colorStyle, period, type Project } from "@/lib/projects";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "./ui/dropdown-menu";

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
    <span
      className={`project-badge ${className}`}
      style={colorStyle(project.color)}
      aria-hidden="true"
    >
      <Icon size={size} strokeWidth={2.2} />
    </span>
  );
}

/** How many tiles the sidebar shows before "more". */
const SHOWN = 7;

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
  const toggle = () => {
    localStorage.setItem("bruh-projects-open", open ? "0" : "1");
    setOpen(!open);
  };
  let shown = open ? projects : projects.slice(0, SHOWN);
  // The selected one stays in view, even when it is not a busy one.
  const chosen = projects.find((p) => p.cwd === selected);
  if (chosen && !shown.includes(chosen)) shown = [...shown, chosen];
  return (
    <section className="project-tiles" aria-label="Projects">
      <div className="history-heading">
        PROJECTS <span>{projects.length || ""}</span>
      </div>
      <div className="tile-grid">
        <button
          className={`tile tile-all ${selected ? "" : "selected"}`}
          aria-pressed={!selected}
          disabled={disabled}
          onClick={() => onSelect(null)}
          title="Every conversation"
        >
          <LayoutGrid size={16} strokeWidth={2.2} />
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
            <p.icon size={16} strokeWidth={2.2} />
            <span>{p.name}</span>
            <small>{p.chats.length || ""}</small>
          </button>
        ))}
      </div>
      {projects.length > SHOWN && (
        <button className="tiles-more" onClick={toggle}>
          {open ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
          {open ? "Fewer projects" : `All ${projects.length} projects`}
        </button>
      )}
    </section>
  );
}

/** Rows rendered at first, and how many more each time the end comes near. */
const FIRST_ROWS = 60;
const MORE_ROWS = 150;

/**
 * Conversations under Today, Yesterday, …; each in its project's colours.
 *
 * A host can have a thousand conversations. Rows are rendered as the list is
 * scrolled toward its end rather than all at once, and the list and each row
 * are memoized: nothing in it changes while a response streams.
 */
export const ChatList = memo(function ChatList({
  chats,
  current,
  projectOf,
  showProject,
  disabled,
  onOpen,
  onRename,
}: {
  chats: Chat[];
  current: string | null;
  projectOf: (chat: Chat) => Look;
  showProject: boolean;
  disabled: boolean;
  onOpen: (id: string) => void;
  onRename: (chat: Chat) => void;
}) {
  const [limit, setLimit] = useState(FIRST_ROWS);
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
  const now = new Date();
  const nowMs = now.getTime();
  const groups: [string, Chat[]][] = [];
  for (const chat of hidden ? chats.slice(0, limit) : chats) {
    const name = period(chat.activity, now);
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
              project={projectOf(c)}
              showProject={showProject}
              disabled={disabled}
              age={ago(c.activity, nowMs)}
              onOpen={onOpen}
              onRename={onRename}
            />
          ))}
        </div>
      ))}
      {hidden && <div ref={more} className="chat-list-more" aria-hidden="true" />}
    </>
  );
});

const ChatRow = memo(function ChatRow({
  chat: c,
  selected,
  project,
  showProject,
  disabled,
  age,
  onOpen,
  onRename,
}: {
  chat: Chat;
  selected: boolean;
  project: Look;
  showProject: boolean;
  disabled: boolean;
  age: string;
  onOpen: (id: string) => void;
  onRename: (chat: Chat) => void;
}) {
  return (
    <div
      className={`chat-row ${selected ? "selected" : ""}`}
      style={colorStyle(project.color)}
    >
      <button
        className="chat-select"
        disabled={disabled}
        onClick={() => onOpen(c.id)}
        title={`${project.name} · ${c.title}`}
      >
        <ProjectBadge project={project} size={13} />
        <span className="chat-text">
          <span className="chat-title">{c.title}</span>
          <span className="chat-meta">
            {showProject && <b>{project.name}</b>}
            {age}
          </span>
        </span>
      </button>
      <RowMenu chat={c} onRename={onRename} />
    </div>
  );
});

/**
 * A row's options. The menu is a plain button until first used: a thousand
 * idle dropdowns, each with its own popper, scopes and presence, cost more
 * than the whole rest of the sidebar.
 */
function RowMenu({ chat, onRename }: { chat: Chat; onRename: (chat: Chat) => void }) {
  const [armed, setArmed] = useState(false);
  const trigger = (
    <button
      className="chat-menu icon-button"
      aria-label={`Options for ${chat.title}`}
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
      <Ellipsis size={17} />
    </button>
  );
  if (!armed) return trigger;
  return (
    <DropdownMenu defaultOpen>
      <DropdownMenuTrigger asChild>{trigger}</DropdownMenuTrigger>
      <DropdownMenuContent align="start">
        <DropdownMenuItem onClick={() => onRename(chat)}>
          <PenLine size={15} />
          Rename conversation
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/** The big tiles of the start page: every project, with its latest chat. */
export function ProjectBoard({
  projects,
  disabled,
  onSelect,
  onOpen,
}: {
  projects: Project[];
  disabled: boolean;
  onSelect: (cwd: string) => void;
  onOpen: (id: string) => void;
}) {
  const now = Date.now();
  return (
    <div className="board">
      {projects.map((p) => {
        const latest = p.chats[0];
        return (
          <div className="board-tile" key={p.cwd} style={colorStyle(p.color)}>
            <button
              className="board-head"
              disabled={disabled}
              onClick={() => onSelect(p.cwd)}
              title={p.cwd}
            >
              <p.icon size={26} strokeWidth={2.1} />
              <strong>{p.name}</strong>
              <small>
                {p.chats.length
                  ? `${p.chats.length} conversation${p.chats.length === 1 ? "" : "s"}`
                  : "No conversations yet"}
              </small>
            </button>
            {latest ? (
              <button
                className="board-latest"
                disabled={disabled}
                onClick={() => onOpen(latest.id)}
              >
                <span>{latest.title}</span>
                <small>{ago(latest.activity, now)}</small>
              </button>
            ) : (
              <span className="board-latest empty">Start the first one</span>
            )}
          </div>
        );
      })}
    </div>
  );
}

/** How many of its conversations a project's page lists before "All". */
const FIRST_CHATS = 12;

/** A project's page: its conversations, the latest first, to pick one up again. */
export function ProjectChats({
  project,
  chats,
  projectOf,
  disabled,
  onOpen,
}: {
  project: Look;
  chats: Chat[];
  projectOf: (chat: Chat) => Look;
  disabled: boolean;
  onOpen: (id: string) => void;
}) {
  const [all, setAll] = useState(false);
  return (
    <section aria-label={`Conversations in ${project.name}`}>
      <div className="board-heading">
        Conversations in {project.name} <span>{chats.length || ""}</span>
      </div>
      <RecentChats
        chats={all ? chats : chats.slice(0, FIRST_CHATS)}
        projectOf={projectOf}
        showProject={false}
        disabled={disabled}
        onOpen={onOpen}
      />
      {chats.length > FIRST_CHATS && (
        <button className="tiles-more" onClick={() => setAll(!all)}>
          {all ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
          {all ? "Fewer conversations" : `All ${chats.length} conversations`}
        </button>
      )}
    </section>
  );
}

/** A project's recent conversations, as cards to pick up again. */
export function RecentChats({
  chats,
  projectOf,
  showProject,
  disabled,
  onOpen,
}: {
  chats: Chat[];
  projectOf: (chat: Chat) => Look;
  showProject: boolean;
  disabled: boolean;
  onOpen: (id: string) => void;
}) {
  const now = Date.now();
  if (!chats.length)
    return (
      <div className="recent-empty">
        <MessageCircle size={18} />
        Nothing here yet. What you start above is the first.
      </div>
    );
  return (
    <div className="recent-list">
      {chats.map((c) => {
        const project = projectOf(c);
        return (
          <button
            key={c.id}
            className="recent-row"
            style={colorStyle(project.color)}
            disabled={disabled}
            onClick={() => onOpen(c.id)}
          >
            <ProjectBadge project={project} size={15} />
            <span className="recent-title">{c.title}</span>
            {showProject && <b>{project.name}</b>}
            <small>{ago(c.activity, now)}</small>
          </button>
        );
      })}
    </div>
  );
}
