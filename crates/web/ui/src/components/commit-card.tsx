import { useState } from "react";
import { ArrowUp } from "lucide-react";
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
import { CommitFile_Status, type CommitFile as CommitFileMessage } from "@/gen/bruh/web/v1/effects_pb";
import type { Commit, Push } from "@/lib/chat";

/** A file's status as the card names it; an unknown one reads as modified. */
export const fileStatus = (status: CommitFile_Status) => ({
  [CommitFile_Status.ADDED]: "added",
  [CommitFile_Status.DELETED]: "deleted",
  [CommitFile_Status.RENAMED]: "renamed",
  [CommitFile_Status.COPIED]: "copied",
} as const)[status as number] ?? "modified";

/** No line counts: git called it binary. */
export const isBinary = (file: CommitFileMessage) => file.added === undefined && file.removed === undefined;

const initials = (name: string) =>
  name
    .split(/\s+/)
    .filter(Boolean)
    .slice(0, 2)
    .map((part) => part[0]!.toUpperCase())
    .join("") || "?";

/**
 * AI Elements' Commit for one commit a command made: closed, its files inside.
 * `pushedTo` (`origin/main`) when a push in the conversation sent it.
 */
export function CommitCard({ commit, pushedTo }: { commit: Commit; pushedTo?: string }) {
  const [open, setOpen] = useState(false);
  const files = commit.files;
  const date = commit.date ? new Date(commit.date) : null;
  // Over every file, listed or not.
  const { added, removed, filesOmitted: omitted } = commit;
  const fileCount = files.length + omitted;
  return (
    <CommitRoot className="commit-card" data-pushed={pushedTo ? "" : undefined} open={open} onOpenChange={setOpen}>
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
              {pushedTo && (
                <>
                  <CommitSeparator />
                  <span className="commit-card-pushed" title={`Pushed to ${pushedTo}`}>
                    <ArrowUp size={12} aria-hidden />
                    {pushedTo}
                  </span>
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
              {fileCount > 0 && (
                <>
                  <CommitSeparator />
                  <span>
                    {fileCount} file{fileCount === 1 ? "" : "s"}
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
      {(fileCount > 0 || commit.body) && (
        <CommitContent>
          {commit.body && <p className="commit-card-body">{commit.body}</p>}
          <CommitFiles>
            {files.map((file) => (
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
            {omitted > 0 && (
              <p className="commit-card-more">{omitted} {files.length ? "more " : ""}file{omitted === 1 ? "" : "s"}{files.length ? "" : " not listed"}</p>
            )}
          </CommitFiles>
        </CommitContent>
      )}
    </CommitRoot>
  );
}

/** A push's range, as its push line writes it. */
export const pushRange = (push: Push) => (push.from ? `${push.from.slice(0, 7)}..${push.to.slice(0, 7)}` : `new branch at ${push.to.slice(0, 7)}`);

/** One push a command sent: how many commits went to which branch, and the range. */
export function PushLine({ push }: { push: Push }) {
  const count = push.commits.length + push.commitsOmitted;
  const where = `${push.remote}/${push.branch}`;
  const range = pushRange(push);
  return (
    <div className="push-line" aria-label={`Pushed ${count} commit${count === 1 ? "" : "s"} to ${where}`}>
      <ArrowUp size={13} aria-hidden className="push-line-icon" />
      <span>
        Pushed {count} commit{count === 1 ? "" : "s"} to <span className="push-line-ref">{where}</span>
      </span>
      <span className="push-line-range">{range}</span>
    </div>
  );
}
