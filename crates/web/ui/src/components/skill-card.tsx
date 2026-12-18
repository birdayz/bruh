import { BookOpenTextIcon, ChevronDownIcon } from "lucide-react";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import type { SkillLoad } from "@/lib/chat";

const size = (bytes: number) =>
  bytes < 1024 ? `${bytes} B` : `${(bytes / 1024).toFixed(bytes < 10 * 1024 ? 1 : 0)} KB`;

/** The home directory as `~`, from a path the host gave. */
const home = (path: string) => path.replace(/^\/(?:home|Users)\/[^/]+(?=\/|$)/, "~");

/**
 * A skill a call loaded: the snapshot the conversation now retains. Closed:
 * its name, revision, size and directory. Open: what it is for, its source
 * and the instructions retained (the first of them, when long).
 */
export function SkillCard({ skill }: { skill: SkillLoad }) {
  const shown = new TextEncoder().encode(skill.instructions).length;
  const more = Math.max(0, skill.size - shown);
  return (
    <Collapsible className="skill-card">
      <CollapsibleTrigger className="skill-card-header" aria-label={`Skill loaded: ${skill.name}`}>
        <span className="skill-card-icon" aria-hidden><BookOpenTextIcon size={14} /></span>
        <span className="skill-card-summary">
          <span className="skill-card-label">Skill loaded</span>
          <span className="skill-card-name">{skill.name}</span>
          <code className="skill-card-revision" title={`SHA-256 ${skill.revision}`}>{skill.revision.slice(0, 7)}</code>
          <span className="skill-card-size">{size(skill.size)}</span>
          <span className="skill-card-directory" title={skill.directory}>{home(skill.directory)}</span>
        </span>
        <ChevronDownIcon className="skill-card-chevron" size={14} aria-hidden />
      </CollapsibleTrigger>
      <CollapsibleContent className="skill-card-content">
        {skill.description && <p className="skill-card-description">{skill.description}</p>}
        <p className="skill-card-source">source <code>{skill.id}</code></p>
        {skill.instructions && <pre className="skill-card-instructions">{skill.instructions}</pre>}
        {more > 0 && <p className="skill-card-more">{size(more)} more retained, not shown</p>}
      </CollapsibleContent>
    </Collapsible>
  );
}
