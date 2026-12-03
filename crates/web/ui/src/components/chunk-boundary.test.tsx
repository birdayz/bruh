// @vitest-environment jsdom
import { act, Suspense } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ChunkBoundary, useReloadableLazy } from "./chunk-boundary";

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  // React reports what a boundary catches.
  vi.spyOn(console, "error").mockImplementation(() => {});
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});
const settle = () => act(async () => new Promise((resolve) => setTimeout(resolve, 0)));

it("keeps a failed chunk to its own corner and loads it afresh on retry", async () => {
  const load = vi
    .fn<() => Promise<{ default: () => React.ReactNode }>>()
    .mockRejectedValueOnce(new TypeError("Failed to fetch dynamically imported module"))
    .mockResolvedValue({ default: () => <p>pane</p> });
  function Host() {
    const [Pane, reload] = useReloadableLazy(load);
    return (
      <ChunkBoundary onRetry={reload} fallback={(retry) => <button onClick={retry}>Try again</button>}>
        <Suspense fallback={<i>loading</i>}>
          <Pane />
        </Suspense>
      </ChunkBoundary>
    );
  }
  await act(async () =>
    root.render(
      <main>
        <span>conversation</span>
        <Host />
      </main>,
    ),
  );
  await settle();
  expect(container.textContent).toBe("conversationTry again");
  // `lazy` would keep the failure; a retry asks again.
  await act(async () => container.querySelector("button")!.click());
  await settle();
  expect(container.textContent).toBe("conversationpane");
  expect(load).toHaveBeenCalledTimes(2);
});
