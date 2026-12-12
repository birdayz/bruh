import { useEffect, useRef, useState } from "react";
import { Login } from "./login";
import { authenticationExpired } from "@/lib/auth";
import { isWidgetId, parseWidget, type WidgetInstance } from "@/lib/widget";
import { WidgetView } from "./widget-block";
import "./widget-preview.css";

type PreviewState =
  | { status: "loading" | "out" | "missing" | "error" }
  | { status: "loaded"; widget: WidgetInstance };

/** Read-only saved input; all frame behavior stays in the ordinary WidgetView. */
export function WidgetPreview({ instance }: { instance: string }) {
  const valid = isWidgetId(instance);
  const [load, setLoad] = useState<PreviewState>({ status: "loading" });
  const [attempt, setAttempt] = useState(0);
  const [frameVersion, setFrameVersion] = useState(0);
  const request = useRef<AbortController | null>(null);

  useEffect(() => {
    if (!valid) return;
    const expired = () => {
      request.current?.abort();
      setLoad({ status: "out" });
    };
    authenticationExpired.addEventListener("expired", expired);
    return () => authenticationExpired.removeEventListener("expired", expired);
  }, [valid]);

  useEffect(() => {
    if (!valid) return;
    const controller = new AbortController();
    request.current = controller;
    setLoad({ status: "loading" });
    void (async () => {
      try {
        const response = await fetch(`/api/widget-instances/${instance}`, {
          credentials: "same-origin",
          signal: AbortSignal.any([controller.signal, AbortSignal.timeout(60000)]),
        });
        if (controller.signal.aborted) return;
        if (response.status === 401) {
          authenticationExpired.dispatchEvent(new Event("expired"));
          return;
        }
        if (response.status === 404) {
          setLoad({ status: "missing" });
          return;
        }
        if (!response.ok) throw new Error("Widget request failed.");
        const source = await response.text();
        if (controller.signal.aborted) return;
        const widget = parseWidget(source, true);
        setLoad({ status: "loaded", widget });
      } catch {
        if (!controller.signal.aborted) setLoad({ status: "error" });
      }
    })();
    return () => {
      controller.abort();
      if (request.current === controller) request.current = null;
    };
  }, [instance, valid, attempt]);

  if (valid && load.status === "out") {
    return <Login loading={false} onLogin={async () => { setAttempt(value => value + 1); }} />;
  }
  return (
    <main className="widget-preview">
      <div className="widget-preview-content">
        <header>
          <h1>Widget preview</h1>
          {valid && load.status === "loaded" && <button type="button" onClick={() => setFrameVersion(value => value + 1)}>Reload</button>}
        </header>
        {!valid ? (
          <div className="widget-preview-status" role="alert">Invalid widget preview link.</div>
        ) : load.status === "loaded" ? (
          <WidgetView key={frameVersion} widget={load.widget} />
        ) : load.status === "loading" ? (
          <div className="widget-preview-status" role="status">Loading widget…</div>
        ) : (
          <div className="widget-preview-status" role="alert">
            {load.status === "missing" ? "Widget unavailable." : "Widget could not be loaded."}
            <button type="button" onClick={() => setAttempt(value => value + 1)}>Retry</button>
          </div>
        )}
      </div>
    </main>
  );
}
