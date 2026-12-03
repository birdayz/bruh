import App from "./App";
import { WidgetPreview } from "./components/widget-preview";

const PREVIEW_PATH = "/widgets/instances";

/** Choose the preview before App mounts: previews never start a chat session. */
export default function Root() {
  const path = window.location.pathname;
  if (path === PREVIEW_PATH || path.startsWith(`${PREVIEW_PATH}/`)) {
    const instance = path.slice(PREVIEW_PATH.length + 1);
    return <WidgetPreview key={instance} instance={instance} />;
  }
  return <App />;
}
