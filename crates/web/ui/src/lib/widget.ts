export const MAX_WIDGET_DATA_BYTES = 256 * 1024;

export type WidgetInstance = {
  kind: "widget";
  id: string;
  title?: string;
  data: Record<string, unknown>;
};

export type WidgetReference = {
  kind: "widget";
  id: string;
  title: string;
  instance: string;
};
export type WidgetSpec = WidgetInstance | WidgetReference;

const record = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value);

export function isWidgetId(value: unknown): value is string {
  return typeof value === "string" && value.length === 36 && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(value);
}

/** Fences may omit kind and title; tool results must carry both. */
export function parseWidget(source: string, toolResult = false): WidgetInstance {
  let value: unknown;
  try { value = JSON.parse(source); }
  catch { throw new Error("Widget must contain valid JSON."); }
  if (!record(value)) throw new Error("Widget must be a JSON object.");
  if ((toolResult || value.kind !== undefined) && value.kind !== "widget")
    throw new Error("Widget kind must be widget.");
  if (!isWidgetId(value.id)) throw new Error("Widget ID must be a lowercase UUID.");
  if ((toolResult || value.title !== undefined) && typeof value.title !== "string")
    throw new Error("Widget title must be text.");
  if (!record(value.data)) throw new Error("Widget data must be a JSON object.");
  let bytes: number;
  try { bytes = new TextEncoder().encode(JSON.stringify(value.data)).byteLength; }
  catch { throw new Error("Widget data could not be read."); }
  if (bytes > MAX_WIDGET_DATA_BYTES) throw new Error("Widget data exceeds 256 KiB.");
  return { kind: "widget", id: value.id, title: value.title as string | undefined, data: value.data };
}

/** Only successful, explicitly tagged widget results get an inline frame. */
export function widgetResult(source: string): WidgetSpec | undefined {
  try {
    const value: unknown = JSON.parse(source);
    if (!record(value) || value.kind !== "widget" || !isWidgetId(value.id) || typeof value.title !== "string") return undefined;
    if (value.instance !== undefined) {
      return isWidgetId(value.instance) ? { kind: "widget", id: value.id, title: value.title, instance: value.instance } : undefined;
    }
    return parseWidget(source, true);
  } catch { return undefined; }
}
