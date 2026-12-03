import type { ReactNode } from "react";

/**
 * The browser pane's frame: beside the conversation at `width`, or a sheet
 * over it on a phone. Outside the pane's lazy chunk, so loading and a failed
 * load take exactly the room the pane will.
 */
export function PaneShell({
  mobile,
  width,
  busy,
  children,
}: {
  mobile: boolean;
  width: number;
  busy?: boolean;
  children?: ReactNode;
}) {
  return (
    <aside
      className={`browser-pane ${mobile ? "is-sheet" : ""}`}
      aria-label="Browser"
      aria-busy={busy || undefined}
      style={mobile ? undefined : { width }}
    >
      {children}
    </aside>
  );
}
