import { useState } from "react";
import {
  Commit as CommitRoot,
  CommitActions,
  CommitAuthor,
  CommitAuthorAvatar,
  CommitContent,
  CommitCopyButton,
  CommitFile,
  CommitFileAdditions,
  CommitFileChanges,
  CommitFileDeletions,
  CommitFileIcon,
  CommitFileInfo,
  CommitFilePath,
  CommitFiles,
  CommitFileStatus,
  CommitHash,
  CommitHeader,
  CommitInfo,
  CommitMessage,
  CommitMetadata,
  CommitSeparator,
  CommitTimestamp,
} from "./ai-elements/commit";
import type { Commit } from "@/lib/chat";

const initials = (name: string) =>
  name
    .split(/\s+/)
    .filter(Boolean)
    .slice(0, 2)
    .map((part) => part[0]!.toUpperCase())
    .join("") || "?";

/** AI Elements' Commit for one commit a command made: closed, its files inside. */
export function CommitCard({ commit }: { commit: Commit }) {
  const [open, setOpen] = useState(false);
  const files = commit.files ?? [];
  const date = commit.date ? new Date(commit.date) : null;
  // The whole commit's, when core counted them; else what is listed.
  const added = commit.added ?? files.reduce((sum, f) => sum + (f.added ?? 0), 0);
  const removed = commit.removed ?? files.reduce((sum, f) => sum + (f.removed ?? 0), 0);
  return (
    <CommitRoot className="commit-card" open={open} onOpenChange={setOpen}>
      <CommitHeader aria-label={`Commit ${commit.hash.slice(0, 7)}: ${commit.subject}`}>
        <CommitAuthor className="commit-card-author gap-3">
          {commit.author && <CommitAuthorAvatar initials={initials(commit.author)} title={commit.author} />}
          {/* A narrow column wraps the subject and the facts rather than widen. */}
          <CommitInfo className="min-w-0">
            <CommitMessage className="break-words">{commit.subject}</CommitMessage>
            <CommitMetadata className="flex-wrap gap-y-0.5">
              <CommitHash>{commit.hash.slice(0, 7)}</CommitHash>
              {commit.branch && (
                <>
                  <CommitSeparator />
                  <span className="commit-card-branch">{commit.branch}</span>
                </>
              )}
              {commit.author && (
                <>
                  <CommitSeparator />
                  <span>{commit.author}</span>
                </>
              )}
              {date && !Number.isNaN(date.getTime()) && (
                <>
                  <CommitSeparator />
                  <CommitTimestamp date={date} title={date.toLocaleString()} />
                </>
              )}
              {files.length > 0 && (
                <>
                  <CommitSeparator />
                  <span>
                    {files.length + (commit.files_omitted ?? 0)} file{files.length + (commit.files_omitted ?? 0) === 1 ? "" : "s"}
                  </span>
                  <CommitFileChanges>
                    <CommitFileAdditions count={added} />
                    <CommitFileDeletions count={removed} />
                  </CommitFileChanges>
                </>
              )}
            </CommitMetadata>
          </CommitInfo>
        </CommitAuthor>
        <CommitActions>
          <CommitCopyButton hash={commit.hash} aria-label="Copy commit hash" title="Copy commit hash" />
        </CommitActions>
      </CommitHeader>
      {(files.length > 0 || commit.body) && (
        <CommitContent>
          {commit.body && <p className="commit-card-body">{commit.body}</p>}
          <CommitFiles>
            {files.map((file) => (
              <CommitFile key={`${file.from ?? ""}>${file.path}`}>
                <CommitFileInfo>
                  <CommitFileStatus status={file.status} />
                  <CommitFileIcon />
                  <CommitFilePath title={file.from ? `${file.from} → ${file.path}` : file.path}>
                    {file.from ? `${file.from} → ${file.path}` : file.path}
                  </CommitFilePath>
                </CommitFileInfo>
                <CommitFileChanges>
                  {file.added === undefined && file.removed === undefined ? (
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
            {!!commit.files_omitted && (
              <p className="commit-card-more">{commit.files_omitted} more file{commit.files_omitted === 1 ? "" : "s"}</p>
            )}
          </CommitFiles>
        </CommitContent>
      )}
    </CommitRoot>
  );
}
