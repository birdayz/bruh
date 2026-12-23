import { useContext, useEffect, useRef, useState, type ReactNode } from "react";
import { CALL_PAGE, ExecutionScopeContext, listExecutionCalls, type CallSelection, type LoggedCall } from "@/lib/execution-calls";
import { errorMessage } from "@/lib/rpc";

const calls = (n: number) => `${n.toLocaleString()} more call${n === 1 ? "" : "s"}`;

/**
 * The calls of a script (or of one of its activity groups) past those its
 * result itemized, paged from the call log on request and appended as ordinary
 * rows. List items for a `script-call-list`, after the itemized ones.
 */
export function MoreCalls({ callId, selection, offset, total, renderCall, expectedTotal, autoLoad = false }: {
  /** The script's own call id. */
  callId?: string;
  selection?: CallSelection;
  /** How many of the selection are already shown: where paging starts. */
  offset: number;
  /** How many the selection has, as the result counted them. */
  total: number;
  renderCall: (call: LoggedCall) => ReactNode;
  /** How many calls the script made, itemized and counted: the host refuses a log that knows of another number (a reused call id). */
  expectedTotal?: number;
  /** Load the first page without waiting for a click. */
  autoLoad?: boolean;
}) {
  const scope = useContext(ExecutionScopeContext);
  const [loaded, setLoaded] = useState<LoggedCall[]>([]);
  const [known, setKnown] = useState(total);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string>();
  const [unrecorded, setUnrecorded] = useState(0);
  useEffect(() => setKnown((n) => Math.max(n, total)), [total]);
  const remaining = Math.max(0, known - offset - loaded.length);

  const load = async () => {
    setLoading(true);
    setError(undefined);
    const from = offset + loaded.length;
    try {
      const page = await listExecutionCalls(scope, callId ?? "", selection ?? {}, from, expectedTotal);
      setLoaded((shown) => [...shown, ...page.calls]);
      setUnrecorded(page.unrecorded);
      // An empty page ends paging, whatever the count said.
      setKnown(page.calls.length ? page.total : from);
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setLoading(false);
    }
  };
  const started = useRef(false);
  useEffect(() => {
    if (!autoLoad || started.current || remaining === 0) return;
    started.current = true;
    void load();
  }, [autoLoad]);

  return <>
    {loaded.map(renderCall)}
    {remaining === 0 && unrecorded > 0 && <li className="script-call-more">
      <p className="script-call-more-note">{unrecorded.toLocaleString()} more call{unrecorded === 1 ? " was" : "s were"} only counted: the call log is full.</p>
    </li>}
    {(remaining > 0 || error) && <li className="script-call-more">
      {error && <p className="script-call-more-error" role="alert">Could not load the remaining calls: {error}</p>}
      {remaining > 0 && <button type="button" className="text-button" disabled={loading} aria-busy={loading} onClick={() => void load()}>
        {loading ? "Loading calls…" : remaining > CALL_PAGE ? `Show ${CALL_PAGE} more calls · ${remaining.toLocaleString()} left` : `Show ${calls(remaining)}`}
      </button>}
    </li>}
  </>;
}
