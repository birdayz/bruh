import { House, Moon, PanelLeft, Sun, X } from "lucide-react";
import type { McpServer } from "@/gen/bruh/web/v1/web_pb";
import type { Project } from "@/lib/projects";
import { DiagnosticMessage } from "./diagnostic-message";
import { HomeStatus } from "./home-status";
import { ProjectBoard } from "./projects";
import { ProjectSchedules } from "./project-schedules";

/**
 * The home page, at `/`: the host at a glance — its providers, its MCP
 * servers and its projects — with no conversation open. A project's own page
 * is a new conversation there.
 */
export function HomePage({
  inert,
  sidebar,
  onOpenSidebar,
  theme,
  onToggleTheme,
  cwd,
  mcp,
  projects,
  disabled,
  onSelectProject,
  onOpen,
  error,
  onDismissError,
}: {
  inert: boolean;
  /** Whether the sidebar shows; if not, the top bar offers to open it. */
  sidebar: boolean;
  onOpenSidebar: () => void;
  theme: string;
  onToggleTheme: () => void;
  /** Where the server works. */
  cwd: string;
  mcp: McpServer[] | null;
  projects: Project[];
  disabled: boolean;
  onSelectProject: (cwd: string) => void;
  onOpen: (id: string) => void;
  /** Why the last thing asked of it failed, such as starting a conversation. */
  error: string | null;
  onDismissError: () => void;
}) {
  return (
    <main className="main-panel home-panel" inert={inert}>
      <header className="topbar">
        <div className="topbar-left">
          {!sidebar && (
            <button className="icon-button" onClick={onOpenSidebar} aria-label="Open sidebar">
              <PanelLeft size={19} />
            </button>
          )}
          <span className="topbar-title">Home</span>
        </div>
        <div className="topbar-actions">
          <button
            className="icon-button"
            onClick={onToggleTheme}
            aria-label={`Use ${theme === "dark" ? "light" : "dark"} theme`}
          >
            {theme === "dark" ? <Sun size={16} /> : <Moon size={16} />}
          </button>
        </div>
      </header>
      <div className="welcome-scroll">
        <section className="welcome home-page">
          <header className="project-hero">
            <span className="project-badge large" aria-hidden="true">
              <House size={30} strokeWidth={2.2} />
            </span>
            <div>
              <div className="hero-eyebrow">Home</div>
              <h1>Your host at a glance</h1>
              <code title={cwd}>{cwd}</code>
            </div>
          </header>
          <HomeStatus mcp={mcp} />
          <div className="board-heading">
            Your projects <span>{projects.length || ""}</span>
          </div>
          <ProjectBoard
            projects={projects}
            disabled={disabled}
            onSelect={onSelectProject}
            onOpen={onOpen}
          />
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
