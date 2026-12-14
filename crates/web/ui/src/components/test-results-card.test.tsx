// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create } from "@bufbuild/protobuf";
import { EntrySchema } from "@/gen/bruh/web/v1/web_pb";
import { blocksOf, parseTests, type TestReport } from "@/lib/chat";
import { TranscriptBlock } from "./transcript";
// The JSON core writes; tool.rs pins its own serialization to the same file.
import presentation from "./test-report-presentation.json";

let root: Root;
let el: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  el = document.createElement("div");
  document.body.append(el);
  root = createRoot(el);
});
afterEach(async () => {
  await act(async () => root.unmount());
  el.remove();
  vi.unstubAllGlobals();
});

const report: TestReport = {
  runner: "cargo", passed: 12, failed: 1, skipped: 2, duration_ms: 1750,
  suites: [
    { name: "bruh_core src/lib.rs", failed: true, counts: { passed: 10, failed: 1, skipped: 2 }, duration_ms: 250 },
    { name: "attach tests/attach.rs", failed: false, counts: { passed: 2, failed: 0, skipped: 0 } },
  ],
  failures: [{ name: "agent::tests::stamps", suite: "bruh_core src/lib.rs", message: "thread 'agent::tests::stamps' panicked\n  left: 1\n right: 2" }],
};

const render = (entries: Parameters<typeof blocksOf>[0]) =>
  act(async () => root.render(
    <TranscriptBlock block={blocksOf(entries, 0).blocks[0]} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />,
  ));

it("reads a command's run and a script's runs from the presentation and nothing else", () => {
  expect(parseTests(JSON.stringify({ kind: "command", shell: { command: "cargo test" }, output_lines: 1, tests: report }))).toEqual([report]);
  expect(parseTests(JSON.stringify({ kind: "code_execution", tests: [report, { runner: "go" }] }))).toEqual([report]);
  expect(parseTests(JSON.stringify({ kind: "command", shell: { command: "ls" }, output_lines: 1 }))).toBeUndefined();
  expect(parseTests(JSON.stringify({ kind: "diff", tests: [report] }))).toBeUndefined();
  expect(parseTests("not json")).toBeUndefined();
});

it("shows a command's run under it: totals, each failure with its output, the suites closed", async () => {
  await render([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "t", name: "bash", args: JSON.stringify({ command: "cargo test" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "t", output: "test result: FAILED", isError: true, presentationJson: JSON.stringify({
      kind: "command", shell: { command: "cargo test" }, output_lines: 40, exit: 101, tests: report,
    }) } } }),
  ]);
  const card = el.querySelector(".tool-tests .test-results-card")!;
  const header = card.querySelector(".test-results-header")!;
  expect(header.textContent).toContain("cargo test");
  expect(header.textContent).toContain("15 tests");
  expect(header.textContent).toContain("12 passed");
  expect(header.textContent).toContain("1 failed");
  expect(header.textContent).toContain("2 skipped");
  expect(header.textContent).toContain("1.75s");
  expect(card.textContent).toContain("12/15 tests passed");
  const failure = card.querySelector(".test-results-failure")!;
  expect(failure.textContent).toContain("agent::tests::stamps");
  expect(failure.querySelector("pre")?.textContent).toContain("right: 2");
  // The suites stay closed until asked for.
  const suites = [...card.querySelectorAll("button")].find((b) => b.textContent?.includes("2 suites"))!;
  expect(card.textContent).not.toContain("attach tests/attach.rs");
  await act(async () => suites.click());
  expect(card.textContent).toContain("attach tests/attach.rs");
  expect(card.textContent).toContain("10 passed");
});

it("shows a script's runs under the script, and counts packages as packages", async () => {
  const go: TestReport = { runner: "go", unit: "packages", passed: 2, failed: 1, skipped: 0, failures: [{ name: "TestServe", suite: "example.com/web" }] };
  await render([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "s", name: "script", args: JSON.stringify({ source: "await bash('go test ./...')" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "s", output: "ok", presentationJson: JSON.stringify({
      kind: "code_execution", language: "typescript", source: "await bash('go test ./...')", calls: [], tests: [go, report],
    }) } } }),
  ]);
  expect(el.querySelector(".script-workbench")).not.toBeNull();
  const cards = el.querySelectorAll(".tool-tests .test-results-card");
  expect(cards).toHaveLength(2);
  expect(cards[0].querySelector(".test-results-header")?.textContent).toContain("3 packages");
  expect(cards[0].textContent).toContain("2/3 packages passed");
});

it("lists no lone unnamed suite, and numbers several (cargo test -q names none)", async () => {
  const run = (suites: TestReport["suites"]) => render([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "q", name: "bash", args: JSON.stringify({ command: "cargo test -q" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "q", output: "", presentationJson: JSON.stringify({ kind: "command", shell: { command: "cargo test -q" }, output_lines: 1, tests: { runner: "cargo", passed: 9, failed: 0, skipped: 0, suites } }) } } }),
  ]);
  await run([{ name: "", failed: false, counts: { passed: 9, failed: 0, skipped: 0 } }]);
  let card = el.querySelector(".test-results-card")!;
  expect(card.textContent).toContain("9/9 tests passed");
  expect(card.textContent).not.toContain("suite");
  expect(card.textContent).not.toContain("unnamed");
  await run([
    { name: "", failed: false, counts: { passed: 5, failed: 0, skipped: 0 } },
    { name: "", failed: false, counts: { passed: 4, failed: 0, skipped: 0 } },
  ]);
  card = el.querySelector(".test-results-card")!;
  await act(async () => [...card.querySelectorAll("button")].find((b) => b.textContent?.includes("2 suites"))!.click());
  expect([...card.querySelectorAll(".test-suite-name")].map((n) => n.textContent)).toEqual(["cargo test run 1", "cargo test run 2"]);
});

it("reads core's own JSON, with omitted suites and failures counted", async () => {
  const [run] = parseTests(JSON.stringify(presentation))!;
  expect(run.runner).toBe("cargo");
  await render([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "t", name: "bash", args: JSON.stringify({ command: "cargo test" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "t", output: "", isError: true, presentationJson: JSON.stringify(presentation) } } }),
  ]);
  const card = el.querySelector(".test-results-card")!;
  expect(card.textContent).toContain("3 more failures");
  expect(card.textContent).toContain("3 suites");
});
