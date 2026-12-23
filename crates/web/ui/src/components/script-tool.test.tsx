// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ScriptTool, parseScriptResult } from "./script-tool";
import { parseDiffPresentation, parsePresentation, toolImageUrl } from "@/lib/chat";
import { TranscriptBlock } from "./transcript";

let root: Root;
let container: HTMLDivElement;
const copy = vi.fn(async (_text: string) => {});
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText: copy } });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  copy.mockClear();
});
afterEach(async () => { await act(async () => root.unmount()); container.remove(); vi.unstubAllGlobals(); });
async function click(text: string) {
  const button = [...container.querySelectorAll("button")].find(b => b.textContent?.includes(text) || b.getAttribute("aria-label") === text);
  expect(button).toBeDefined();
  await act(async () => button!.click());
}
const output = (value: unknown, logs: string[] = [], error: string | null = null) => JSON.stringify({ result: { value, logs }, error, trace: [] });

it("shows readable multiline TypeScript, bounded previews and full-source copy", async () => {
  const source = Array.from({ length: 120 }, (_, i) => `const value${i} = ${i};`).join("\n");
  await act(async () => root.render(<ScriptTool source={source} />));
  const section = container.querySelector('[aria-label="TypeScript source"]')!;
  expect(section.textContent).toContain("const value0 = 0;");
  expect(section.textContent).not.toContain("const value119");
  expect(section.querySelector('[data-language="typescript"]')).not.toBeNull();
  await click("Copy typescript source");
  expect(copy).toHaveBeenCalledWith(source);
  await click("Show full typescript source");
  expect(section.textContent).toContain("const value119 = 119;");
  await click("Show less typescript source");
  expect(section.textContent).not.toContain("const value119");
});

it("separates long return values, console logs and multiline error stacks", async () => {
  const value = "x".repeat(13000) + "RETURN_END";
  const error = "Error: failed\n    at main (script.ts:12:3)\n    at run (runtime.ts:4:1)";
  await act(async () => root.render(<ScriptTool source="throw new Error('failed');" output={output(value, ["first log", "second log"], error)} isError />));
  expect(container.querySelector('[aria-label="Return value"]')!.textContent).not.toContain("RETURN_END");
  expect(container.querySelector('[aria-label="Console logs"]')!.textContent).toContain("first log");
  expect(container.querySelector('[aria-label="Error"]')!.textContent).toContain("at main (script.ts:12:3)");
  await click("Copy return value");
  expect(copy).toHaveBeenCalledWith(value);
  await click("Show full return value");
  expect(container.textContent).toContain("RETURN_END");
});

it("lists nested calls like tool calls, with failures visible without expanding", async () => {
  const text = JSON.stringify({ result: { value: null, logs: [] }, error: null, trace: [{ id: "1", name: "bash", arguments: '{"command":"false"}', result: { text: JSON.stringify({ text: "exit code 1\ncommand failed", is_error: true }), is_error: true } }] });
  await act(async () => root.render(<ScriptTool source="await tools.bash({command:'false'});" output={text} />));
  const calls = container.querySelector('[aria-label="Tool calls"]')!;
  expect(calls.querySelector(".tool-result-heading")!.textContent).toBe("Tool calls1 · 1 failed");
  const row = calls.querySelector(".script-call")!;
  expect(row.querySelector("summary")!.textContent).toBe("bashfalseFailed");
  expect(row.querySelector(".script-call-message")!.textContent).toBe("exit code 1");
  const details = container.querySelectorAll("details");
  await act(async () => { details.forEach(d => { d.open = true; }); });
  expect(container.querySelector('[aria-label="bash arguments"]')!.textContent).toContain('"command": "false"');
  expect(container.querySelector('[aria-label="bash error"]')!.textContent).toContain("exit code 1\ncommand failed");
  expect(container.querySelector('[aria-label="bash error"]')!.textContent).not.toContain('"is_error"');
});

it("renders generic code presentations and retains downloadable attachments", async () => {
  const presentation = parsePresentation(JSON.stringify({ kind: "code_execution", language: "typescript", source: "return 42;", value: 42, logs: ["done"], error: null, calls: [] }));
  expect(presentation).toBeDefined();
  await act(async () => root.render(<TranscriptBlock block={{ key: 1, kind: "tool", text: "", name: "another_runner", output: "fallback", presentation, attachments: [{ id: "screenshot", name: "screen.jpg", media_type: "image/jpeg", size: 123 }] }} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  await click("another_runner");
  expect(container.textContent).toContain("return 42;");
  expect(container.textContent).toContain("Return value");
  expect(container.querySelector('a[download="screen.jpg"]')?.getAttribute("href")).toBe("/api/uploads/screenshot");
});

it("shows nested image output once and refuses nonimage types or URLs", async () => {
  const image = { mediaType: "image/png", data: "aGVsbG8=" };
  expect(toolImageUrl({ mediaType: "image/svg+xml", data: image.data })).toBeUndefined();
  expect(toolImageUrl({ mediaType: "text/html", data: image.data })).toBeUndefined();
  expect(toolImageUrl({ mediaType: "image/png", data: "https://example.com/track.png" })).toBeUndefined();
  await act(async () => root.render(<TranscriptBlock block={{ key: 1, kind: "tool", text: "", name: "script", args: '{"source":"await tools.screenshot();"}', output: output(null), images: [image] }} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  await click("script");
  expect(container.querySelectorAll("img")).toHaveLength(1);
  expect(container.querySelector("img")?.getAttribute("src")).toBe("data:image/png;base64,aGVsbG8=");
});

it("shows each nested call's images in that call's tab", async () => {
  const shot = { mediaType: "image/png", data: "c2hvdA==" };
  const map = { mediaType: "image/jpeg", data: "bWFw" };
  const presentation = parsePresentation(JSON.stringify({ kind: "code_execution", language: "typescript", source: "await read('a.png'); await read('b.txt'); await read('c.jpg');", value: null, logs: [], error: null, calls: [
    { name: "read", arguments: '{"path":"a.png"}', result: "Image file attached: a.png", is_error: false, images: 1 },
    { name: "read", arguments: '{"path":"b.txt"}', result: "text", is_error: false },
    { name: "read", arguments: '{"path":"c.jpg"}', result: "Image file attached: c.jpg", is_error: false, images: 1 },
  ] }));
  expect(presentation?.calls[0].images).toBe(1);
  await act(async () => root.render(<TranscriptBlock block={{ key: 1, kind: "tool", text: "", name: "script", output: "done", presentation, images: [shot, map] }} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  const tabs = [...container.querySelectorAll<HTMLButtonElement>('[role="tab"]')].filter(tab => tab.textContent?.startsWith("read"));
  expect(tabs).toHaveLength(3);
  await act(async () => tabs[2].click());
  expect([...container.querySelectorAll("img")].map(img => img.getAttribute("src"))).toEqual(["data:image/jpeg;base64,bWFw"]);
  expect(container.querySelector("img")?.getAttribute("alt")).toBe("Tool output image 2");
  await act(async () => tabs[1].click());
  expect(container.querySelectorAll("img")).toHaveLength(0);
  await act(async () => tabs[0].click());
  expect(container.querySelector("img")?.getAttribute("src")).toBe("data:image/png;base64,c2hvdA==");
  await click("script");
  expect(container.querySelectorAll("img")).toHaveLength(2);
  expect(parsePresentation(JSON.stringify({ kind: "code_execution", language: "typescript", source: "", logs: [], error: null, calls: [{ name: "read", arguments: "{}", result: "", is_error: false, images: -1 }] }))).toBeUndefined();
});

it("shows collected reports without repeating the submitted source", async () => {
  const presentation = parsePresentation(JSON.stringify({ kind: "code_execution", language: "typescript", source: "return 'already submitted';", value: 42, logs: ["done"], error: null, calls: [] }));
  await act(async () => root.render(<TranscriptBlock block={{ key: 1, kind: "tool", text: "", name: "tasks", output: "report", presentation }} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  await click("Script report");
  expect(container.querySelector('[aria-label="TypeScript source"]')).toBeNull();
  expect(container.textContent).not.toContain("already submitted");
  expect(container.querySelector('[aria-label="Return value"]')!.textContent).toContain("42");
  expect(container.querySelector('[aria-label="Console logs"]')!.textContent).toContain("done");
});

it("omits absent and null return values while preserving logs", async () => {
  const presentation = parsePresentation(JSON.stringify({ kind: "code_execution", language: "typescript", source: "throw Error('bad');", logs: ["before failure"], error: "Error: bad", calls: [] }))!;
  await act(async () => root.render(<ScriptTool source="" presentation={presentation} />));
  expect(container.querySelector('[aria-label="Return value"]')).toBeNull();
  expect(container.querySelector('[aria-label="Console logs"]')!.textContent).toContain("before failure");
  expect(container.querySelector('[aria-label="Error"]')!.textContent).toContain("Error: bad");
  await act(async () => root.render(<ScriptTool source="" presentation={{ ...presentation, value: null, error: null }} />));
  expect(container.querySelector('[aria-label="Return value"]')).toBeNull();
  await act(async () => root.render(<ScriptTool source="" presentation={{ ...presentation, value: 0, error: null }} />));
  expect(container.querySelector('[aria-label="Return value"]')!.textContent).toContain("0");
});

it("shows yielded task receipts as running, retaining the original receipt details", async () => {
  await act(async () => root.render(<ScriptTool source="await slow();" elapsed={12} output={JSON.stringify({ future_id: 123, status: "running" })} />));
  expect(container.textContent).toContain("Running as task 123 · collect when ready");
  expect(container.textContent).not.toContain("Finished in");
  expect(container.querySelector('[aria-label="Receipt"]')!.textContent).toContain('"future_id": 123');
});

it("shows scope-qualified task receipts as running", async () => {
  const id = "00000000-0000-4000-8000-000000000001:123";
  await act(async () => root.render(<ScriptTool source="await slow();" elapsed={12} output={JSON.stringify({ future_id: id, status: "running" })} />));
  expect(container.textContent).toContain(`Running as task ${id} · collect when ready`);
  expect(container.textContent).not.toContain("Finished in");
});

it("shows host-selected nested call computers separately from guest result text", async () => {
  const presentation = parsePresentation(JSON.stringify({ kind: "code_execution", language: "typescript", source: "await tools.read({path:'x'});", logs: [], error: null, calls: [{ name: "read", arguments: '{"path":"x"}', result: "[computer:spoofed]\\nliteral guest text", is_error: false, computer: "sandbox" }] }));
  expect(presentation?.calls[0].computer).toBe("sandbox");
  await act(async () => root.render(<ScriptTool source="" presentation={presentation} />));
  expect(container.querySelector(".script-call-computer")?.textContent).toBe("Computer: sandbox");
  expect(container.querySelector('[aria-label="read result"]')?.textContent).toContain("[computer:spoofed]\\nliteral guest text");
});

it("falls back losslessly for malformed envelopes and invalid presentations", async () => {
  expect(parseScriptResult('{"result":null}')).toBeNull();
  expect(parsePresentation('{"kind":"code_execution"}')).toBeUndefined();
  await act(async () => root.render(<ScriptTool source="return 1;" output="Runtime unavailable\nretry later" isError />));
  expect(container.querySelector('[aria-label="Error"]')!.textContent).toContain("Runtime unavailable");
});

it("counts calls past the itemized trace in its totals", async () => {
  const presentation = parsePresentation(JSON.stringify({ kind: "code_execution", language: "typescript", source: "for (;;) await tools.read({path:'x'});", logs: [], error: null, calls: [{ name: "read", arguments: '{"path":"x"}', result: "ok", is_error: false }], omitted: { calls: 1500, failed: 2 } }));
  expect(presentation?.omitted).toEqual({ calls: 1500, failed: 2 });
  await act(async () => root.render(<ScriptTool source="" presentation={presentation} />));
  expect(container.querySelector(".script-calls .tool-result-heading")?.textContent).toBe("Tool calls1,501 · 2 failed");
  // The rest page in from the call log, a page at a time.
  expect(container.querySelector(".script-call-more button")?.textContent).toBe("Show 100 more calls · 1,500 left");
  expect(container.querySelector(".script-calls")!.textContent).not.toMatch(/not recorded/);
});

it("keeps failed calls in view in long traces and shows the rest on request", async () => {
  const calls = Array.from({ length: 40 }, (_, i) => ({ name: "inbox.get_message", arguments: JSON.stringify({ message_id: i + 1 }), result: i === 29 ? "message 30 not found" : JSON.stringify({ subject: `S${i}` }), is_error: i === 29, elapsed_ms: 1500 }));
  const presentation = parsePresentation(JSON.stringify({ kind: "code_execution", language: "typescript", source: "", logs: [], error: null, calls }));
  await act(async () => root.render(<ScriptTool source="" presentation={presentation} />));
  const rows = () => [...container.querySelectorAll(".script-call-list > li")].map(li => li.classList.contains("script-call-gap") ? li.textContent : li.querySelector("summary")!.textContent);
  expect(rows()).toEqual([
    ...Array.from({ length: 11 }, (_, i) => `inbox.get_messagemessage_id=${i + 1}1.5sCompleted`),
    "18 more calls",
    "inbox.get_messagemessage_id=301.5sFailed",
    "10 more calls",
  ]);
  expect(container.querySelector(".script-call-failed .script-call-message")!.textContent).toBe("message 30 not found");
  await click("Show all 40 calls");
  expect(rows()).toHaveLength(40);
  await act(async () => { container.querySelectorAll("details").forEach(d => { d.open = true; }); });
  expect(container.querySelector('[aria-label="inbox.get_message result"]')!.textContent).toContain('"subject": "S0"');
});

it("summarizes a collapsed card: arguments as code, a script's calls as prose, and its duration", async () => {
  await act(async () => root.render(<TranscriptBlock block={{ key: 1, kind: "tool", text: "", name: "bash", args: '{"command":"git status --short"}', output: "", elapsed: 2100 }} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  expect(container.querySelector(".tool-heading-detail")!.textContent).toBe("git status --short");
  expect(container.querySelector(".tool-heading-detail")!.classList).toContain("tool-heading-code");
  expect(container.querySelector(".tool-heading-elapsed")!.textContent).toBe("2.1s");
  const presentation = parsePresentation(JSON.stringify({ kind: "code_execution", language: "typescript", source: "", logs: [], error: null, calls: [{ name: "read", arguments: "{}", result: "x", is_error: true }], omitted: { calls: 4, failed: 0 } }));
  await act(async () => root.render(<TranscriptBlock block={{ key: 1, kind: "tool", text: "", name: "script", args: '{"source":"x"}', output: "{}", presentation }} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  expect(container.querySelector(".tool-heading-detail")!.textContent).toBe("5 tool calls · 1 failed");
  expect(container.querySelector(".tool-heading-detail")!.classList).not.toContain("tool-heading-code");
});

it.each([
  ["\n  x Unterminated string\n    at script.ts:1:1", "x Unterminated string"],
  [" \r\n\t\r\n  Syntax error  \r\n    source", "Syntax error"],
  ["Error: failed", "Error: failed"],
  [" \t\n", "Script failed"],
])("summarizes the first nonblank line without changing the script error %j", async (error, summary) => {
  const source = "return 'oops";
  const presentation = parsePresentation(JSON.stringify({ kind: "code_execution", language: "typescript", source, logs: [], error, calls: [] }));
  await act(async () => root.render(<TranscriptBlock block={{ key: 1, kind: "tool", text: "", name: "script", args: JSON.stringify({ source }), output: error, isError: true, presentation }} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  const callout = () => container.querySelector('[role="alert"] > span')?.textContent;
  expect(callout()).toBe(summary);
  await click("Show error");
  expect(container.querySelector('[aria-label="Error content"]')?.textContent).toBe(error);
  await click("Copy error");
  expect(copy).toHaveBeenCalledWith(error);
  await click("Collapse script");
  expect(callout()).toBe(summary);
});

it("shows each file the script changed as a colored diff with line numbers and unified copy", async () => {
  const presentation = parsePresentation(JSON.stringify({
    kind: "code_execution", language: "typescript", source: "writeFileSync('a.ts', 'new')", logs: [], error: null, calls: [],
    files: [{ path: "src/a.ts", added: 1, removed: 1, lines: [
      { kind: "hunk", text: "@@ -1,1 +1,1 @@" },
      { kind: "removed", text: "const oldVal = 1;", line: 1 },
      { kind: "added", text: "const newVal = 2;", line: 1 },
    ] }],
  }))!;
  await act(async () => root.render(<ScriptTool source="" presentation={presentation} showSource={false} />));
  const section = container.querySelector('[aria-label="Changes to src/a.ts"]')!;
  expect(section.textContent).toContain("src/a.ts");
  expect(section.textContent).toContain("+1");
  expect(section.textContent).toContain("−1");
  expect(section.querySelector(".diff-row-removed")?.textContent).toBe("1-const oldVal = 1;");
  expect(section.querySelector(".diff-row-added")?.textContent).toBe("1+const newVal = 2;");
  await click("Copy changes to src/a.ts");
  expect(copy).toHaveBeenCalledWith("@@ -1,1 +1,1 @@\n-const oldVal = 1;\n+const newVal = 2;");
});

it("presents a tabbed script workbench: tab 0 full script, Edits tab default-open with all file diffs, and individual call tabs switching below the tab bar", async () => {
  const presentation = parsePresentation(JSON.stringify({
    kind: "code_execution",
    language: "typescript",
    source: "const s = await read.text('src/a.ts');\nawait edit('src/a.ts', 'old', 'new');\nawait edit('src/b.ts', 'x', 'y');\nawait bash('cargo check');",
    logs: ["build log"],
    value: { ok: true },
    error: null,
    calls: [
      { name: "read", arguments: '{"path":"src/a.ts"}', result: '"old"', is_error: false, elapsed_ms: 2 },
      { name: "edit", arguments: '{"path":"src/a.ts","old":"old","new":"new"}', result: '"edited"', is_error: false, elapsed_ms: 3 },
      { name: "edit", arguments: '{"path":"src/b.ts","old":"x","new":"y"}', result: '"edited"', is_error: false, elapsed_ms: 3 },
      { name: "bash", arguments: '{"command":"cargo check"}', result: '"finished dev"', is_error: false, elapsed_ms: 420 },
    ],
    files: [
      {
        path: "src/a.ts",
        added: 2,
        removed: 1,
        lines: [
          { kind: "removed", text: "old()", line: 10 },
          { kind: "added", text: "new()", line: 10 },
          { kind: "added", text: "verify()", line: 11 },
        ],
      },
      {
        path: "src/b.ts",
        added: 1,
        removed: 1,
        lines: [
          { kind: "removed", text: "const x = 1;", line: 3 },
          { kind: "added", text: "const y = 2;", line: 3 },
        ],
      },
    ],
  }))!;
  await act(async () => root.render(
    <TranscriptBlock
      block={{ key: 1, kind: "tool", text: "", name: "script", args: '{"source":"..."}', output: "{}", elapsed: 430, presentation }}
      onPreview={() => {}}
      showIdentity={false}
      speaker={null}
      colorOf={() => ""}
    />
  ));

  const tabs = () => [...container.querySelectorAll('[role="tab"]')].map(t => t.textContent);
  // Tab 0 is full script, Tab 1 is Edits (2 files, +3 −2), followed by one tab per non-edit call (read, bash).
  expect(tabs()).toEqual(["script", "Edits2+3−2", "readsrc/a.ts", "bashcargo check"]);
  expect(container.querySelector(".tool-heading-detail")?.textContent).toBe("4 tool calls");

  // Default active tab when files changed is Edits, showing BOTH file diffs together without hiding the 2nd diff.
  expect(container.querySelectorAll('[aria-label="Changes to src/a.ts"]')).toHaveLength(1);
  expect(container.querySelectorAll('[aria-label="Changes to src/b.ts"]')).toHaveLength(1);
  expect(container.querySelector('[aria-label="TypeScript source"]')).toBeNull();

  // Clicking the bash tab swaps the single panel below the tab bar to that bash call (tab bar never disappears).
  await click("bashcargo check");
  expect(tabs()).toEqual(["script", "Edits2+3−2", "readsrc/a.ts", "bashcargo check"]);
  expect(container.querySelector('[aria-label="bash command"]')?.textContent).toContain("cargo check");
  expect(container.querySelector('[aria-label="bash result"]')?.textContent).toContain("finished dev");
  expect(container.querySelector('[aria-label="Changes to src/a.ts"]')).toBeNull();

  // Clicking Tab 0 ("script") switches to full script in/out (source, logs, return value, full call list).
  await click("script");
  expect(container.querySelector('[aria-label="TypeScript source"]')).not.toBeNull();
  expect(container.querySelector('[aria-label="Console logs"]')?.textContent).toContain("build log");
  expect(container.querySelector('[aria-label="Return value"]')?.textContent).toContain('"ok": true');

  // Clicking Edits returns to all file diffs; clicking Edits again collapses the panel.
  await click("Edits");
  expect(container.querySelectorAll('[aria-label="Changes to src/a.ts"]')).toHaveLength(1);
  expect(container.querySelectorAll('[aria-label="Changes to src/b.ts"]')).toHaveLength(1);
  await click("Edits");
  expect(container.querySelector('[role="tabpanel"]')).toBeNull();
});

it("renders direct edit diff presentations open with the same colored diff card", async () => {
  const diff = parseDiffPresentation(JSON.stringify({
    kind: "diff",
    path: "billing/discounts.py",
    added: 1,
    removed: 1,
    lines: [
      { kind: "removed", text: "if total > 100:", line: 8 },
      { kind: "added", text: "if total >= 100:", line: 8 },
    ],
  }))!;
  await act(async () => root.render(
    <TranscriptBlock
      block={{ key: 2, kind: "tool", text: "", name: "edit", args: '{"path":"billing/discounts.py"}', output: "edited", diff }}
      onPreview={() => {}}
      showIdentity={false}
      speaker={null}
      colorOf={() => ""}
    />
  ));
  expect(container.querySelector(".tool-heading-files")?.textContent).toBe("+1−1");
  expect(container.querySelector(".diff-row-removed")?.textContent).toBe("8-if total > 100:");
  expect(container.querySelector(".diff-row-added")?.textContent).toBe("8+if total >= 100:");
});

it("shows a script's text blocks as sections of their own after the source", async () => {
  const args = JSON.stringify({ source: "await write('a.md', T.doc);", text: { doc: "# Title\n\nRun `make`.\n", empty: "" } });
  await act(async () => root.render(<TranscriptBlock block={{ key: 1, kind: "tool", text: "", name: "script", args, output: output(null) }} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  await click("script");
  const doc = container.querySelector('[aria-label="Text block doc"]')!;
  expect(doc.textContent).toContain("T.doc");
  expect(doc.textContent).toContain("Run `make`.");
  expect(container.querySelector('[aria-label="Text block empty"]')).not.toBeNull();
  const sections = [...container.querySelectorAll(".script-section")].map(section => section.getAttribute("aria-label"));
  expect(sections.indexOf("TypeScript source")).toBeLessThan(sections.indexOf("Text block doc"));
});
