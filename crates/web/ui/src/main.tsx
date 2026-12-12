import { createRoot } from "react-dom/client";
import Root from "./Root";
import { applyTheme, initialTheme } from "./lib/theme";
import "./index.css";
// Before the first render, for every page the root can show, a widget preview
// opened from a link included: none of them paints in the wrong look first.
applyTheme(initialTheme());
createRoot(document.getElementById("root")!).render(<Root />);
