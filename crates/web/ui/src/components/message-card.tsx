import { ChevronDownIcon, CornerDownRightIcon, MessagesSquareIcon, SendIcon } from "lucide-react";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { MessageSent_Kind, type MessageSent } from "@/gen/bruh/web/v1/effects_pb";

const size = (bytes: number) =>
  bytes < 1024 ? `${bytes} B` : `${(bytes / 1024).toFixed(bytes < 10 * 1024 ? 1 : 0)} KB`;

/** The rest of a text past what was kept, if any. */
function More({ kept, total }: { kept: string; total: number }) {
  const more = Math.max(0, total - new TextEncoder().encode(kept).length);
  return more > 0 ? <p className="message-card-more">{size(more)} more, not shown</p> : null;
}

/**
 * A message a call sent: to whom, as what, and for a call that awaited it,
 * what came back. Closed: one line. Open: the message and the answer.
 */
export function MessageCard({ message, color, anchor }: { message: MessageSent; color?: string; anchor?: string }) {
  const request = message.kind === MessageSent_Kind.REQUEST;
  const label = request ? `Request${message.request && /^\d+$/.test(message.request) ? ` #${message.request}` : ""}` : "Note";
  const to = message.to;
  const outcome = message.outcome;
  const status = outcome.case === "answer" ? "answered" : outcome.case === "failure" ? "failed" : "queued";
  const target = to.case === "agent"
    ? <span className="message-card-agent" style={color ? ({ "--agent-color": color } as React.CSSProperties) : undefined}><i className="agent-dot" />{to.value}</span>
    : to.case === "session"
      ? <span className="message-card-session" title={`session ${to.value.id}`}><MessagesSquareIcon size={12} aria-hidden />{to.value.title || "untitled"}<code>{to.value.id.slice(0, 8)}</code></span>
      : <span className="message-card-agent">unknown</span>;
  const firstLine = message.body.split("\n").find((line) => line.trim()) ?? "";
  return (
    <Collapsible
      className="message-card"
      data-kind={request ? "request" : "note"}
      data-status={status.replace(/ /g, "-")}
      id={anchor}
    >
      <CollapsibleTrigger className="message-card-header" aria-label={`${label} sent`}>
        <span className="message-card-icon" aria-hidden><SendIcon size={13} /></span>
        <span className="message-card-summary">
          <span className="message-card-label">{label}</span>
          <span className="message-card-arrow" aria-hidden>→</span>
          {target}
          <span className="message-card-preview">{firstLine}</span>
        </span>
        <span className="message-card-status">{status}</span>
        <ChevronDownIcon className="message-card-chevron" size={14} aria-hidden />
      </CollapsibleTrigger>
      <CollapsibleContent className="message-card-content">
        {request && message.request && !/^\d+$/.test(message.request) && (
          <p className="message-card-receipt">request id <code>{message.request}</code></p>
        )}
        <pre className="message-card-body">{message.body}</pre>
        <More kept={message.body} total={message.size} />
        {outcome.case === "answer" && (
          <div className="message-card-answer">
            <p className="message-card-answer-label"><CornerDownRightIcon size={12} aria-hidden />answer</p>
            <pre className="message-card-body">{outcome.value}</pre>
            <More kept={outcome.value} total={message.answerSize} />
          </div>
        )}
        {outcome.case === "failure" && <p className="message-card-failure">{outcome.value}</p>}
      </CollapsibleContent>
    </Collapsible>
  );
}
