import { useId, useState } from "react";
import { Plus, X } from "lucide-react";
import type { McpServer, McpSettings } from "@/gen/bruh/web/v1/web_pb";
import { colorStyle, type Project } from "@/lib/projects";
import { inBar } from "@/lib/in-bar";
import { DiagnosticMessage } from "./diagnostic-message";
import { HomeStatus } from "./home-status";
import { Landscape } from "./landscape";
import { ProjectBadge, ProjectBoard, StarButton } from "./projects";
import { ProjectSchedules } from "./project-schedules";
import { ProviderSetup } from "./provider-setup";
import "./home-page.css";

/**
 * The home page, at `/`: the workspace at a glance, with no conversation
 * open. Its projects come first, to start or resume work in one click; the
 * host's providers and MCP servers follow. A project's own page is a new
 * conversation there.
 */
export function HomePage({
  bar,
  inert,
  sidebar,
  cwd,
  mcp,
  mcpSettings,
  projects,
  chosen,
  disabled,
  onSelectProject,
  onStar,
  onNewChat,
  onOpen,
  onSetUp,
  setupRevision,
  onFirstSetup,
  noConversations,
  error,
  onDismissError,
}: {
  /** The app bar, where its heading goes; inline without one. */
  bar?: HTMLElement | null;
  inert: boolean;
  /** Whether the sidebar shows; if not, the heading offers a new conversation. */
  sidebar: boolean;
  /** Where the server works. */
  cwd: string;
  mcp: McpServer[] | null;
  /** What every MCP server shares, where the host says. */
  mcpSettings?: McpSettings;
  projects: Project[];
  /** The picked project, where a new conversation starts. */
  chosen?: Pick<Project, "name"> | null;
  disabled: boolean;
  onSelectProject: (cwd: string) => void;
  /** Star a project, or unstar it. */
  onStar: (cwd: string) => void;
  /** A new conversation in the picked project. */
  onNewChat: () => void;
  onOpen: (id: string) => void;
  onSetUp?: () => void;
  setupRevision?: number;
  onFirstSetup?: (summary: string) => void;
  /** The conversation list has arrived and is empty. */
  noConversations?: boolean;
  /** Why the last thing asked of it failed, such as starting a conversation. */
  error: string | null;
  onDismissError: () => void;
}) {
  const projectsId = useId();
  const [unready, setUnready] = useState(false);
  const firstStart = noConversations && unready && onFirstSetup;
  return (
    <main className="main-panel home-panel" inert={inert}>
      {inBar(bar, <header className="topbar home-topbar">
        <div className="topbar-left">
          <span className="topbar-title">Home</span>
        </div>
        {!sidebar && (
          <button className="home-new-chat" onClick={onNewChat} disabled={disabled}>
            <Plus size={15} aria-hidden="true" />
            <span>
              New conversation
              {chosen && <em> in {chosen.name}</em>}
            </span>
          </button>
        )}
      </header>)}
      <div className="welcome-scroll">
        <section className="welcome home-page">
          <header className="home-hero">
            <div className="home-hero-text">
              <h1>Workspace</h1>
              <DirectoryPath path={cwd} />
            </div>
            <Landscape className="home-hero-art" />
          </header>
          {firstStart ? (
            <section className="setup-first" aria-labelledby={projectsId}>
              <h2 id={projectsId} className="home-heading">Set up a provider</h2>
              <p>Choose the default for new conversations.</p>
              <ProviderSetup onSaved={onFirstSetup} />
            </section>
          ) : (
            <section aria-labelledby={projectsId}>
              <h2 id={projectsId} className="home-heading">
                Your projects <span>{projects.length || ""}</span>
              </h2>
              <ProjectBoard
                projects={projects}
                disabled={disabled}
                onSelect={onSelectProject}
                onOpen={onOpen}
                onStar={onStar}
              />
            </section>
          )}
          <HomeStatus mcp={mcp} mcpSettings={mcpSettings} onSetUp={firstStart ? undefined : onSetUp}
            setupRevision={setupRevision} onDefaultUnavailable={setUnready} />
          <ProjectSchedules onOpen={onOpen} />
        </section>
      </div>
      {error && (
        <div className="error-toast" role="alert">
          <DiagnosticMessage message={error} />
          <button className="icon-button" aria-label="Dismiss error" onClick={onDismissError}>
            <X size={16} />
          </button>
        </div>
      )}
    </main>
  );
}

/**
 * The header of a project's start page: which project, where it lives and,
 * given `onStar`, its star.
 */
export function ProjectHero({
  project,
  starred = false,
  onStar,
}: {
  project: Pick<Project, "cwd" | "name" | "color" | "icon">;
  starred?: boolean;
  onStar?: (cwd: string) => void;
}) {
  return (
    <header className="project-hero" style={colorStyle(project.color)}>
      <ProjectBadge project={project} size={22} className="large" />
      <div className="project-hero-text">
        <h1>{project.name}</h1>
        <DirectoryPath path={project.cwd} />
      </div>
      {onStar && (
        <StarButton project={project} starred={starred} onToggle={onStar} className="hero-star" />
      )}
    </header>
  );
}

/**
 * A directory: its parents quiet, its own name strong. When there is not
 * room for all of it the parents give way first, never the name.
 */
function DirectoryPath({ path }: { path: string }) {
  if (!path) return null;
  const trimmed = path.replace(/\/+$/, "");
  const cut = trimmed.lastIndexOf("/") + 1;
  return (
    <code className="hero-path" title={path}>
      <span className="hero-path-dir">{trimmed.slice(0, cut)}</span>
      <span className="hero-path-leaf">{trimmed.slice(cut) || path}</span>
    </code>
  );
}
