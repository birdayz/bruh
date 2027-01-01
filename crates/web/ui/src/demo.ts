/**
 * Fixtures for UI iteration. `npm run demo` loads this ahead of the app, and the
 * web client's calls are then answered in memory with invented data: no host, no
 * access key, no network. It is not part of the embedded client.
 * Pages: `/` (6 projects), `/?many`, `/?empty`, `/?first`, `/?login`, `/c/new`, `/c/chat0`
 * (Markdown, reasoning, tool calls), `/c/long`, `/c/cards`, `/c/merges`, `/c/schedules`, `/c/skills`, `/c/messages`, `/c/activity` (scripts summarized by what they did, RFC 0036), `/c/agents` and `/c/panel`
 * (prototype: the right-hand panel with a tree of agents and what they publish). Layout checks use
 * `?phones` for device names, `?pending` for a queued change, `?noEffort` for
 * a model without reasoning settings and `?vendors` for real provider types, to
 * see each vendor's logo (the models stay invented). Flags are read once at load. Sending
 * gets a canned streamed reply that Stop ends; state resets on reload. In `/c/long`, a
 * message that says "push" gets a quiet commit and push instead, which marks the
 * earlier commit card as pushed.
 */
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { Code, ConnectError, createClient, createRouterTransport, type ServiceImpl } from "@connectrpc/connect";
import {
  AgentLiveStep_Kind, AgentSender_Kind as SenderKind, AgentState, BruhService, Delta_Kind, ExecutionTarget_Connection, McpServerState, Message_Origin, Message_Role, Phase,
  QuotaErrorKind, QuotaStatus, TaskOutputStream, TaskStateKind, TurnEnded_Reason,
  type AgentStatusSchema, type AgentUpdateSchema, type EntrySchema, type QuotaReportSchema, type SnapshotSchema,
  type WatchResponseSchema,
} from "@/gen/bruh/web/v1/web_pb";
import {
  CommitFile_Status as FileStatus, CommitSchema, MergeConflict_Resolution as Resolution, MergeSchema, Merge_Outcome as Outcome,
  Merge_Via as Via, PushSchema, TestReportSchema, TestReport_Runner as Runner,
  ScheduleSchema, Schedule_Action as ScheduleAction, Schedule_Field as ScheduleField, Schedule_State as ScheduleState,
  Schedule_Target_Kind as TargetKind, SkillLoadSchema, MessageSentSchema, MessageSent_Kind as SentKind,
  ActivityGroup_Kind as Kind, ScriptActivitySchema, type ActivityGroupSchema, type ExploreActionSchema,
} from "@/gen/bruh/web/v1/effects_pb";
import { timestampFromMs, timestampMs } from "@bufbuild/protobuf/wkt";
import { packEffect } from "@/lib/chat";
import { binaryClient, client } from "@/lib/rpc";
import { PanelSchema, PanelStep_State as StepState, PanelTable_Align as Align, PanelTone as Tone, type Panel } from "@/gen/bruh/web/v1/panel_pb";

type Entry = MessageInitShape<typeof EntrySchema>;
// A result's effects, as the host packs them.
const commitFx = (init: MessageInitShape<typeof CommitSchema>) => packEffect(create(CommitSchema, init));
const pushFx = (init: MessageInitShape<typeof PushSchema>) => packEffect(create(PushSchema, init));
const mergeFx = (init: MessageInitShape<typeof MergeSchema>) => packEffect(create(MergeSchema, init));
const testFx = (init: MessageInitShape<typeof TestReportSchema>) => packEffect(create(TestReportSchema, init));
// Without the whole-message variant, which spreading would drag in.
type Status = Exclude<MessageInitShape<typeof AgentStatusSchema>, { $typeName: string }>;
type Report = MessageInitShape<typeof QuotaReportSchema>;
type Watch = MessageInitShape<typeof WatchResponseSchema>;
type Change = NonNullable<MessageInitShape<typeof AgentUpdateSchema>["change"]>;

const search = new URLSearchParams(location.search);
const [many, firstStart, login, showPhones, pending, noEffort, vendors] = [
  "many", "first", "login", "phones", "pending", "noEffort", "vendors",
].map((flag) => search.has(flag));
const empty = firstStart || search.has("empty");
/** The provider type shown for a fictional one: itself, or under `?vendors` a real kind. */
const kind = (type: string) => (vendors ? ({
  "aurora-plan": "claude-subscription", meridian: "codex", cobalt: "gemini", "tern-api": "grok-build",
  "quill-code": "kimi-code", "deep-api": "deepseek",
} as Record<string, string>)[type] ?? type : type);
const at = (minutes: number) => Date.now() + minutes * 60_000;

// The layout check supplies the stream and controls for these fictional phones.
const phones = showPhones ? ["Small", "Large"].map((size) => ({
  name: `Demo phone with a long name (${size})`, serial: size, state: "device", human: false,
})) : [];

// These host reads use HTTP directly rather than the RPC clients below.
const originalFetch = globalThis.fetch;
globalThis.fetch = async (input, init) => {
  const path = typeof input === "string" ? input.split("?", 1)[0] : undefined;
  if (path === "/api/phone/devices") return Response.json({ available: true, devices: phones });
  if (path === "/api/schedules") return Response.json({ schedules: demoSchedules(), nextOffset: null });
  if (path === "/api/schedule-runs") return Response.json({ runs: [], nextOffset: null });
  return originalFetch(input, init);
};

// Projects and conversations.
const home = "/home/demo/projects/";
const projects = [
  "lumen-app", "sunroom-site", "jukebox-music", "cluster-infra", "japan-trip", "reading-notes",
  ...(many ? [
    "family", "gaming", "weather-station", "sensor-pipeline", "shop-site", "dev-tools",
    "completely-way-too-long-of-a-folder-name-for-the-app", "labs", "home", "sql-editor", "inventory",
  ] : []),
];
const workspace = home + projects[0];
const titles = [
  "Tighten up the settings panel", "Preview the new landing page", "Queue for Saturday night",
  "Migrate workers to containers", "Kyoto and Osaka itinerary", "Organize reading list", "Reduce bundle size",
  "Building a better search index", "Draft a release checklist", "Improve mobile navigation",
  "Review pending changes", "Streaming tool responses", "Update package lockfiles", "Tune the reader",
  "Working on accessibility", "Clean up unused dependencies",
];
const scenes: Record<string, string> = { long: "Regression tests for the dropdown fix", cards: "Review and test the settings panel", merges: "Merge the search and accessibility branches", schedules: "Reminders and recurring checks", skills: "Load the skills for the review", messages: "Coordinate the 0.14 release", activity: "What the scripts did", agents: "Polish the settings panel", panel: "Ship release 0.14" };
const picked = { provider: { type: kind("aurora-plan"), name: "default" }, model: "aurora-2-pro", effort: noEffort ? "" : "high" };
const chats = Array.from({ length: empty ? 0 : many ? 120 : 36 }, (_, i) => ({
  id: `chat${i}`, title: titles[i % titles.length], model: picked.model, cwd: home + projects[i % projects.length],
  activity: BigInt(at(-(i < 2 ? 2 + i * 14 : i < 4 ? i * 60 : i * 280))), revision: 1n,
}));
const started = new Map<string, string>(); // conversation made by CreateConversation -> its project

// Providers, with what their subscriptions have left, and MCP servers.
const usage = (...meters: [label: string, used: number, resetsInMinutes: number][]) => (): Report => ({
  status: QuotaStatus.READY, age: { seconds: 4n }, freshFor: { seconds: 600n },
  snapshot: {
    observedAt: new Date().toISOString(),
    meters: meters.map(([sourceLabel, used, minutes]) => ({
      sourceLabel, measure: { kind: { case: "usedFraction", value: used } }, resetsAt: new Date(at(minutes)).toISOString(),
    })),
  },
});
const providers = [
  { type: "aurora-plan", models: ["aurora-2-pro", "aurora-2-max", "aurora-2-lite", "aurora-1.5-pro"], quota: usage(["5 hours", 0.32, 192], ["Weekly", 0.78, 6354]) },
  { type: "meridian", models: ["meridian-1.5-sol", "meridian-1.5-mini"], quota: usage(["5 hours", 0.17, 90], ["Weekly", 0.42, 1824]) },
  { type: "cobalt", models: ["cobalt-4-flash", "cobalt-4-lite"], quota: usage(["Daily", 0.13, 740]) },
  { type: "tern-api", models: ["tern-3-large"], off: true },
  ...(many ? [
    { type: "quill-code", models: ["quill-k2.1"], quota: usage(["Daily", 0.93, 55], ["Weekly", 0.81, 2900]) },
    { type: "deep-api", models: ["deep-r3"], quota: usage(["Daily", 0.2, 600]) },
    { type: "basalt", models: ["basalt-v3-pro", "basalt-v3-lite"], quota: (): Report => ({ status: QuotaStatus.FAILED, error: { kind: QuotaErrorKind.RATE_LIMITED } }) },
    { type: "fennel-local", models: ["fennel-8b:q4"], quota: (): Report => ({ status: QuotaStatus.UNSUPPORTED }) },
    { type: "osprey-compat", models: ["osprey-30b"], quota: usage(["Daily", 0.4, 300]) },
  ] : []),
].map((p) => ({ ...p, type: kind(p.type) }));
// What provider setup offers (?first shows it as a first start).
let firstRun = firstStart;
const setupProviders = [
  { type: "fennel-local", label: "OpenAI-compatible server", heading: "Ready", ready: true, found: "running, 1 model", takesKey: true, address: "http://127.0.0.1:11434/v1" },
  { type: "aurora-plan", label: "Aurora", heading: "Coding subscription", summary: "sign in with your plan", interactiveLogin: true },
  { type: "tern-api", label: "Tern", heading: "API key", summary: "Tern models", takesKey: true, keyUrl: "https://example.com/keys" },
  { type: "cobalt", label: "Cobalt", heading: "API key", summary: "Cobalt models", takesKey: true, keyUrl: "https://example.com/keys" },
  { type: "meridian", label: "Meridian", heading: "API key", summary: "Meridian models", takesKey: true },
].map(({ type, ...provider }) => ({ id: { type, name: "default" }, ...provider }));
const servers = (empty ? [] : [
  "files", "repo", "calendar", "playlist", "wiki", "weather", "database", "design",
  ...(many ? ["chat", "drive", "issues", "printer", "docs", "lights", "maps", "mail"] : []),
]).map((id, i) => ({
  id, generation: 1n, tools: 4 + i, transport: i % 3 === 1 ? "HTTP" : "stdio",
  configLocation: "~/.bruh/config.yaml",
  ...(i % 3 === 1 ? { endpoint: `https://${id}.example.com/mcp` } : {}),
  config: i % 3 === 1
    ? { enabled: true, transport: { case: "http" as const, value: { url: `https://${id}.example.com/mcp`, headers: [{ name: "Authorization" }] } } }
    : { enabled: true, transport: { case: "stdio" as const, value: { command: "npx", args: ["-y", `@example/${id}-mcp`], env: i === 0 ? [{ name: "ROOT" }] : [] } } },
  catalog: Array.from({ length: 4 + i }, (_, t) => ({
    name: `${["list", "read", "search", "create", "update", "delete"][t % 6]}_${id}${t >= 6 ? t : ""}`,
    description: `Does something useful with ${id}.`,
    inputSchema: JSON.stringify({ type: "object", properties: { query: { type: "string" } } }),
  })),
  ...(i === 4 ? { state: McpServerState.AUTHORIZATION_REQUIRED, detail: "Access token expired." }
    : i === 6 ? { state: McpServerState.DEGRADED, detail: "Connection refused at 127.0.0.1:5432." }
    : { state: McpServerState.READY }),
}));
const mcpSettings = { maxOutputBytes: 30000n, catalogTtl: { seconds: 300n }, toolsMcpOnly: true };

// Transcripts.
const fence = "```";
const say = (role: Message_Role, text: string, origin = Message_Origin.UNSPECIFIED): Entry =>
  ({ kind: { case: "message", value: { role, text, origin } } });
const user = (text: string) => say(Message_Role.USER, text);
const bot = (text: string) => say(Message_Role.ASSISTANT, text);
const call = (id: string, name: string, args: object): Entry =>
  ({ kind: { case: "toolCall", value: { id, name, args: JSON.stringify(args) } } });
const result = (id: string, output: string, elapsedMs: bigint, isError = false): Entry =>
  ({ kind: { case: "toolResult", value: { id, output, elapsedMs, isError } } });
const turn: Entry[] = [
  user("Can you check why the settings panel closes as soon as I click a dropdown?"),
  { kind: { case: "reasoning", value: { text: "I’ll check the event handlers on both the panel and the picker." } } },
  call("1", "bash", { command: 'rg -n "onPointerDown|onBlur" src/components/settings.tsx' }),
  result("1", "24:  onBlur={onClose}", 1140n),
  bot(`The panel listens for \`blur\` on the entire form. Clicking the dropdown moves focus from the input to the trigger, so that handler closes the panel.

Keep the panel open when focus moves between its controls:

${fence}tsx
function onBlur(event: React.FocusEvent<HTMLFormElement>) {
  if (!event.currentTarget.contains(event.relatedTarget)) {
    onClose();
  }
}
${fence}

For a portaled dropdown, use the dialog’s **outside interaction** handler instead. The menu lives outside the form in the DOM.`),
];
const path = "src/components/settings.tsx";
const before = "<form onBlur={onClose}>";
const after = "<form onBlur={onBlur}>";
const source = `const path = "${path}";
await read(path);
await edit(path, "${before}", "${after}");`;
const longTurn: Entry[] = [
  ...turn,
  user("Add a regression test and run it."),
  call("2", "bash", { command: "npm test -- --run settings" }),
  result("2", 'FAIL  src/components/settings.test.tsx > keeps the panel open\nAssertionError: expected "onClose" not to be called\n  at src/components/settings.test.tsx:42:30', 6320n, true),
  call("fix", "script", { source }),
  { kind: { case: "toolResult", value: {
    id: "fix", elapsedMs: 180n, presentationJson: JSON.stringify({
      kind: "code_execution", language: "typescript", source, logs: [],
      calls: [{ name: "read", arguments: JSON.stringify({ path }), result: before, is_error: false }],
      files: [{ path, added: 1, removed: 1, lines: [
        { kind: "removed", line: 24, text: before },
        { kind: "added", line: 24, text: after },
      ] }],
    }),
  } } },
  call("3", "bash", { command: "npm test -- --run settings" }),
  result("3", " ✓ src/components/settings.test.tsx (4 tests) 212ms\n\n Test Files  1 passed (1)\n      Tests  4 passed (4)", 2110n),
  bot(`## Regression coverage

| Interaction | Result |
| :- | :- |
| Open the menu | Stays open |
| Tab to the next control | Stays open |
| Click outside | Closes |

${fence}tsx
it("keeps the panel open while focus moves between its controls", async () => {
  render(<SettingsPanel onClose={onClose} />);
  await user.click(screen.getByRole("combobox", { name: "Theme" }));
  expect(onClose).not.toHaveBeenCalled();
});
${fence}

The locale list is one line, which the code block scrolls instead of wrapping:

${fence}ts
export const SUPPORTED_LOCALES = ["de-DE", "en-GB", "en-US", "es-ES", "fr-FR", "it-IT", "ja-JP", "ko-KR", "nl-NL", "pl-PL", "pt-BR", "sv-SE", "tr-TR"] as const;
${fence}`),
  user("Commit it."),
  call("4", "bash", { command: "git add -A && git commit -m 'Keep the settings panel open while focus moves inside it'" }),
  { kind: { case: "toolResult", value: {
    id: "4", elapsedMs: 240n,
    output: "[main 4f1c2ab] Keep the settings panel open while focus moves inside it\n 2 files changed, 18 insertions(+), 1 deletion(-)",
    presentationJson: JSON.stringify({ kind: "command", shell: { command: "git add -A && git commit -m '…'" }, output_lines: 2 }),
    effects: [commitFx({
      hash: "4f1c2ab9d0e17c3b5a8f6e2d1c0b9a8f7e6d5c4b", branch: "main",
      subject: "Keep the settings panel open while focus moves inside it",
      body: "The form's blur handler closed the panel whenever focus moved to the\ndropdown trigger. Close only when focus leaves the form.",
      author: "Demo Person", email: "demo@example.com", date: new Date(at(-3)).toISOString(),
      files: [
        { path, status: FileStatus.MODIFIED, added: 6, removed: 1 },
        { path: "src/components/settings.test.tsx", status: FileStatus.ADDED, added: 12, removed: 0 },
      ],
      added: 18, removed: 1,
    })],
  } } },
  user("Have someone review it."),
  call("6", "agents", {
    action: "create", name: "reviewer", model: "claude-opus-5", effort: "high", tools: ["bash", "read"],
    task: "Review the settings panel change for focus handling regressions.\nReport anything that closes the panel while focus is still inside the form.",
  }),
  { kind: { case: "toolResult", value: { id: "6", elapsedMs: 120n, output: "Created reviewer; its task is queued." } } },
  user("Run the tests."),
  call("5", "bash", { command: "npx vitest run" }),
  { kind: { case: "toolResult", value: {
    id: "5", elapsedMs: 4100n, isError: true,
    output: " ✓ src/lib/chat.test.ts (42 tests) 24ms\n ❯ src/components/settings.test.tsx (6 tests | 1 failed) 31ms\n\n FAIL  src/components/settings.test.tsx > Settings > closes when focus leaves the form\nAssertionError: expected true to be false\n\n      Tests  1 failed | 47 passed (48)\n   Duration  1.32s\n(exit 1)",
    presentationJson: JSON.stringify({ kind: "command", shell: { command: "npx vitest run" }, output_lines: 7, exit: 1 }),
    effects: [testFx({
      runner: Runner.VITEST, passed: 47, failed: 1, skipped: 0, durationMs: 1320,
      suites: [
        { name: "src/lib/chat.test.ts", failed: false, counts: { passed: 42, failed: 0, skipped: 0 }, durationMs: 24 },
        { name: "src/components/settings.test.tsx", failed: true, counts: { passed: 5, failed: 1, skipped: 0 }, durationMs: 31 },
      ],
      failures: [{
        name: "Settings > closes when focus leaves the form", suite: "src/components/settings.test.tsx",
        message: "AssertionError: expected true to be false\n ❯ src/components/settings.test.tsx:41:22",
      }],
    })],
  } } },
];

const reviewers = [
  { name: "accessibility", task: "Check focus order and screen reader labels." },
  { name: "visuals", model: "aurora-2-lite", task: "Compare the dropdown in both themes." },
  { name: "mobile", model: "no-such-model", task: "Check the settings panel on a phone." },
  { name: "regressions", task: "Find missing regression tests." },
  { name: "docs", task: "Update the keyboard shortcuts in the guide." },
];
const reviewSource = `const team = ${JSON.stringify(reviewers, null, 2)};
return Promise.allSettled(team.map(agent => agents.spawn(agent)));`;
const run = (command: string, tests: MessageInitShape<typeof TestReportSchema>, output: string): Entry[] => [
  call(command, "bash", { command }),
  { kind: { case: "toolResult", value: {
    id: command, output, isError: (tests.failed ?? 0) > 0, elapsedMs: BigInt((tests.durationMs ?? 0) + 360),
    presentationJson: JSON.stringify({ kind: "command", shell: { command }, output_lines: output.split("\n").length }),
    effects: [testFx(tests)],
  } } },
];
const cardTurn: Entry[] = [
  user("Review the settings panel and check for regressions."),
  call("review", "agents", {
    action: "create", name: "reviewer", provider: picked.provider, model: "aurora-2-pro", effort: "high",
    computer: "build-machine", cwd: "/workspace/packages/settings", tools: ["bash", "read", "write"],
    task: "Review the changes to the settings panel.\nFocus on keyboard interactions inside the form.\nCheck that the dropdown closes when focus leaves the panel.\nCompare the behavior with a pointer and a touch screen.\nList any regressions with reproduction steps and file names. Do not edit the source.",
  }),
  result("review", "Created reviewer; its task is queued.", 170n),
  call("check", "agents", { action: "create", name: "checker", task: "Verify the fix on Firefox." }),
  result("check", "Created checker; its task is queued.", 95n),
  call("duplicate", "agents", { action: "create", name: "checker" }),
  result("duplicate", "An agent named checker already exists.", 20n, true),
  call("team", "script", { source: reviewSource }),
  { kind: { case: "toolResult", value: {
    id: "team", output: "4 started, 1 failed", elapsedMs: 260n,
    presentationJson: JSON.stringify({
      kind: "code_execution", language: "typescript", source: reviewSource, logs: [],
      calls: reviewers.map((agent) => ({
        name: "agents.spawn", arguments: JSON.stringify(agent), is_error: agent.name === "mobile",
        result: agent.name === "mobile"
          ? `${picked.provider.type}/default has no model \`no-such-model\` (have: aurora-2-pro, aurora-2-lite, aurora-2-fast, aurora-2-preview, aurora-2-thinking, aurora-2-experimental, aurora-1-pro, aurora-1-lite, aurora-1-fast)`
          : `Created ${agent.name}; its task is queued.`,
      })),
    }),
  } } },
  user("Run the tests."),
  ...run("cargo test dropdown", { runner: Runner.CARGO, passed: 0, failed: 0, skipped: 0, filtered: 150, durationMs: 0 },
    "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 150 filtered out; finished in 0.00s"),
  ...run("cargo test closes_on_blur", { runner: Runner.CARGO, passed: 1, failed: 0, skipped: 0, filtered: 149, durationMs: 20 },
    "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 149 filtered out; finished in 0.02s"),
  ...run("cargo test -q", {
    runner: Runner.CARGO, passed: 150, failed: 0, skipped: 0, durationMs: 1280,
    suites: Array.from({ length: 15 }, () => ({ name: "", failed: false, counts: { passed: 10, failed: 0, skipped: 0 } })),
  }, "test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s\n".repeat(15)),
  ...run("npx vitest run", {
    runner: Runner.VITEST, passed: 47, failed: 2, skipped: 3, durationMs: 1340,
    suites: [
      { name: "src/lib/chat.test.ts", failed: false, counts: { passed: 42, failed: 0, skipped: 0 } },
      { name: "src/components/settings/keyboard-navigation.test.tsx", failed: true, counts: { passed: 5, failed: 2, skipped: 3 } },
    ],
    failures: [
      { name: "Settings > closes when focus leaves the form", suite: "src/components/settings/keyboard-navigation.test.tsx",
        message: "AssertionError: expected true to be false\n ❯ src/components/settings/keyboard-navigation.test.tsx:41:22" },
      { name: "Settings > restores focus on Escape", suite: "src/components/settings/keyboard-navigation.test.tsx",
        message: "AssertionError: expected button to have focus\n\nExpected: <button>Settings</button>\nReceived: <body>\n  <div>…</div>\n</body>\n ❯ src/components/settings/keyboard-navigation.test.tsx:62:12" },
    ],
  }, "Tests  2 failed | 47 passed | 3 skipped (52)\nDuration  1.34s"),
];

// The merges page: a clean merge, a pull that fast-forwarded, one that stopped on conflicts and its resolution.
const hex = (seed: string) => {
  let h = 2166136261;
  for (const ch of seed) h = Math.imul(h ^ ch.charCodeAt(0), 16777619) >>> 0;
  return Array.from({ length: 40 }, (_, i) => {
    h = Math.imul(h ^ seed.charCodeAt(i % seed.length) ^ i, 16777619) >>> 0;
    return (h >>> 7 & 15).toString(16);
  }).join("");
};
const authors = ["Demo Person", "Rosa Kim", "Malik Osei", "Jun Takeda"];
const logOf = (subjects: string[], minutes: number, step = 40) => subjects.map((subject, i) => ({
  hash: hex(subject), subject, author: authors[(i * 3 + subject.length) % authors.length], date: new Date(at(-(minutes + i * step))).toISOString(),
}));
const mergeResult = (id: string, command: string, output: string, elapsedMs: bigint, effects: ReturnType<typeof packEffect>[], isError = false): Entry =>
  ({ kind: { case: "toolResult", value: {
    id, output, elapsedMs, isError, effects,
    presentationJson: JSON.stringify({ kind: "command", shell: { command }, output_lines: output.split("\n").length, ...(isError && { exit: 1 }) }),
  } } });
const searchLog = logOf([
  "Search: rank exact title matches first", "Search: debounce the query while typing", "Search: highlight matches in results",
  "Search: keyboard navigation between results", "Search: empty state with recent queries", "Search: index tags alongside titles",
], 25);
const mainLog = logOf(["Bump the date library", "Fix the footer link colour in dark mode"], 70, 90);
const searchMerge = hex("merge search");
const searchFiles = [
  { path: "src/search/index.ts", status: FileStatus.MODIFIED, added: 142, removed: 38 },
  { path: "src/search/rank.ts", status: FileStatus.ADDED, added: 96, removed: 0 },
  { path: "src/search/results.tsx", status: FileStatus.MODIFIED, added: 88, removed: 21 },
  { path: "src/search/highlight.ts", status: FileStatus.ADDED, added: 41, removed: 0 },
  { path: "src/search/search.test.ts", status: FileStatus.MODIFIED, added: 124, removed: 6 },
  { path: "src/components/empty-state.tsx", status: FileStatus.RENAMED, from: "src/components/blank.tsx", added: 12, removed: 9 },
  { path: "public/icons/search.svg", status: FileStatus.ADDED },
];
const pullLog = logOf(["Translate the settings panel into Polish", "Drop the unused analytics hook", "CI: cache the browser download"], 180, 60);
const a11yLog = logOf([
  "Settings: label every control", "Settings: trap focus inside the open panel", "Settings: announce saved changes",
  "Settings: visible focus rings in both themes", "Settings: reduce motion when asked", "Settings: Escape closes and restores focus",
  "Settings: larger touch targets on phones", "Dropdown: aria-expanded on the trigger", "Dropdown: type-ahead selection",
  "Theme picker: radio group semantics",
], 300, 25);
const a11yMerge = hex("merge a11y");
const a11yMain = [...pullLog, { hash: searchMerge, subject: "Merge branch 'feat/search'", author: "Demo Person", date: new Date(at(-12)).toISOString() }];
const a11yConflicts = [
  { path: "src/components/settings.tsx", kind: "content", hunks: 3 },
  { path: "src/components/dropdown.tsx", kind: "content", hunks: 1 },
  { path: "src/styles/focus.css", kind: "modify/delete", hunks: 1 },
];
const a11yBase = { from: "feat/settings-a11y", target: "main", ours: a11yMain[0].hash, theirs: a11yLog[0].hash, base: hex("a11y base"),
  incoming: a11yLog, incomingOmitted: 4, diverged: a11yMain, divergedOmitted: 8, strategy: "ort" };
const mergeTurn: Entry[] = [
  user("Merge the search branch and push."),
  call("m1", "bash", { command: "git merge --no-ff feat/search && git push" }),
  mergeResult("m1", "git merge --no-ff feat/search && git push", "Merge made by the 'ort' strategy.\n src/search/index.ts | 142 ++++---\n 7 files changed, 503 insertions(+), 74 deletions(-)", 1840n, [
    commitFx({
      hash: searchMerge, branch: "main", subject: "Merge branch 'feat/search'", author: "Demo Person", email: "demo@example.com",
      date: new Date(at(-12)).toISOString(), files: searchFiles, added: 503, removed: 74,
    }),
    mergeFx({ outcome: Outcome.MERGED, from: "feat/search", target: "main", ours: mainLog[0].hash, theirs: searchLog[0].hash, base: hex("search base"),
      result: searchMerge, incoming: searchLog, diverged: mainLog, strategy: "ort" }),
    pushFx({ remote: "origin", branch: "main", from: mainLog[0].hash, to: searchMerge, commits: [...searchLog.map((c) => c.hash).reverse(), searchMerge] }),
  ]),
  user("Pull what the others pushed."),
  call("m2", "bash", { command: "git pull --ff-only" }),
  mergeResult("m2", "git pull --ff-only", "Updating 3f2a1c0..9e8d7c6\nFast-forward\n 5 files changed, 61 insertions(+), 112 deletions(-)", 920n, [
    mergeFx({ outcome: Outcome.FAST_FORWARD, via: Via.PULL, from: "origin/main", target: "main", ours: searchMerge, theirs: pullLog[0].hash, base: searchMerge,
      result: pullLog[0].hash, incoming: pullLog }),
  ]),
  user("Now bring in the accessibility branch."),
  call("m3", "bash", { command: "git merge feat/settings-a11y" }),
  mergeResult("m3", "git merge feat/settings-a11y",
    "Auto-merging src/components/settings.tsx\nCONFLICT (content): Merge conflict in src/components/settings.tsx\nAuto-merging src/components/dropdown.tsx\nCONFLICT (content): Merge conflict in src/components/dropdown.tsx\nCONFLICT (modify/delete): src/styles/focus.css deleted in HEAD and modified in feat/settings-a11y.\nAutomatic merge failed; fix conflicts and then commit the result.\n(exit 1)",
    2210n, [mergeFx({ outcome: Outcome.CONFLICTED, ...a11yBase, conflicts: a11yConflicts })], true),
  bot("Three files conflict. `settings.tsx` needs both sides: our focus fix and their focus trap. I’ll combine them by hand, keep our dropdown, and take their `focus.css`."),
  call("m4", "bash", { command: "git add -A && git commit --no-edit" }),
  mergeResult("m4", "git add -A && git commit --no-edit", "[main 7d41e09] Merge branch 'feat/settings-a11y'", 410n, [
    commitFx({
      hash: a11yMerge, branch: "main", subject: "Merge branch 'feat/settings-a11y'", author: "Demo Person", email: "demo@example.com",
      date: new Date(at(-1)).toISOString(),
      files: [
        { path: "src/components/settings.tsx", status: FileStatus.MODIFIED, added: 64, removed: 18 },
        { path: "src/components/dropdown.tsx", status: FileStatus.MODIFIED, added: 31, removed: 7 },
        { path: "src/styles/focus.css", status: FileStatus.ADDED, added: 22, removed: 0 },
        { path: "src/components/theme-picker.tsx", status: FileStatus.MODIFIED, added: 19, removed: 11 },
        { path: "src/components/settings.test.tsx", status: FileStatus.MODIFIED, added: 88, removed: 2 },
      ],
      added: 224, removed: 38,
    }),
    mergeFx({ outcome: Outcome.MERGED, ...a11yBase, result: a11yMerge, conflicts: [
      { ...a11yConflicts[0], resolution: Resolution.EDITED }, { ...a11yConflicts[1], resolution: Resolution.OURS },
      { ...a11yConflicts[2], resolution: Resolution.THEIRS },
    ] }),
  ]),
  bot("Merged. All three conflicts are resolved and the merge commit is on `main`."),
];

// The schedules page: a script that schedules, then changes, pauses and deletes.
const scheduleFx = (init: MessageInitShape<typeof ScheduleSchema>) => packEffect(create(ScheduleSchema, init));
const stamp = (ms: number) => timestampFromMs(ms);
/** The next whole hour from now, and the ones after it. */
const hourly = (n: number) => {
  const first = Math.ceil(Date.now() / 3_600_000) * 3_600_000;
  return Array.from({ length: n }, (_, i) => stamp(first + i * 3_600_000));
};
/** The viewer's zone: the demo's standup runs at 08:30 there, so its times agree. */
const here = Intl.DateTimeFormat().resolvedOptions().timeZone;
/** The next weekday mornings at 08:30 local time. */
const mornings = (n: number) => {
  const out: ReturnType<typeof stamp>[] = [];
  const day = new Date();
  day.setHours(8, 30, 0, 0);
  if (day.getTime() <= Date.now()) day.setDate(day.getDate() + 1);
  while (out.length < n) {
    if (day.getDay() % 6 !== 0) out.push(stamp(day.getTime()));
    day.setDate(day.getDate() + 1);
  }
  return out;
};
const reminderAt = new Date(Math.ceil(at(95) / 60_000) * 60_000);
const reminderIso = reminderAt.toISOString().replace(/\.\d+Z$/, "+00:00");
const scheduleSource = (body: string) => `import { schedule } from "bruh";
${body}`;
const scheduleCall = (id: string, body: string, effects: ReturnType<typeof packEffect>[], value: unknown): Entry[] => {
  const source = scheduleSource(body);
  return [
    call(id, "script", { source }),
    { kind: { case: "toolResult", value: {
      id, elapsedMs: 140n, output: JSON.stringify(value),
      presentationJson: JSON.stringify({ kind: "code_execution", language: "typescript", source, logs: [], value, calls: [] }),
      effects,
    } } },
  ];
};
const standup = {
  id: "c3", name: "Standup summary", timing: { case: "cron", value: { expression: "30 8 * * 1-5", timezone: here } },
  target: { kind: TargetKind.SESSION, sessionId: "s4f2a9c01be37" },
  message: "Summarise yesterday's merged pull requests and open review threads for the standup.\nKeep it to five bullet points, link each pull request, and call out anything blocked for more than a day.",
} as const;
const [checkHours, standupDays] = [hourly(4), mornings(4)];
/** The project's schedules as the schedules page leaves them, for the side panel. */
const demoSchedules = () => [
  { id: "b2", name: "Hourly build check", timing: { cron: "*/15 * * * *", timezone: "Europe/Berlin" },
    target: { sessionId: "s91c0d2e7a4b5", conversationId: "schedules" }, state: "active", nextAt: Math.ceil(Date.now() / 900_000) * 900_000 },
  { id: "c3", name: "Standup summary", timing: { cron: "30 8 * * 1-5", timezone: here },
    target: { sessionId: "s4f2a9c01be37", conversationId: "standup" }, state: "active", nextAt: timestampMs(mornings(1)[0]) },
];
const scheduleTurn: Entry[] = [
  user("Remind me in an hour and a half to look at the deploy, check the build every hour, and post a standup summary on weekday mornings."),
  ...scheduleCall("s1", `await schedule.create({
  name: "Look at the deploy",
  timing: { at: "${reminderIso}" },
  target: "self",
  message: "Remind me to look at the deploy and check the error rate.",
});
await schedule.create({
  name: "Hourly build check",
  timing: { cron: "0 * * * *", timezone: "Europe/Berlin" },
  target: "new",
  message: "Check the project's build status and report any failures.",
});
await schedule.create({
  name: "Standup summary",
  timing: { cron: "30 8 * * 1-5", timezone: "${here}" },
  target: { sessionId: "s4f2a9c01be37" },
  message: "Summarise yesterday's merged pull requests and open review threads for the standup.\\nKeep it to five bullet points, link each pull request, and call out anything blocked for more than a day.",
});`, [
    scheduleFx({ action: ScheduleAction.CREATED, id: "a1", name: "Look at the deploy", timing: { case: "at", value: reminderIso },
      target: { kind: TargetKind.THIS }, message: "Remind me to look at the deploy and check the error rate.", state: ScheduleState.ACTIVE, nextAt: stamp(reminderAt.getTime()) }),
    scheduleFx({ action: ScheduleAction.CREATED, id: "b2", name: "Hourly build check", timing: { case: "cron", value: { expression: "0 * * * *", timezone: "Europe/Berlin" } },
      target: { kind: TargetKind.NEW }, message: "Check the project's build status and report any failures.", state: ScheduleState.ACTIVE,
      nextAt: checkHours[0], upcoming: checkHours.slice(1) }),
    scheduleFx({ ...standup, action: ScheduleAction.CREATED, state: ScheduleState.ACTIVE, nextAt: standupDays[0], upcoming: standupDays.slice(1) }),
  ], { created: 3 }),
  bot("Three schedules are set: a one-off reminder here, an hourly build check that starts a new conversation each time, and a weekday standup summary posted to the standup conversation."),
  user("Make the build check every 15 minutes, send it here, and pause the standup while I'm on holiday. Drop the deploy reminder."),
  ...scheduleCall("s2", `await schedule.update({ id: "b2", timing: { cron: "*/15 * * * *", timezone: "Europe/Berlin" }, target: { sessionId: "self" } });
await schedule.update({ id: "c3", enabled: false });
await schedule.delete({ id: "a1" });`, [
    scheduleFx({ action: ScheduleAction.UPDATED, id: "b2", name: "Hourly build check", timing: { case: "cron", value: { expression: "*/15 * * * *", timezone: "Europe/Berlin" } },
      target: { kind: TargetKind.THIS }, message: "Check the project's build status and report any failures.", state: ScheduleState.ACTIVE,
      nextAt: stamp(Math.ceil(Date.now() / 900_000) * 900_000), upcoming: [1, 2, 3].map((i) => stamp(Math.ceil(Date.now() / 900_000) * 900_000 + i * 900_000)),
      changed: [ScheduleField.TIMING, ScheduleField.TARGET],
      previous: { name: "Hourly build check", timing: { case: "cron", value: { expression: "0 * * * *", timezone: "Europe/Berlin" } },
        target: { kind: TargetKind.NEW }, message: "Check the project's build status and report any failures." } }),
    scheduleFx({ ...standup, action: ScheduleAction.PAUSED, state: ScheduleState.PAUSED }),
    scheduleFx({ action: ScheduleAction.DELETED, id: "a1", name: "Look at the deploy", timing: { case: "at", value: reminderIso },
      target: { kind: TargetKind.THIS }, message: "Remind me to look at the deploy and check the error rate.", state: ScheduleState.ACTIVE }),
  ], { updated: 2, deleted: 1 }),
  bot("The build check now runs every 15 minutes in this conversation, the standup summary is paused, and the deploy reminder is gone."),
  user("I'm back. Resume the standup."),
  ...scheduleCall("s3", `await schedule.update({ id: "c3", enabled: true });`, [
    scheduleFx({ ...standup, action: ScheduleAction.RESUMED, state: ScheduleState.ACTIVE, nextAt: standupDays[0], upcoming: standupDays.slice(1) }),
  ], { updated: 1 }),
  bot("The standup summary runs again on weekday mornings."),
];

// The skills page: a direct load, then a script that loads two.
const skillFx = (init: MessageInitShape<typeof SkillLoadSchema>) => packEffect(create(SkillLoadSchema, init));
const reviewSkill = `# Code review

The harness runs the review; you call it from the \`script\` tool. It plans
reviewers, starts and awaits them, verifies their findings, computes the
verdict and posts.

## One call

Run with \`background: true\`, so your turn is free.

\`\`\`ts
return await review.execute({ target: "pr:123" }, { post: true });
\`\`\`
`;
const skillLoad = (name: string, description: string, instructions: string, size: number, seed: string) => ({
  id: `/home/demo/.bruh/skills/${name}/SKILL.md`, name, description,
  directory: `/home/demo/.bruh/skills/${name}`, revision: hex(seed) + hex(seed + "!").slice(0, 24), size, instructions,
});
const skillTurn: Entry[] = [
  user("Review the open pull request."),
  call("k1", "skills", { action: "load", skill: "code-review" }),
  { kind: { case: "toolResult", value: {
    id: "k1", elapsedMs: 12n, output: "Skill code-review is loaded for this chat.",
    presentationJson: JSON.stringify({ kind: "skills" }),
    effects: [skillFx(skillLoad("code-review", "Review a code change with reviewers that apply core and repository rules.", reviewSkill, 9_412, "review"))],
  } } },
  bot("The review skill is loaded. Starting the review."),
  user("Also tidy the copy on the settings screen and check it in the browser."),
  call("k2", "script", { source: `await skills.load("ui-copy");
await skills.load("browser");` }),
  { kind: { case: "toolResult", value: {
    id: "k2", elapsedMs: 30n, output: "null",
    presentationJson: JSON.stringify({ kind: "code_execution", language: "typescript", source: `await skills.load("ui-copy");
await skills.load("browser");`, logs: [], calls: [] }),
    effects: [
      skillFx(skillLoad("ui-copy", "Write, review, and improve UI copy so a product feels precise and consistent.", "# UI copy\n\nSay what the control does, in the user's words.", 3_180, "copy")),
      skillFx(skillLoad("browser", "Drive Firefox: read pages as text, click, type and take screenshots.", "# Browser\n\nRead the page before you click.", 1_204, "browser")),
    ],
  } } },
  bot("Both skills are loaded."),
];

// The messages page: requests and notes sent from scripts, an awaited answer
// and a failure, then what came back, typed by the host.
const sentFx = (init: MessageInitShape<typeof MessageSentSchema>) => {
  const body = init.body ?? "";
  const answer = init.outcome?.case === "answer" ? init.outcome.value : "";
  return packEffect(create(MessageSentSchema, { size: new TextEncoder().encode(body).length, answerSize: new TextEncoder().encode(answer).length, ...init }));
};
/** A message from another agent (or, with `session`, another session's), as the host sends it: the header leads the text. */
const from = (name: string, kind: SenderKind, text: string, request = "", session = ""): Entry => {
  const header = session
    ? `[session ${kind === SenderKind.REQUEST ? "request" : "note"} #m-${request || "1"} from ${name}@6f1c3a (${session})]\n`
    : kind === SenderKind.REPLY ? `[reply from ${name} to #${request}]\n`
    : kind === SenderKind.REQUEST ? `[request #${request} from ${name}]\n`
    : `[note from ${name}]\n`;
  return { kind: { case: "message", value: { role: Message_Role.USER, text: header + text, origin: Message_Origin.AGENT,
    sender: { name, kind, request, session, header, remote: !!session } } } };
};
const script = (id: string, source: string, output: string, effects: ReturnType<typeof sentFx>[], calls: object[]): Entry[] => [
  call(id, "script", { source }),
  { kind: { case: "toolResult", value: {
    id, elapsedMs: 840n, output,
    presentationJson: JSON.stringify({ kind: "code_execution", language: "typescript", source, logs: [], calls }),
    effects,
  } } },
];
const reviewBrief = `Review CHANGELOG.md for 0.14 against the commits since v0.13.0.

- Every user-visible change has an entry, in the user's words.
- Breaking changes are listed first, with what to do.
- No internal refactors.

Reply with the entries you would change and why.`;
const docsNote = "0.14 ships today at 16:00. The settings and schedule pages changed; screenshots in docs/settings.md are stale.";
const testsAnswer = `settings: 48 passed, 0 failed (3.1 s).
The dropdown regression test from #412 is in and passing.`;
const sendSource = `await agents.send({ to: "reviewer", message: ${JSON.stringify(reviewBrief)} });
await sessions.send({ id: "s9f2c41e0a7b5", message: ${JSON.stringify(docsNote)} });`;
const askSource = `const results = await Promise.allSettled([
  agents.ask("tests", "Run the settings suite and report failures."),
  agents.ask("navigation", "Check keyboard navigation in the drawer."),
]);
return results.map((r) => r.status === "fulfilled" ? r : { status: r.status, reason: r.reason.message });`;
const messageTurn: Entry[] = [
  user("Get the release notes reviewed, check the tests, and let the docs session know we ship today."),
  ...script("m1", sendSource, "null", [
    sentFx({ to: { case: "agent", value: "reviewer" }, kind: SentKind.REQUEST, request: "1", body: reviewBrief }),
    sentFx({ to: { case: "session", value: { id: "s9f2c41e0a7b5", title: "Docs site" } }, kind: SentKind.NOTE, body: docsNote }),
  ], [
    { name: "agents.send", arguments: JSON.stringify({ to: "reviewer", message: reviewBrief }), result: "Request #1 queued for reviewer. Its final reply will arrive in your inbox.", is_error: false, elapsed_ms: 4 },
    { name: "sessions.send", arguments: JSON.stringify({ id: "s9f2c41e0a7b5", message: docsNote }), result: JSON.stringify({ requestId: "5d0f2a64-9c1e-4f7b-8a3d-2e6b1c9f0a47", kind: "note", status: "queued" }), is_error: false, elapsed_ms: 9 },
  ]),
  ...script("m2", askSource, JSON.stringify([{ status: "fulfilled", value: testsAnswer }, { status: "rejected", reason: "navigation stopped: Provider returned 429 (rate limited)." }]), [
    sentFx({ to: { case: "agent", value: "tests" }, kind: SentKind.REQUEST, request: "2", body: "Run the settings suite and report failures.", awaited: true, outcome: { case: "answer", value: testsAnswer } }),
    sentFx({ to: { case: "agent", value: "navigation" }, kind: SentKind.REQUEST, request: "3", body: "Check keyboard navigation in the drawer.", awaited: true, outcome: { case: "failure", value: "navigation stopped: Provider returned 429 (rate limited)." } }),
  ], [
    { name: "agents.ask", arguments: JSON.stringify({ name: "tests", message: "Run the settings suite and report failures." }), result: JSON.stringify({ handoff: 1, request: 2 }), is_error: false, elapsed_ms: 3 },
    { name: "agents.ask", arguments: JSON.stringify({ name: "navigation", message: "Check keyboard navigation in the drawer." }), result: JSON.stringify({ handoff: 2, request: 3 }), is_error: false, elapsed_ms: 3 },
  ]),
  bot("Tests pass. The navigation check failed on a rate limit; I'll retry it after the review."),
  from("reviewer", SenderKind.REPLY, `Two entries need changes:

1. **Schedules** — say what users can do now ("pause and resume a schedule"), not "schedule actions".
2. The \`--cwd\` change is breaking; move it to the top with the migration line.`, "1"),
  from("root", SenderKind.NOTE, "Thanks. I'll refresh the settings screenshots before 16:00.", "", "s9f2c41e0a7b5"),
  bot("Both changelog fixes are applied, and the docs session is on the screenshots."),
];
// The activity page (RFC 0036): scripts summarized by what their calls did,
// with the ScriptActivity effect core would attach.
const act = (name: string, args: object, result: string, is_error = false, elapsed_ms = 12) =>
  ({ name, arguments: JSON.stringify(args), result, is_error, elapsed_ms });
type Group = MessageInitShape<typeof ActivityGroupSchema>;
type Action = MessageInitShape<typeof ExploreActionSchema>;
const readAt = (path: string, call?: number, lines?: string): Action => ({ action: { case: "read", value: { path, lines } }, call });
const searchAt = (pattern: string, paths: string[], call?: number, glob?: string): Action => ({ action: { case: "search", value: { pattern, paths, glob } }, call });
const listAt = (path: string, call?: number, pattern?: string): Action => ({ action: { case: "list", value: { path, pattern } }, call });
const activityScript = (id: string, source: string, init: {
  calls: object[]; groups: Group[]; files?: object[]; effects?: ReturnType<typeof packEffect>[];
  omitted?: { calls: number; failed: number }; value?: unknown; error?: string; elapsedMs?: bigint;
}): Entry[] => [
  call(id, "script", { source }),
  { kind: { case: "toolResult", value: {
    id, elapsedMs: init.elapsedMs ?? 1_240n, isError: !!init.error,
    effects: [...init.effects ?? [], packEffect(create(ScriptActivitySchema, { groups: init.groups }))],
    presentationJson: JSON.stringify({
      kind: "code_execution", language: "typescript", source, logs: [], value: init.value, error: init.error ?? null,
      calls: init.calls, files: init.files, omitted: init.omitted,
    }),
  } } },
];
const settingsSrc = `import { useDismiss } from "@/hooks/use-dismiss";

export function SettingsPanel({ onClose }: Props) {
  const ref = useDismiss(onClose);
  return <form ref={ref} onBlur={onClose}>`;
const exploreSource = `const [panel, dismiss] = await Promise.all([
  read("src/components/settings.tsx"),
  read("src/hooks/use-dismiss.ts"),
]);
const hits = await bash("rg -n 'onBlur|onClose' src --type ts; rg -n useDismiss src; ls src/components");
const focus = await bash("sed -n 1,40p src/lib/focus.ts");
return { hits: hits.stdout.split("\\n").length };`;
const exploreCalls = [
  act("read", { path: "src/components/settings.tsx" }, settingsSrc, false, 3),
  act("read", { path: "src/hooks/use-dismiss.ts" }, "export function useDismiss(onDismiss: () => void) { … }", false, 2),
  act("bash", { command: "rg -n 'onBlur|onClose' src --type ts; rg -n useDismiss src; ls src/components" }, "src/components/settings.tsx:24:  onBlur={onClose}\nsrc/components/drawer.tsx:12:  onClose={onClose}\nsrc/components/settings.tsx:1:import { useDismiss }\n…", false, 48),
  act("bash", { command: "sed -n 1,40p src/lib/focus.ts" }, "export const within = (root: Element, el: Element | null) => !!el && root.contains(el);", false, 9),
];
const exploreActivity: Group[] = [{ kind: Kind.EXPLORE, calls: 4, itemized: [0, 1, 2, 3], explore: [
  readAt("src/components/settings.tsx", 0),
  readAt("src/hooks/use-dismiss.ts", 1),
  searchAt("onBlur|onClose", ["src"], 2, "--type ts"),
  searchAt("useDismiss", ["src"], 2),
  listAt("src/components", 2),
  readAt("src/lib/focus.ts", 3, "1-40"),
] }];

const fixSource = `const p = "src/components/settings.tsx";
await read(p);
await edit(p, "<form ref={ref} onBlur={onClose}>", "<form ref={ref} onBlur={(e) => within(e.currentTarget, e.relatedTarget) || onClose()}>");
await edit("src/components/settings.test.tsx", T.anchor, T.test);
const types = await bash("npm run typecheck");
const tests = await bash("npx vitest run settings");
return { types: types.exitCode, tests: tests.exitCode };`;
const fixCalls = [
  act("read", { path: "src/components/settings.tsx" }, settingsSrc, false, 2),
  act("edit", { path: "src/components/settings.tsx" }, "Edited src/components/settings.tsx (1 replacement at line 24)", false, 5),
  act("edit", { path: "src/components/settings.test.tsx" }, "Edited src/components/settings.test.tsx (1 replacement at line 38)", false, 4),
  act("bash", { command: "npm run typecheck" }, "src/components/settings.tsx(24,58): error TS2304: Cannot find name 'within'.\n(exit 2)", true, 3_900),
  act("bash", { command: "npx vitest run settings" }, " ✓ src/components/settings.test.tsx (7 tests) 41ms\n\n Test Files  1 passed (1)\n      Tests  7 passed (7)", false, 2_310),
];
const fixFiles = [
  { path: "src/components/settings.tsx", added: 1, removed: 1, lines: [
    { kind: "context", line: 23, text: "  const ref = useDismiss(onClose);" },
    { kind: "removed", line: 24, text: "  return <form ref={ref} onBlur={onClose}>" },
    { kind: "added", line: 24, text: "  return <form ref={ref} onBlur={(e) => within(e.currentTarget, e.relatedTarget) || onClose()}>" },
  ] },
  { path: "src/components/settings.test.tsx", added: 6, removed: 0, lines: [
    { kind: "context", line: 37, text: "  });" },
    { kind: "added", line: 38, text: "  it(\"stays open while focus moves to the theme picker\", async () => {" },
    { kind: "added", line: 39, text: "    render(<SettingsPanel onClose={onClose} />);" },
    { kind: "added", line: 40, text: "    await user.click(screen.getByRole(\"combobox\", { name: \"Theme\" }));" },
    { kind: "added", line: 41, text: "    expect(onClose).not.toHaveBeenCalled();" },
    { kind: "added", line: 42, text: "  });" },
    { kind: "added", line: 43, text: "" },
  ] },
];
const fixActivity: Group[] = [
  { kind: Kind.EXPLORE, calls: 1, itemized: [0], explore: [readAt("src/components/settings.tsx", 0)] },
  { kind: Kind.EDIT, calls: 2, itemized: [1, 2] },
  { kind: Kind.COMMAND, calls: 1, failed: 1, itemized: [3], commands: [{ command: "npm run typecheck", exit: 2, call: 3 }] },
  { kind: Kind.TEST, calls: 1, itemized: [4] },
];
const fixTests = testFx({
  runner: Runner.VITEST, passed: 7, failed: 0, skipped: 0, durationMs: 41,
  suites: [{ name: "src/components/settings.test.tsx", failed: false, counts: { passed: 7, failed: 0, skipped: 0 }, durationMs: 41 }],
});

const shipSource = `await bash("git diff --stat");
await bash("git add -A && git commit -m 'Keep the settings panel open while focus moves inside it'");
await bash("git push");`;
const shipHash = "9b2e41f07c3d5a8e6f1b0c9d8e7f6a5b4c3d2e1f";
const shipCalls = [
  act("bash", { command: "git diff --stat" }, " src/components/settings.test.tsx | 6 ++++++\n src/components/settings.tsx      | 2 +-\n 2 files changed, 7 insertions(+), 1 deletion(-)", false, 31),
  act("bash", { command: "git add -A && git commit -m 'Keep the settings panel open while focus moves inside it'" }, "[main 9b2e41f] Keep the settings panel open while focus moves inside it\n 2 files changed, 7 insertions(+), 1 deletion(-)", false, 212),
  act("bash", { command: "git push" }, "To github.com:demo/app.git\n   4f1c2ab..9b2e41f  main -> main", false, 1_480),
];
const shipActivity: Group[] = [
  { kind: Kind.COMMAND, calls: 1, itemized: [0], commands: [{ command: "git diff --stat", exit: 0, call: 0 }] },
  { kind: Kind.COMMIT, calls: 1, itemized: [1] },
  { kind: Kind.PUSH, calls: 1, itemized: [2] },
];
const shipEffects = [
  commitFx({
    hash: shipHash, branch: "main", subject: "Keep the settings panel open while focus moves inside it",
    body: "Close only when focus leaves the form, not when it moves to the theme picker.",
    author: "Demo Person", email: "demo@example.com", date: new Date(at(-1)).toISOString(),
    files: [
      { path: "src/components/settings.tsx", status: FileStatus.MODIFIED, added: 1, removed: 1 },
      { path: "src/components/settings.test.tsx", status: FileStatus.MODIFIED, added: 6, removed: 0 },
    ], added: 7, removed: 1,
  }),
  pushFx({ remote: "origin", branch: "main", from: "4f1c2ab9d0e17c3b5a8f6e2d1c0b9a8f7e6d5c4b", to: shipHash, commits: [shipHash] }),
];

const houseSource = `await agents.send({ to: "reviewer", message: "Review 9b2e41f for focus regressions." });
await agents.send({ to: "docs", message: "The settings panel no longer closes on the theme picker." });
for (const zone of ["office", "hall", "kitchen"]) await zigbee.list_devices({ zone });
await browser.navigate("https://github.com/demo/app/actions");
await browser.navigate("https://github.com/demo/app/pull/412");
return await browser.text();`;
const houseCalls = [
  act("agents.send", { to: "reviewer", message: "Review 9b2e41f for focus regressions." }, "Request #4 queued for reviewer.", false, 4),
  act("agents.send", { to: "docs", message: "The settings panel no longer closes on the theme picker." }, "Note delivered to docs.", false, 3),
  act("zigbee.list_devices", { zone: "office" }, JSON.stringify([{ name: "desk lamp", state: "on" }]), false, 120),
  act("zigbee.list_devices", { zone: "hall" }, JSON.stringify([{ name: "ceiling", state: "off" }]), false, 95),
  act("zigbee.list_devices", { zone: "kitchen" }, "zigbee: zone kitchen is not paired", true, 30),
  act("browser", { action: "navigate", url: "https://github.com/demo/app/actions" }, "Actions · demo/app", false, 1_900),
  act("browser", { action: "navigate", url: "https://github.com/demo/app/pull/412" }, "Keep the settings panel open · Pull Request #412", false, 1_400),
  act("browser", { action: "text" }, "All checks have passed", false, 220),
];
const houseActivity: Group[] = [
  { kind: Kind.MESSAGE, calls: 2, itemized: [0, 1] },
  { kind: Kind.TOOL, name: "zigbee.list_devices", calls: 3, failed: 1, itemized: [2, 3, 4] },
  { kind: Kind.BROWSER, calls: 3, itemized: [5, 6, 7], pages: ["https://github.com/demo/app/actions", "https://github.com/demo/app/pull/412"] },
];
const houseEffects = [
  sentFx({ to: { case: "agent", value: "reviewer" }, kind: SentKind.REQUEST, request: "4", body: "Review 9b2e41f for focus regressions." }),
  sentFx({ to: { case: "agent", value: "docs" }, kind: SentKind.NOTE, body: "The settings panel no longer closes on the theme picker." }),
];

// One script with the effects the others lack: several commits and pushes, a
// skill, agents and a schedule.
const releaseSource = `await skills.load("code-review");
await bash("git commit -am 'Bump the version to 0.14.0'");
await bash("git commit -am 'Changelog for 0.14'");
await bash("git push origin main");
await bash("git push origin main:release-0.14");
await Promise.all(crew.map((agent) => agents.spawn(agent)));
await schedule.create({ name: "Hourly build check", cron: "0 * * * *" });`;
const releaseCrew = [
  { name: "accessibility", task: "Check focus order and screen reader labels in the settings panel.\nReport each control that has no accessible name." },
  { name: "regressions", model: "aurora-2-lite", task: "Find missing regression tests for the focus fix." },
];
const [bumpHash, notesHash] = [hex("bump 0.14"), hex("changelog 0.14")];
const releaseCalls = [
  act("skills.load", { skill: "code-review" }, "Skill code-review is loaded for this chat.", false, 12),
  act("bash", { command: "git commit -am 'Bump the version to 0.14.0'" }, `[main ${bumpHash.slice(0, 7)}] Bump the version to 0.14.0\n 2 files changed, 2 insertions(+), 2 deletions(-)`, false, 190),
  act("bash", { command: "git commit -am 'Changelog for 0.14'" }, `[main ${notesHash.slice(0, 7)}] Changelog for 0.14\n 1 file changed, 14 insertions(+)`, false, 170),
  act("bash", { command: "git push origin main" }, `To github.com:demo/app.git\n   ${shipHash.slice(0, 7)}..${notesHash.slice(0, 7)}  main -> main`, false, 1_390),
  act("bash", { command: "git push origin main:release-0.14" }, "To github.com:demo/app.git\n * [new branch]      main -> release-0.14", false, 1_260),
  ...releaseCrew.map((agent) => act("agents.spawn", agent, `Created ${agent.name}; its task is queued.`, false, 80)),
  act("schedule.create", { name: "Hourly build check", cron: "0 * * * *" }, "Created schedule b2.", false, 9),
];
const releaseActivity: Group[] = [
  { kind: Kind.SKILL, calls: 1, itemized: [0] },
  { kind: Kind.COMMIT, calls: 2, itemized: [1, 2] },
  { kind: Kind.PUSH, calls: 2, itemized: [3, 4] },
  { kind: Kind.SPAWN, calls: 2, itemized: [5, 6] },
  { kind: Kind.SCHEDULE, calls: 1, itemized: [7] },
];
const releaseEffects = [
  skillFx(skillLoad("code-review", "Review a code change with reviewers that apply core and repository rules.", reviewSkill, 9_412, "review")),
  commitFx({
    hash: bumpHash, branch: "main", subject: "Bump the version to 0.14.0", author: "Demo Person", email: "demo@example.com", date: new Date(at(-1)).toISOString(),
    files: [{ path: "package.json", status: FileStatus.MODIFIED, added: 1, removed: 1 }, { path: "package-lock.json", status: FileStatus.MODIFIED, added: 1, removed: 1 }], added: 2, removed: 2,
  }),
  commitFx({
    hash: notesHash, branch: "main", subject: "Changelog for 0.14", author: "Demo Person", email: "demo@example.com", date: new Date(at(-1)).toISOString(),
    files: [{ path: "CHANGELOG.md", status: FileStatus.MODIFIED, added: 14, removed: 0 }], added: 14, removed: 0,
  }),
  pushFx({ remote: "origin", branch: "main", from: shipHash, to: notesHash, commits: [bumpHash, notesHash] }),
  pushFx({ remote: "origin", branch: "release-0.14", to: notesHash, commits: [bumpHash, notesHash] }),
  scheduleFx({ action: ScheduleAction.CREATED, id: "b2", name: "Hourly build check", timing: { case: "cron", value: { expression: "0 * * * *", timezone: "Europe/Berlin" } },
    target: { kind: TargetKind.NEW }, message: "Check the project's build status and report any failures.", state: ScheduleState.ACTIVE,
    nextAt: hourly(4)[0], upcoming: hourly(4).slice(1) }),
];

// The sweep makes 67 calls; its result itemizes the first 25 (a real audit,
// 128) and counts the rest, which the call log pages (listExecutionCalls).
const sweepNames = [
  "button", "dialog", "drawer", "menu", "popover", "select", "tabs", "tooltip",
  "accordion", "alert", "avatar", "badge", "breadcrumb", "calendar", "card", "carousel", "checkbox",
  "collapsible", "combobox", "command", "context-menu", "date-picker", "dropdown", "hover-card", "input", "sheet",
];
const sweepPaths = sweepNames.map((n) => `src/components/${n}.tsx`);
// The first eight close on blur; after them, every third does not.
const sweepMatches = (i: number) => i < 8 || (i - 8) % 3 !== 2;
const SWEEP_ITEMIZED = 25;
type Logged = { call: ReturnType<typeof act>; kind: Kind };
const sweepLog: Logged[] = [{ call: act("fs.glob", { pattern: "src/components/*.tsx" }, JSON.stringify(sweepPaths), false, 2), kind: Kind.EXPLORE }];
sweepPaths.forEach((path, i) => {
  sweepLog.push({ call: act("read.text", { path }, sweepMatches(i) ? "…onBlur={onClose}…" : "…", false, 1), kind: Kind.EXPLORE });
  if (!sweepMatches(i)) return;
  sweepLog.push({ call: act("edit", { path }, `Edited ${path} (1 replacement at line ${10 + i})`, false, 3), kind: Kind.EDIT });
  const lint = i === 5;
  sweepLog.push({ call: act("bash", { command: `npx eslint ${path}` }, lint ? `${path}\n  14:7  error  'closeOutside' is not defined  no-undef\n\n✖ 1 problem (1 error, 0 warnings)\n(exit 1)` : "", lint, 640), kind: Kind.COMMAND });
});
const sweepSource = `for (const path of globSync("src/components/*.tsx")) {
  const text = read.text(path);
  if (!text.includes("onBlur={onClose}")) continue;
  await edit(path, "onBlur={onClose}", "onBlur={closeOutside(onClose)}");
  await bash(\`npx eslint \${path}\`);
}`;
const sweepCalls = sweepLog.slice(0, SWEEP_ITEMIZED).map((s) => s.call);
/** A sweep group as core would count it: every call, the itemized ones by index. */
const sweepGroup = (kind: Kind): { kind: Kind; calls: number; failed: number; itemized: number[] } => {
  const of = sweepLog.map((s, i) => ({ ...s, i })).filter((s) => s.kind === kind);
  return { kind, calls: of.length, failed: of.filter((s) => s.call.is_error).length, itemized: of.filter((s) => s.i < SWEEP_ITEMIZED).map((s) => s.i) };
};
const ordinalOf = (call: ReturnType<typeof act>) => {
  const i = sweepLog.findIndex((s) => s.call === call);
  return i < SWEEP_ITEMIZED ? i : undefined;
};
// Lists are bounded: 24 explore actions, 16 commands, the rest counted.
const sweepActions = [listAt("src/components", 0, "*.tsx"), ...sweepLog.filter((s) => s.call.name === "read.text").map((s) => readAt(JSON.parse(s.call.arguments).path, ordinalOf(s.call)))];
const sweepCommands = sweepLog.filter((s) => s.kind === Kind.COMMAND).map((s) => ({
  command: JSON.parse(s.call.arguments).command as string, exit: s.call.is_error ? 1 : 0, call: ordinalOf(s.call),
}));
const sweepActivity: Group[] = [
  { ...sweepGroup(Kind.EXPLORE), explore: sweepActions.slice(0, 24), exploreOmitted: sweepActions.length - 24 },
  sweepGroup(Kind.EDIT),
  { ...sweepGroup(Kind.COMMAND), commands: sweepCommands.slice(0, 16), commandsOmitted: sweepCommands.length - 16 },
];
const sweepDiffs = sweepPaths.flatMap((path, i) => sweepMatches(i) ? [{ path, added: 1, removed: 1, lines: [
  { kind: "removed", line: 10 + i, text: "    onBlur={onClose}" },
  { kind: "added", line: 10 + i, text: "    onBlur={closeOutside(onClose)}" },
] }] : []);
const sweepOmitted = { calls: sweepLog.length - SWEEP_ITEMIZED, failed: sweepLog.slice(SWEEP_ITEMIZED).filter((s) => s.call.is_error).length };
/** What the call log holds, by script call id: the activity scene's sweep. */
const callLogs: Record<string, Logged[]> = { a5: sweepLog };

const activityTurn: Entry[] = [
  user("Why does the settings panel close when I open the theme picker?"),
  ...activityScript("a1", exploreSource, { calls: exploreCalls, groups: exploreActivity, value: { hits: 6 }, elapsedMs: 310n }),
  bot("The form closes on any `blur`, and opening the picker moves focus to its trigger. `focus.ts` already has `within`, which is what the handler should check."),
  user("Fix it, add a test, and check it."),
  ...activityScript("a2", fixSource, { calls: fixCalls, groups: fixActivity, files: fixFiles, effects: [fixTests], value: { types: 2, tests: 0 }, elapsedMs: 6_480n }),
  bot("The test passes, but the typecheck fails: `within` is not imported yet. I added the import; typecheck is clean now."),
  user("Ship it."),
  ...activityScript("a3", shipSource, { calls: shipCalls, groups: shipActivity, effects: shipEffects, elapsedMs: 1_790n }),
  user("Let the reviewer and docs know, check the lights, and look at CI."),
  ...activityScript("a4", houseSource, { calls: houseCalls, groups: houseActivity, effects: houseEffects, value: "All checks have passed", elapsedMs: 3_820n }),
  bot("Reviewer and docs have it. The kitchen zone isn't paired; office and hall are fine. CI is green on #412."),
  user("Cut 0.14: bump, changelog, push, and get the release checks going."),
  ...activityScript("a6", releaseSource, { calls: releaseCalls, groups: releaseActivity, effects: releaseEffects, elapsedMs: 3_410n }),
  bot("0.14.0 is on `main` and `release-0.14`. Two agents are checking it, and the build is checked every hour."),
  user("Use closeOutside in every component that closes on blur."),
  ...activityScript("a5", sweepSource, { calls: sweepCalls, groups: sweepActivity, files: sweepDiffs, omitted: sweepOmitted, elapsedMs: 9_120n }),
  bot("Twenty components switched; six had no `onBlur={onClose}`. `select.tsx` fails lint: it needs the import."),
];

const messageCrew = [
  { name: "reviewer", number: "1", request: reviewBrief, said: "Two entries need changes." },
  { name: "tests", number: "2", request: "Run the settings suite and report failures.", said: testsAnswer },
  { name: "navigation", number: "3", request: "Check keyboard navigation in the drawer.", said: "", lastError: "Provider returned 429 (rate limited)." },
];

// The agents page: a busy root with three sub-agents and background tasks.
const crew = [
  { name: "visuals", model: "aurora-2-lite", request: "Tidy spacing in the sidebar and check both themes.", said: "Spacing and contrast are updated in both themes." },
  { name: "tests", model: "aurora-2-lite", request: "Run the settings panel tests and report failures.", said: "Running the suite.",
    state: AgentState.RUNNING, activity: { tool: "bash", args: JSON.stringify({ command: "npm test -- --run settings" }) } },
  { name: "navigation", model: "aurora-2-pro", request: "Check keyboard navigation in the drawer.", said: "Starting with focus order.",
    lastError: "Provider returned 429 (rate limited)." },
];
const job = (id: bigint, command: string, elapsedMs: bigint, state = TaskStateKind.RUNNING) =>
  ({ id, state, elapsedMs, ready: state === TaskStateKind.FINISHED, tool: "bash", args: JSON.stringify({ command }) });
const tasks = [job(1n, "npm run dev", 94_000n), job(2n, "npm test -- --watch", 41_000n), job(3n, "npm run lint", 12_000n, TaskStateKind.FINISHED), job(4n, "cargo test --workspace", 312_000n, TaskStateKind.FINISHED)];

// PROTOTYPE, the panel page: a release run by a tree of agents, and what they publish.
type Member = Status & { name: string; request?: string; said?: string };
const panelRoot: Member = {
  name: "root", state: AgentState.RUNNING, turnElapsedMs: 194_000n, turnCalls: 31, contextTokens: 128_000n,
  cost: { steps: 41, freshInput: 120_000n, cachedInput: 1_400_000n, output: 31_000n },
};
const squad: Member[] = [
  { name: "research", parent: "root", depth: 1, provider: { type: kind("meridian"), name: "default" }, model: "meridian-1.5-sol", effort: "medium",
    state: AgentState.RUNNING, turnElapsedMs: 48_000n, turnCalls: 9, answering: ["root"], contextTokens: 61_000n, contextWindow: 400_000n,
    cost: { steps: 14, freshInput: 52_000n, cachedInput: 180_000n, output: 9_100n },
    request: "Read the upstream changelogs for the bumped crates and flag anything that affects us.", said: "Reading tokio's release notes." },
  { name: "changelog", parent: "research", depth: 2, model: "aurora-2-lite", effort: "low", lastReply: "Drafted 14 entries from 37 commits.",
    contextTokens: 22_000n, cost: { steps: 6, freshInput: 18_000n, cachedInput: 40_000n, output: 6_200n },
    request: "Draft CHANGELOG entries from the commits since 0.13.", said: "Drafted 14 entries from 37 commits." },
  { name: "tests", parent: "root", depth: 1, model: "aurora-2-lite", effort: "low", state: AgentState.RUNNING, turnElapsedMs: 131_000n, turnCalls: 4, bgTasks: 1,
    answering: ["root"], contextTokens: 138_000n, cost: { steps: 8, freshInput: 40_000n, cachedInput: 410_000n, output: 3_900n },
    request: "Run the whole test suite and triage failures.", said: "Running the suite." },
  { name: "flaky-hunt", parent: "tests", depth: 2, model: "aurora-2-lite", effort: "medium", state: AgentState.RUNNING, turnElapsedMs: 52_000n, turnCalls: 6,
    answering: ["tests"], contextTokens: 31_000n, cost: { steps: 5, freshInput: 12_000n, cachedInput: 60_000n, output: 2_100n },
    request: "Find out whether web::rpc::watch_resumes is flaky.", said: "Looping it." },
  { name: "snapshots", parent: "tests", depth: 2, model: "aurora-2-lite", effort: "low", lastReply: "The table snapshot changed on purpose; updated it.",
    contextTokens: 18_000n, cost: { steps: 4, freshInput: 9_000n, cachedInput: 21_000n, output: 1_800n },
    request: "Check whether tui::markdown::table_wraps changed on purpose.", said: "It did; snapshot updated." },
  { name: "review", parent: "root", depth: 1, model: "aurora-2-max", effort: "xhigh", state: AgentState.PAUSED,
    pausedReason: "needs your OK to force-push release/0.14", contextTokens: 88_000n,
    cost: { steps: 11, freshInput: 70_000n, cachedInput: 260_000n, output: 14_800n },
    request: "Review the release diff.", said: "Two nits fixed; the branch needs a force-push." },
  { name: "bench", parent: "root", depth: 1, provider: { type: kind("cobalt"), name: "default" }, model: "cobalt-4-flash", effort: "",
    lastError: "Provider returned 429 (rate limited).", contextTokens: 12_000n, contextWindow: 1_000_000n,
    cost: { steps: 3, freshInput: 9_000n, cachedInput: 8_000n, output: 1_100n },
    request: "Run the benchmarks against 0.13.", said: "Three of five benchmarks are in." },
];
const memberStatus = (m: Member): Status => {
  const { request: _r, said: _s, ...status } = m;
  return m.name === "root" ? statusOf("panel", status)
    : statusOf("panel", { state: AgentState.IDLE, phase: Phase.IDLE, activity: undefined, execution: undefined, ...status });
};

/** What each running agent does, over and over: streamed text, or a tool call, for so long. */
type Step = { stream: AgentLiveStep_Kind.REASONING | AgentLiveStep_Kind.RESPONDING; ms: number } | { tool: string; args: object; ms: number };
const think = (ms: number): Step => ({ stream: AgentLiveStep_Kind.REASONING, ms });
const say_ = (ms: number): Step => ({ stream: AgentLiveStep_Kind.RESPONDING, ms });
const loops: Record<string, Step[]> = {
  root: [{ tool: "script", args: { source: "await panel.set({ id: \"plan\", … })" }, ms: 2_500 }, think(4_000),
    { tool: "agents", args: { action: "ask", to: "tests", message: "How many failures so far?" }, ms: 5_000 }, say_(2_500)],
  research: [think(5_000), { tool: "browser", args: { url: "https://tokio.rs/blog/2025-tokio-1-44" }, ms: 3_000 }, think(4_000),
    { tool: "read", args: { path: "notes/upstream.md" }, ms: 1_500 }, { tool: "browser", args: { url: "https://github.com/rustls/rustls/releases" }, ms: 2_500 }],
  tests: [{ tool: "bash", args: { command: "cargo test --workspace -j 4" }, ms: 9_000 }, think(2_500),
    { tool: "agents", args: { action: "create", name: "flaky-hunt", task: "Loop watch_resumes" }, ms: 1_200 }, { tool: "bash", args: { command: "cargo test -p web -- --nocapture" }, ms: 6_000 }],
  "flaky-hunt": [{ tool: "bash", args: { command: "for i in $(seq 50); do cargo test -q -p web watch_resumes || break; done" }, ms: 7_000 },
    think(3_000), { tool: "grep", args: { pattern: "bind\\(\"127.0.0.1:0\"\\)" }, ms: 1_200 }, say_(2_000)],
};
const sim = new Map<string, { step: number; left: number; start: number }>();
const rand = (lo: number, hi: number) => lo + Math.floor(Math.random() * (hi - lo));
function advance(m: Member, dt: number): boolean {
  const steps = loops[m.name];
  if (!steps || m.state !== AgentState.RUNNING) return false;
  let s = sim.get(m.name);
  const begin = (i: number) => {
    const step = steps[i % steps.length];
    s!.step = i % steps.length;
    s!.left = step.ms;
    m.contextTokens = (m.contextTokens ?? 0n) + BigInt(rand(400, 2_400));
    const c = (m.cost ??= { steps: 0 });
    c.steps = (c.steps ?? 0) + 1;
    c.freshInput = (c.freshInput ?? 0n) + BigInt(rand(800, 3_000));
    c.cachedInput = (c.cachedInput ?? 0n) + BigInt(rand(1_000, 5_000));
    if ("tool" in step) {
      m.turnCalls = (m.turnCalls ?? 0) + 1;
      m.phase = Phase.RUNNING_TOOLS;
      m.activity = { tool: step.tool, args: JSON.stringify(step.args) };
      m.liveStep = { kind: AgentLiveStep_Kind.RUNNING_TOOLS, runningTools: 1 };
    } else {
      m.phase = Phase.AWAITING_PROVIDER;
      m.activity = undefined;
      m.liveStep = { kind: step.stream, streamBytes: 0n };
    }
  };
  if (!s) {
    s = { step: 0, left: 0, start: Date.now() - Number(m.turnElapsedMs ?? 0n) };
    sim.set(m.name, s);
    begin(0);
  }
  s.left -= dt;
  if (s.left <= 0) begin(s.step + 1);
  const step = steps[s.step];
  if ("stream" in step && m.liveStep) {
    const bytes = rand(60, 420);
    m.liveStep = { ...m.liveStep, streamBytes: (m.liveStep.streamBytes ?? 0n) + BigInt(bytes) };
    m.cost!.output = (m.cost!.output ?? 0n) + BigInt(Math.round(bytes / 4));
  }
  m.turnElapsedMs = BigInt(Date.now() - s.start);
  return true;
}

/** The panel page's agents' published sections, and a clock that moves them on. */
const panelNow = Date.now();
const testNames = ["core::journal::replay", "core::input::queue", "script::admission", "web::rpc::watch", "tui::markdown::stream", "agents::tree"];
let testsDone = 142, testsFailed = 3, tick = 0, idleTicks = 0;
function publishedPanel(): Panel {
  const testsOver = testsDone >= 180;
  const step = (text: string, state: StepState, note?: string) => ({ text, state, note });
  return create(PanelSchema, { sections: [
    { id: "plan", title: "Release 0.14", agent: "root", updatedAt: BigInt(testsOver ? Date.now() : panelNow - 40_000),
      badge: testsOver ? { text: "needs you", tone: Tone.WARN } : { text: "on track", tone: Tone.GOOD },
      blocks: [
        { kind: { case: "checklist", value: { items: [
          step("Bump workspace versions", StepState.DONE),
          step("Draft the changelog", StepState.DONE, "14 entries"),
          step("Run the full test suite", testsOver ? StepState.DONE : StepState.DOING, `${testsDone}/180`),
          step("Review the release diff", StepState.DOING, "waiting on you"),
          step("Benchmarks against 0.13", StepState.FAILED, "rate limited"),
          step("Tag v0.14.0 and push", StepState.TODO),
          step("Announce", StepState.SKIPPED),
        ] } } },
        { kind: { case: "fields", value: { rows: [
          { label: "Branch", value: "release/0.14", mono: true },
          { label: "PR", value: "#231 · Release 0.14" },
          { label: "CI", value: "3 of 4 checks green", tone: Tone.WARN },
        ] } } },
      ] },
    { id: "tests", title: "Test suite", agent: "tests", updatedAt: BigInt(Date.now() - 2_000),
      badge: testsOver ? { text: "done", tone: testsFailed ? Tone.BAD : Tone.GOOD } : { text: "running", tone: Tone.INFO },
      blocks: [
        { kind: { case: "progress", value: { label: "cargo test --workspace", value: testsDone, max: 180,
          note: testsOver ? "Finished in 4m 12s." : `About ${Math.ceil((180 - testsDone) / 18)} min left`, tone: testsOver ? (testsFailed ? Tone.BAD : Tone.GOOD) : undefined } } },
        { kind: { case: "stats", value: { items: [
          { label: "passed", value: String(testsDone - testsFailed - 4), tone: Tone.GOOD },
          { label: "failed", value: String(testsFailed), tone: testsFailed ? Tone.BAD : undefined },
          { label: "skipped", value: "4" },
        ] } } },
        { kind: { case: "list", value: { items: [
          { text: "`core::journal::replay_after_crash`", tone: Tone.BAD, note: "timed out after 30s" },
          { text: "`web::rpc::watch_resumes`", tone: Tone.BAD, note: "flaky? flaky-hunt is looping it" },
          { text: "`tui::markdown::table_wraps`", tone: Tone.BAD, note: "snapshot changed" },
          ...(testsFailed > 3 ? [{ text: "`agents::tree::delete_cascades`", tone: Tone.BAD, note: "new" }] : []),
        ] } } },
      ] },
    { id: "rollout", title: "Sandbox rollout", agent: "root", updatedAt: BigInt(panelNow - 48_000), badge: { text: "7/13 on", tone: Tone.WARN },
      blocks: [
        { kind: { case: "progress", value: { label: "Internal clusters with sandboxes", value: 7, max: 13 } } },
        { kind: { case: "text", value: { text: "Now: agentic-workshop rolling (switched 18:21 UTC)" } } },
        { kind: { case: "checklist", value: { items: [
          step("adp-production (canary)", StepState.DONE, "AWS · prod-d6kjl4h19241bg3 · adp-production-sandbox-on · clean"),
          step("fis-demo", StepState.DONE, "AWS · scale-out-subagents-sandbox-on · repaired 12:09 after a stuck node group"),
          step("agentic-workshop", StepState.DOING, "AWS · adp-production-sandbox-on · switched 18:21, waiting on system pods"),
          step("adp-production-gcp", StepState.TODO, "GCP · K8s 1.36→1.37 (CP+nodes), then gcp-sandbox-on (#34832)"),
          step("redpanda-adp-dev (LiveRamp)", StepState.TODO, "GCP · 1.35→1.36→1.37 (CP+nodes), then gcp-sandbox-on"),
          step("orange-urban-tiger", StepState.TODO, "BYOC 39712765970 · BYOC apply, access entries, CP 1.36→1.37, sandbox"),
          step("customer clusters (GF, Fastweb, Aximsoft, Chainlink)", StepState.SKIPPED, "TJ / Sales decide per customer"),
        ] } } },
        { kind: { case: "table", value: { columns: ["PR", "What", "State"], rows: [
          { cells: ["#34786", "ATE grant-race fix", "rebasing (conflict), automerge armed"] },
          { cells: ["#34798", "fde-adp-prod sandbox overlay", "waiting on claude[bot] review"] },
          { cells: ["#34832", "GCP prod sandbox overlay", "CI + claude[bot] review running"] },
        ] } } },
      ] },
    { id: "findings", title: "Upstream changes", agent: "research", updatedAt: BigInt(panelNow - 95_000), badge: { text: "2 to check", tone: Tone.WARN },
      blocks: [
        { kind: { case: "list", value: { items: [
          { text: "**tokio 1.44** changes `spawn_blocking` shutdown: the daemon's drain may wait longer.", tone: Tone.WARN },
          { text: "**rustls 0.24** drops a cipher suite the sandbox host still offers.", tone: Tone.WARN },
          { text: "No breaking changes in `reqwest`, `serde` or `clap`.", tone: Tone.GOOD },
        ] } } },
        { kind: { case: "text", value: { text: "Still reading `hyper`'s notes; the rest are done." } } },
      ] },
    { id: "bench", title: "Benchmarks", agent: "bench", updatedAt: BigInt(panelNow - 260_000), badge: { text: "blocked", tone: Tone.BAD },
      blocks: [
        { kind: { case: "table", value: { columns: ["bench", "0.13", "0.14", "Δ"], align: [Align.LEFT, Align.RIGHT, Align.RIGHT, Align.RIGHT], rows: [
          { cells: ["cold start", "412 ms", "388 ms", "−6%"] },
          { cells: ["replay 10k", "1.92 s", "1.41 s", "−27%"] },
          { cells: ["render 2k rows", "38 ms", "41 ms", "+8%"] },
        ] } } },
        { kind: { case: "text", value: { text: "Rate limited after three of five. Retrying in a few minutes, or switch me to another model." } } },
      ] },
  ] });
}
const publish = () => live.get("panel")?.push({ update: { case: "panel", value: publishedPanel() } });

/** The panel page's heartbeat: agents stream and call tools; the suite counts up, ends, and starts over. */
let panelTimer: ReturnType<typeof setInterval> | undefined;
const TICK = 350;
function startPanelSim() {
  panelTimer ??= setInterval(() => {
    const stream = live.get("panel");
    if (!stream) return;
    const tests = squad.find((m) => m.name === "tests")!;
    if (++tick % 6 === 0) {
      if (testsDone < 180) {
        testsDone += 1;
        if (testsDone === 166) testsFailed = 4;
        if (testsDone === 180) Object.assign(tests, { state: AgentState.IDLE, phase: Phase.IDLE, activity: undefined, liveStep: undefined,
          answering: [], lastReply: `${testsFailed} failures, details in the panel.` });
        publish();
      } else if (++idleTicks > 12) {
        // Start over, so there is always something to watch.
        testsDone = 142; testsFailed = 3; idleTicks = 0;
        Object.assign(tests, { state: AgentState.RUNNING, answering: ["root"], lastReply: undefined, turnElapsedMs: 0n });
        sim.delete("tests");
        publish();
      }
    }
    for (const m of [panelRoot, ...squad]) {
      if (!advance(m, TICK)) {
        if (m === tests && tests.state === AgentState.IDLE && tick % 6 === 0) stream.push(update(m.name, { case: "status", value: memberStatus(m) }));
        continue;
      }
      if (m.name === "tests" && m.activity?.tool === "bash")
        m.activity = { tool: "bash", args: JSON.stringify({ command: `cargo test --workspace -j 4  # ${testNames[Math.floor(tick / 6) % testNames.length]}` }) };
      stream.push(update(m.name, { case: "status", value: memberStatus(m) }));
    }
  }, TICK);
}

function statusOf(id: string, over: Status = {}): Status {
  const busy = id === "agents" || id === "panel";
  return {
    name: "root", ...picked, cwd: started.get(id) ?? chats.find((c) => c.id === id)?.cwd ?? workspace,
    contextTokens: 35_000n, contextWindow: 200_000n, state: busy ? AgentState.RUNNING : AgentState.IDLE,
    ...(busy && {
      phase: Phase.RUNNING_TOOLS, pendingActions: pending ? 1 : 0, activity: { tool: "bash", args: JSON.stringify({ command: "npm run build" }) },
      cost: { steps: 23, freshInput: 64_000n, cachedInput: 310_000n, output: 12_000n },
      execution: { computer: "build-machine", connection: ExecutionTarget_Connection.CONNECTED },
    }),
    ...over,
  };
}

function snapshot(id: string): MessageInitShape<typeof SnapshotSchema> {
  const fresh = id.startsWith("new"), busy = id === "agents" || id === "panel";
  const transcript = fresh ? [] : busy ? [...turn, call("4", "bash", { command: "npm run build" })] : id === "long" ? longTurn : id === "cards" ? cardTurn : id === "merges" ? mergeTurn : id === "schedules" ? scheduleTurn : id === "skills" ? skillTurn : id === "messages" ? messageTurn : id === "activity" ? activityTurn : turn;
  if (id === "panel") startPanelSim();
  const team = id === "panel" ? squad.map((m) => ({
    status: memberStatus(m),
    transcript: [say(Message_Role.USER, `[request #1 from ${m.parent}]\n${m.request}`, Message_Origin.AGENT), bot(m.said ?? "")],
  })) : id === "messages" ? messageCrew.map(({ name, number, request, said, ...rest }, i) => ({
    status: statusOf(id, {
      name, model: "aurora-2-lite", parent: "root", depth: 1, state: AgentState.IDLE, phase: Phase.IDLE, activity: undefined,
      cost: { steps: 6 - i, freshInput: 12_000n, cachedInput: 40_000n, output: 2_000n },
      ...rest,
    }),
    transcript: [from("root", SenderKind.REQUEST, request, number), ...(said ? [bot(said)] : [])],
  })) : !busy ? [] : crew.map(({ name, model, request, said, ...rest }, i) => ({
    status: statusOf(id, {
      name, model, parent: "root", depth: 1, state: AgentState.IDLE, phase: Phase.IDLE, activity: undefined,
      cost: { steps: 12 - 4 * i, freshInput: BigInt(24_000 - 8_000 * i), cachedInput: BigInt(96_000 - 30_000 * i), output: BigInt(4_800 - 1_500 * i) },
      ...rest,
    }),
    transcript: [say(Message_Role.USER, `[request #1 from root]\n${request}`, Message_Origin.AGENT), bot(said)],
  }));
  return {
    conversationId: id, titleRevision: 1n, secretsEnabled: true,
    agents: [{ status: id === "panel" ? memberStatus(panelRoot) : statusOf(id), transcript }, ...team],
    title: fresh ? "" : chats.find((c) => c.id === id)?.title ?? scenes[id] ?? "Settings",
    browsers: { browsers: [{ agent: "root", running: false }] },
    taskList: busy ? { tasks } : undefined,
    panel: id === "panel" ? publishedPanel() : create(PanelSchema),
  };
}

const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

// A background task's output: a lint that ended, or a dev server and a test watcher that print on.
async function* taskOutput(taskId: bigint, signal: AbortSignal) {
  let offset = 0n;
  const piece = (err: boolean, text: string) => {
    const chunk = { stream: err ? TaskOutputStream.STDERR : TaskOutputStream.STDOUT, offset, text };
    offset += BigInt(new TextEncoder().encode(text).length);
    return chunk;
  };
  if (taskId === 4n) {
    // Massive: the host's first 128 KiB, a gap, then its last 384 KiB, stderr interleaved.
    const lines = (from: number, to: number) => {
      const chunks = [];
      for (let i = from; i < to; i++) {
        chunks.push(piece(false, `test tests::case_${String(i).padStart(6, "0")} ... ok\n`));
        if (i % 25 === 0) chunks.push(piece(true, `warning: unused variable \`x\` in case ${i}\n`));
      }
      return chunks;
    };
    yield { chunks: lines(0, 3_000), end: offset, ended: false };
    offset += 41_000_000n;
    yield { chunks: lines(990_000, 999_000), end: offset, ended: false };
    yield { chunks: [piece(false, "\ntest result: ok. 1000000 passed; 0 failed\n")], end: offset, ended: true };
    return;
  }
  if (taskId === 3n) {
    const chunks = [piece(false, "> bruh-web-ui@0.1.0 lint\n> eslint src\n\n"), piece(true, "src/App.tsx\n  12:7  warning  'x' is assigned a value but never used\n"), piece(false, "\n✔ 0 errors, 1 warning\n")];
    yield { chunks, end: offset, ended: true };
    return;
  }
  const start = taskId === 1n
    ? ["> bruh-web-ui@0.1.0 dev\n> vite --host 127.0.0.1\n\n", "  VITE v7.1.2  ready in 412 ms\n\n  ➜  Local:   http://127.0.0.1:5173/\n"]
    : ["> vitest --watch\n\n", " RUN  v5.0.1 /home/demo/project\n\n"];
  yield { chunks: start.map((text) => piece(false, text)), end: offset, ended: false };
  for (let i = 1; !signal.aborted; i++) {
    await pause(1200);
    const err = i % 4 === 0;
    const text = taskId === 1n
      ? err ? `[vite] warning: src/components/side-panel.tsx changed while building (${i})\n` : `${new Date().toLocaleTimeString()} [vite] hmr update /src/components/tasks.tsx (x${i})\n`
      : err ? `stderr | src/lib/chat.test.ts > reconnects\nwarning: slow test (${i * 37} ms)\n` : ` ✓ src/lib/task-output.test.ts (5 tests) ${i}ms\n`;
    yield { chunks: [piece(err, text)], end: offset, ended: false };
  }
}
const beat = { update: { case: "heartbeat", value: {} } } as const;

// One stream call: `first`, then whatever `subscribe`'s push adds until the call ends (it returns
// its cleanup), and a heartbeat while quiet so the page does not take a quiet stream for a dead one.
function feed<T>(first: NoInfer<T>, signal: AbortSignal, subscribe?: (push: (item: T) => void) => () => void): AsyncIterable<T | typeof beat> {
  const queue: (T | typeof beat)[] = [first];
  let wake = () => {};
  const unsubscribe = subscribe?.((item) => { queue.push(item); wake(); });
  const close = () => { unsubscribe?.(); wake(); };
  if (signal.aborted) close();
  else signal.addEventListener("abort", close, { once: true });
  return (async function* () {
    while (!signal.aborted) {
      while (queue.length) yield queue.shift()!;
      await Promise.race([new Promise<void>((resolve) => (wake = resolve)), pause(15_000)]);
      if (!queue.length && !signal.aborted) yield beat;
    }
  })();
}

// An open Watch call. A reply belongs to the one it was sent on, and ends with it or with Stop.
type Stream = { push: (item: Watch) => void; turn?: AbortController };
const live = new Map<string, Stream>(); // by conversation: the latest call
const update = (agent: string, change: Change): Watch => ({ update: { case: "agent", value: { agent, change } } });
const canned = "Canned reply: nothing here reaches a model.\n\n- Text streams in word by word.\n- Reload to start over.";
const thought = "Reading the request.";

/** What a model would stream: reasoning, then the answer word by word. */
async function* answer(): AsyncGenerator<Change> {
  await pause(500);
  yield { case: "delta", value: { kind: Delta_Kind.REASONING, text: thought } };
  await pause(700);
  yield { case: "entry", value: { kind: { case: "reasoning", value: { text: thought } } } };
  for (const text of canned.match(/\S+\s*/g) ?? []) {
    await pause(40);
    yield { case: "delta", value: { kind: Delta_Kind.TEXT, text } };
  }
  yield { case: "entry", value: bot(canned) };
}

const shown = "4f1c2ab9d0e17c3b5a8f6e2d1c0b9a8f7e6d5c4b"; // the commit `/c/long` shows
const made = "9c3e5a1f7b2d4e6a8c0b1d3f5e7a9c2b4d6f8e0a";
const pushCommand = "git add -A && git commit -qm 'Test that a dropdown keeps the panel open' && git push -q";
/** A quiet commit and its push: nothing printed, everything from git's own record. */
async function* pushScene(): AsyncGenerator<Change> {
  await pause(500);
  yield { case: "entry", value: { kind: { case: "reasoning", value: { text: "Commit the new test, then push both commits." } } } };
  await pause(600);
  yield { case: "entry", value: call("push", "bash", { command: pushCommand }) };
  await pause(1400);
  yield { case: "entry", value: { kind: { case: "toolResult", value: {
    id: "push", elapsedMs: 1310n, output: "",
    presentationJson: JSON.stringify({ kind: "command", shell: { command: pushCommand }, output_lines: 0 }),
    effects: [
      commitFx({
        hash: made, branch: "main", subject: "Test that a dropdown keeps the panel open",
        author: "Demo Person", email: "demo@example.com", date: new Date().toISOString(),
        files: [{ path: "src/components/settings.test.tsx", status: FileStatus.MODIFIED, added: 9, removed: 0 }],
        added: 9, removed: 0,
      }),
      pushFx({ remote: "origin", branch: "main", from: "1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e", to: made, commits: [shown, made] }),
    ],
  } } } };
  const text = "Committed the test and pushed both commits to `origin/main`.";
  for (const word of text.match(/\S+\s*/g) ?? []) {
    await pause(40);
    yield { case: "delta", value: { kind: Delta_Kind.TEXT, text: word } };
  }
  yield { case: "entry", value: bot(text) };
}

async function reply(stream: Stream, id: string, agent: string, prompt: string) {
  const emit = (change: Change) => stream.push(update(agent, change));
  const settle = (state: AgentState) => agent === "root" && emit({ case: "status", value: statusOf(id, { state }) });
  emit({ case: "entry", value: user(prompt) });
  if (stream.turn) return; // a turn is running: the message joins it
  const turn = (stream.turn = new AbortController());
  settle(AgentState.RUNNING);
  for await (const change of id === "long" && /push/i.test(prompt) ? pushScene() : answer()) {
    if (turn.signal.aborted) break;
    emit(change);
  }
  emit({ case: "turnEnded", value: { reason: turn.signal.aborted ? TurnEnded_Reason.STOPPED : TurnEnded_Reason.COMPLETE } });
  settle(AgentState.IDLE);
  stream.turn = undefined;
}

const host: Partial<ServiceImpl<typeof BruhService>> = {
  getAccount: () => {
    if (login) throw new ConnectError("Sign in required.", Code.Unauthenticated);
    return { cwd: workspace, maxUploadBytes: 25n * 1024n * 1024n };
  },
  watchConversations: (_, { signal }) => feed({ update: { case: "snapshot", value: { conversations: chats } } }, signal),
  watchHost: (_, { signal }) => feed({ update: { case: "mcp", value: { servers, settings: mcpSettings } } }, signal),
  // The demo shows MCP management without changing anything.
  runMcpAction: () => ({}),
  saveMcpServer: () => ({}),
  removeMcpServer: () => ({}),
  saveMcpSettings: () => ({}),
  listProviders: () => ({
    firstRun,
    providers: firstRun
      ? [{ id: setupProviders[2].id, defaultModel: "tern-3-large", available: false }]
      : firstStart ? [{ id: picked.provider, defaultModel: picked.model, available: true }]
      : empty ? [] : providers.map(({ type, models, off }) => ({ id: { type, name: "default" }, defaultModel: models[0], available: !off })),
    defaultProvider: firstRun ? setupProviders[2].id : empty && !firstStart ? undefined : picked.provider,
  }),
  getProviderSetup: () => ({
    providers: setupProviders, credentialsPath: `${home}.bruh/credentials.json`, configPath: `${home}.bruh/config.yaml`,
  }),
  // Any key starting with "bad" is refused.
  saveProviderSetup: async ({ provider, key, unchecked }) => {
    await pause(700);
    if (!unchecked && key?.startsWith("bad")) return { result: { case: "problem", value: { message: "401: the API key was refused" } } };
    const model = providers.find((p) => p.type === provider?.type)?.models[0] ?? "fennel-8b:q4";
    if (provider) Object.assign(picked, { provider, model, effort: "" });
    firstRun = false;
    return { result: { case: "saved", value: { model } } };
  },
  getProviderQuota: ({ provider }) => ({ report: providers.find((p) => p.type === provider?.type)?.quota?.() }),
  getModelInfo: ({ provider }) => {
    const { models } = providers.find((p) => p.type === provider?.type) ?? providers[0];
    return { defaultModel: models[0], models, contextWindow: 200_000n, efforts: ["low", "medium", "high", "xhigh", "max"] };
  },
  createConversation: ({ cwd }) => {
    const id = `new${started.size}`;
    started.set(id, cwd || workspace);
    return { id };
  },
  renameConversation: ({ title, revision }) => ({ title, revision: revision + 1n }),
  watch: ({ conversationId: id }, { signal }) =>
    feed({ update: { case: "snapshot", value: snapshot(id) } }, signal, (push) => {
      const stream: Stream = { push };
      live.set(id, stream);
      return () => { stream.turn?.abort(); if (live.get(id) === stream) live.delete(id); };
    }),
  send: ({ conversationId: id, agent, text }) => {
    const stream = live.get(id);
    if (stream) void reply(stream, id, agent || "root", text);
    return {};
  },
  reportPanelView: () => ({}),
  // The call log (RFC 0036 § Every call, recorded): a script's calls, by group, paged.
  listExecutionCalls: async ({ conversationId, callId, kind, name, offset, limit }) => {
    const log = conversationId === "activity" ? callLogs[callId] : undefined;
    if (!log) throw new ConnectError("The call log has no such script.", Code.NotFound);
    await pause(350);
    const picked = log.map((s, ordinal) => ({ ...s, ordinal }))
      .filter((s) => kind === undefined || (s.kind === kind && (name === undefined || s.call.name === name)));
    return {
      total: picked.length,
      calls: picked.slice(offset, offset + Math.min(limit || 100, 100)).map(({ call, ordinal }) => ({
        name: call.name, arguments: call.arguments, result: call.result, isError: call.is_error, elapsedMs: BigInt(call.elapsed_ms), ordinal,
      })),
    };
  },
  watchTaskOutput: ({ taskId }, { signal }) => taskOutput(taskId, signal),
  stop: ({ conversationId: id }) => {
    live.get(id)?.turn?.abort();
    return {};
  },
  configure: ({ conversationId: id, provider, model, effort }) => {
    Object.assign(picked, { provider: provider ?? picked.provider, model: model || picked.model, effort: effort || picked.effort });
    live.get(id)?.push(update("root", { case: "status", value: statusOf(id) }));
    return {};
  },
};

// Whatever the host does not implement fails with "not implemented", never with a request.
const fake = createClient(BruhService, createRouterTransport(({ service }) => void service(BruhService, host)));
Object.assign(client, fake);
Object.assign(binaryClient, fake);
