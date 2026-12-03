import { Suspense, useMemo } from "react";
import type { CustomRendererProps } from "streamdown";
import { chartTitle, parseChart } from "@/lib/chart";
import { ChunkBoundary, useReloadableLazy } from "./chunk-boundary";

const loadChart = () => import("./chart-view");

/** Streamdown owns fence recognition, including nesting and streaming completion. */
export function ChartBlock({ code, isIncomplete }: CustomRendererProps) {
  const parsed = useMemo(() => {
    if (isIncomplete) return {};
    try {
      return { config: parseChart(code) };
    } catch (error) {
      return { error: error instanceof Error ? error.message : "Invalid chart." };
    }
  }, [code, isIncomplete]);
  const [ChartView, reload] = useReloadableLazy(loadChart);
  return (
    <figure className="chart-block" aria-label={parsed.config ? chartTitle(parsed.config) : "Chart"}>
      <figcaption>{parsed.config ? chartTitle(parsed.config) : "Chart"}</figcaption>
      {isIncomplete ? (
        <div className="chart-status" role="status">Drawing chart…</div>
      ) : parsed.error ? (
        <div className="chart-status chart-error" role="alert">Chart could not be rendered. {parsed.error}</div>
      ) : parsed.config ? (
        <ChunkBoundary
          onRetry={reload}
          fallback={retry => (
            <div className="chart-status chart-error" role="alert">
              Chart could not be loaded. <button type="button" onClick={retry}>Retry</button>
            </div>
          )}
        >
          <Suspense fallback={<div className="chart-status" role="status">Loading chart…</div>}>
            <ChartView config={parsed.config} />
          </Suspense>
        </ChunkBoundary>
      ) : null}
      <details className="chart-source">
        <summary>Source</summary>
        <pre><code>{code}</code></pre>
      </details>
    </figure>
  );
}
