import { useEffect, useMemo, useRef, useState } from "react";
import type { CustomRendererProps } from "streamdown";
import { authenticationExpired } from "@/lib/auth";
import { isWidgetId, parseWidget, type WidgetSpec } from "@/lib/widget";

const FRAME_READY_TIMEOUT = 15000;
const record = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value);
class WidgetUnavailable extends Error {}

type LoadState =
  | { status: "loading" }
  | { status: "error"; message: string }
  | { status: "loaded"; title: string; data?: Record<string, unknown> };

async function widgetJson(path: string, signal: AbortSignal): Promise<unknown> {
  const response = await fetch(`/api/${path}`, {
    credentials: "same-origin",
    signal: AbortSignal.any([signal, AbortSignal.timeout(60000)]),
  });
  if (response.status === 401)
    authenticationExpired.dispatchEvent(new Event("expired"));
  if (response.status === 404) throw new WidgetUnavailable();
  if (!response.ok) throw new Error("Widget request failed.");
  return response.json();
}

/** Both durable tool references and Markdown inputs share this isolated frame. */
export function WidgetView({ widget }: { widget: WidgetSpec }) {
  const instance = "instance" in widget ? widget.instance : "";
  return <WidgetFrame key={`${widget.id}:${instance}`} widget={widget} />;
}

function WidgetFrame({ widget }: { widget: WidgetSpec }) {
  const instance = "instance" in widget ? widget.instance : undefined;
  const [attempt, setAttempt] = useState(0);
  const [load, setLoad] = useState<LoadState>({ status: "loading" });
  const [ready, setReady] = useState(false);
  const [height, setHeight] = useState(240);
  const iframe = useRef<HTMLIFrameElement>(null);
  const readyRef = useRef(false);
  const data = "data" in widget ? widget.data : load.status === "loaded" ? load.data : undefined;
  // Struct maps can arrive in a different order with the same data. Sort object
  // keys for comparison only; keep array order and post the original data.
  const dataKey = useMemo(() => JSON.stringify(data, (_key, value: unknown) =>
    record(value) ? Object.fromEntries(Object.keys(value).sort().map(key => [key, value[key]])) : value
  ), [data]);
  const dataRef = useRef(data);
  dataRef.current = data;
  const title = widget.title?.trim() || (load.status === "loaded" ? load.title.trim() : "") || "Widget";

  useEffect(() => {
    const controller = new AbortController();
    setLoad({ status: "loading" });
    setReady(false);
    readyRef.current = false;
    setHeight(240);
    void (async () => {
      try {
        const [metadata, input] = await Promise.all([
          widgetJson(`widgets/${widget.id}`, controller.signal),
          instance ? widgetJson(`widget-instances/${instance}`, controller.signal) : undefined,
        ]);
        if (controller.signal.aborted) return;
        if (!record(metadata) || metadata.id !== widget.id || typeof metadata.title !== "string")
          throw new Error("Invalid widget metadata.");
        const saved = instance ? parseWidget(JSON.stringify(input), true) : undefined;
        if (saved && saved.id !== widget.id) throw new Error("Widget definition does not match.");
        setLoad({ status: "loaded", title: metadata.title, data: saved?.data });
      } catch (error) {
        if (controller.signal.aborted) return;
        setLoad({ status: "error", message: error instanceof WidgetUnavailable ? "Widget unavailable." : "Widget could not be loaded." });
        controller.abort();
      }
    })();
    return () => controller.abort();
  }, [widget.id, instance, attempt]);

  useEffect(() => {
    const receive = (event: MessageEvent) => {
      const frame = iframe.current?.contentWindow;
      if (!frame || event.source !== frame || !record(event.data)) return;
      if (event.data.type === "bruh-widget:ready") {
        readyRef.current = true;
        setReady(true);
        // Sandboxed frames have an opaque origin. The window check above is the boundary.
        frame.postMessage({ type: "bruh-widget:input", data: dataRef.current }, "*");
      } else if (event.data.type === "bruh-widget:resize" && typeof event.data.height === "number" && Number.isFinite(event.data.height)) {
        setHeight(Math.min(1600, Math.max(120, event.data.height)));
      }
    };
    window.addEventListener("message", receive);
    return () => window.removeEventListener("message", receive);
  }, [attempt]);

  useEffect(() => {
    if (readyRef.current && dataRef.current !== undefined)
      iframe.current?.contentWindow?.postMessage({ type: "bruh-widget:input", data: dataRef.current }, "*");
  }, [dataKey]);

  useEffect(() => {
    if (load.status !== "loaded") return;
    const frame = iframe.current;
    const fail = (message: string) => {
      readyRef.current = false;
      setLoad({ status: "error", message });
    };
    const onError = () => fail("Widget could not be loaded.");
    frame?.addEventListener("error", onError);
    const timeout = !ready ? window.setTimeout(() => fail("Widget did not respond."), FRAME_READY_TIMEOUT) : undefined;
    return () => {
      frame?.removeEventListener("error", onError);
      window.clearTimeout(timeout);
    };
  }, [load.status, ready, attempt]);

  return (
    <figure className="widget-block" aria-label={title}>
      <figcaption>
        <span>{title}</span>
        {isWidgetId(instance) && <a className="widget-preview-link" href={`/widgets/instances/${instance}`} target="_blank" rel="noopener noreferrer">Open preview</a>}
      </figcaption>
      {load.status === "error" ? (
        <div className="widget-status widget-error" role="alert">
          {load.message} <button type="button" onClick={() => setAttempt(value => value + 1)}>Retry</button>
        </div>
      ) : (
        <>
          {(load.status === "loading" || !ready) && <div className="widget-status" role="status">Loading widget…</div>}
          {load.status === "loaded" && <iframe
            ref={iframe}
            src={`/api/widgets/${widget.id}/frame`}
            title={title}
            sandbox="allow-scripts"
            referrerPolicy="no-referrer"
            aria-busy={!ready}
            style={{ height }}
          />}
        </>
      )}
    </figure>
  );
}

/** Streamdown, not a regex, determines when a widget fence is complete. */
export function WidgetBlock({ code, isIncomplete }: CustomRendererProps) {
  const parsed = useMemo(() => {
    if (isIncomplete) return {};
    try { return { widget: parseWidget(code) }; }
    catch (error) { return { error: error instanceof Error ? error.message : "Invalid widget." }; }
  }, [code, isIncomplete]);
  if (parsed.widget) return <WidgetView widget={parsed.widget} />;
  return (
    <figure className="widget-block" aria-label="Widget">
      <figcaption>Widget</figcaption>
      {isIncomplete
        ? <div className="widget-status" role="status">Loading widget…</div>
        : <div className="widget-status widget-error" role="alert">Widget could not be rendered. {parsed.error}</div>}
    </figure>
  );
}
