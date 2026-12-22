// browser: Firefox as a page API. Each method is one browser action on tab 0;
// browser.tab(i) is the same API for tab i. Refs ('ref_ab_12') come from
// readPage() and from every action's `elements`. Options take any other browser
// tool argument in camelCase: waitFor, timeoutMs, screenshot, headless,
// freshProfile, ignoreHttpsErrors, tab. waitFor instead of sleep after navigate
// or click: {text}, {selector}, or {js: 'window.g_listviews?.items'} truthy in the
// page. Concurrent scripts share tab 0, and a call whose tab another script
// navigated away since this script used it rejects: browser.newTab() gives a
// script a tab of its own. Actions take no screenshot unless
// {screenshot: true}; screenshot() attaches one to this script's result.
// A failed action rejects with the tool's message. tools.describe('browser',
// {format: 'schema'}) has the tool's own arguments.
type Ref = string;
type Point = { x: number; y: number }; // CSS pixels in the viewport
type WaitFor = { text: string } | { selector: string } | { js: string };
type Options = { waitFor?: WaitFor; timeoutMs?: number; screenshot?: boolean; headless?: boolean; freshProfile?: boolean; ignoreHttpsErrors?: boolean; tab?: number };
type Readiness = { state: 'ready' | 'empty' | 'loading' | 'redirecting'; timedOut: boolean; elapsedMs: number; matched?: boolean; changing?: true };
type Done = { result: string; url: string | null; title: string | null; elements?: string[]; moreElements?: number; readiness?: Readiness; screenshot?: { path: string; width?: number; height?: number; unchanged?: true; error?: string }; openedTabs?: string[]; closedTabs?: number; tabClosed?: true; note?: string };
type Value = string | number | boolean | string[];
interface Page {
  navigate(url: string, opts?: Options): Promise<Done>; // also goto
  back(opts?: Options): Promise<Done>;
  forward(opts?: Options): Promise<Done>;
  reload(opts?: Options): Promise<Done>;
  // Calls fn(arg) in the page and resolves to its (awaited) return value. fn crosses
  // as source: it sees the page, not this script, so pass what it needs as arg (JSON).
  // A value cut for size (256 KiB) or depth rejects unless allowTruncated. Also evaluate.
  eval<A, T>(fn: (arg: A) => T, arg?: A, opts?: Options & { allowTruncated?: boolean }): Promise<Awaited<T>>;
  eval(expression: string, opts?: Options & { allowTruncated?: boolean }): Promise<unknown>;
  text(opts?: Options & { filter?: 'page' | 'main' }): Promise<string>; // the page's text, frames included, up to 256 KiB; filter 'main': the main content only, no nav/consent/ads/frames
  // ref(role, label): the ref of the first element with that role and accessible name
  // (exact string or RegExp), e.g. page.ref('button', 'Sign in'); throws listing the names seen.
  readPage(opts?: Options & { filter?: 'page' | 'viewport' | 'focused'; rootRef?: Ref; maxItems?: number; cursor?: string }): Promise<{ elements: string[]; truncated: boolean; nextCursor: string | null; blockedFrames?: number; url: string | null; title: string | null; ref(role: string, label: string | RegExp): Ref }>;
  screenshot(opts?: Options): Promise<Done>; // attaches the viewport image to this script's result
  click(target: Ref | Point, opts?: Options & { button?: 'left' | 'middle' | 'right'; count?: number }): Promise<Done>; // also click(x, y, opts?)
  move(target: Ref | Point, opts?: Options): Promise<Done>; // hover; also move(x, y, opts?)
  drag(from: Point, to: Point, opts?: Options): Promise<Done>; // also drag(x, y, toX, toY, opts?)
  type(text: string, opts?: Options & { ref?: Ref }): Promise<Done>; // at the focus; \n presses Enter
  type(ref: Ref, text: string, opts?: Options): Promise<Done>;
  key(chord: string, opts?: Options): Promise<Done>; // 'Enter', 'ctrl+l', 'shift+Tab'; also press
  scroll(deltaY: number, opts?: Options & { deltaX?: number; x?: number; y?: number }): Promise<Done>;
  scroll(by: { deltaX?: number; deltaY?: number; x?: number; y?: number }, opts?: Options): Promise<Done>;
  scrollTo(ref: Ref, opts?: Options): Promise<Done>;
  // Text fields (\n is a line break, never a submit), checkboxes, radios, <select>,
  // file inputs (paths) and pickers ('2024-03-15', '#ff0000').
  formInput(ref: Ref, value: Value, opts?: Options): Promise<Done>;
  formFill(fields: Record<Ref, Value> | Array<{ ref: Ref; value: Value }> | Array<[Ref, Value]>, opts?: Options): Promise<Done>;
  fill(ref: Ref, value: Value, opts?: Options): Promise<Done>; // or fill(fields, opts?)
  // Waits for the condition and DOM quiet; rejects when the deadline passes first. A
  // function runs in the page: waitFor(() => window.g_listviews?.items.data.length >= 30).
  waitFor(condition: WaitFor | (() => unknown), opts?: { timeoutMs?: number }): Promise<Readiness>;
  console(opts?: Options): Promise<string[]>; // logged since the last check
  setViewport(width: number, height: number, opts?: Options): Promise<Done>; // or setViewport('1920x1080')
}
declare const browser: Page & {
  tab(index: number): Page & { activate(opts?: Options): Promise<Done> };
  tabs(): Promise<Array<{ index: number; url: string; current: boolean }>>;
  newTab(url?: string, opts?: Options): Promise<Page & { activate(opts?: Options): Promise<Done> }>; // a tab of this script's own
  close(): Promise<void>;
  (args: { action: string; [arg: string]: unknown }): Promise<unknown>; // the raw tool, snake_case value
};
