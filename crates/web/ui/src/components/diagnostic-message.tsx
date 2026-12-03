export function DiagnosticMessage({
  message,
  prefix = "",
}: {
  message: string;
  prefix?: string;
}) {
  const firstLine = message.split(/\r?\n/, 1)[0];
  const summary = firstLine.length > 200 ? `${firstLine.slice(0, 200)}…` : firstLine;

  return (
    <div className="diagnostic-message">
      <div className="diagnostic-summary">{prefix}{summary}</div>
      {summary !== message && (
        <details className="diagnostic-disclosure" key={message}>
          <summary>Details</summary>
          <pre className="diagnostic-details" tabIndex={0} aria-label="Full details">
            {message}
          </pre>
        </details>
      )}
    </div>
  );
}
