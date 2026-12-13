import type { ReactNode } from "react";
import { createPortal } from "react-dom";

/**
 * A page's heading in the app bar (`.app-bar-page`), beside the brand; inline
 * where there is no bar (a page rendered on its own).
 */
export function inBar(bar: HTMLElement | null | undefined, heading: ReactNode): ReactNode {
  return bar ? createPortal(heading, bar) : heading;
}
