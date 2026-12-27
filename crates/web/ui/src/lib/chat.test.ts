import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import {
  AgentSchema,
  AgentState,
  AgentStatusSchema,
  AgentUpdateSchema,
  BrowserControl,
  BrowserStatusSchema,
  Delta_Kind,
  EntrySchema,
  Message_Origin,
  Message_Role,
  AgentSender_Kind,
  Notice_Level,
  OutputKind,
  SecretOriginMatch,
  SecretStateSchema,
  SnapshotSchema,
  TaskInfoSchema,
  TaskStateKind,
  TurnEnded_Reason,
  VaultState,
} from "@/gen/bruh/web/v1/web_pb";
import {
  appendUserGeoloc,
  contextLevel,
  formatUserGeoloc,
  initialState,
  isBusy,
  lastGeolocOf,
  lastPromptOf,
  parseAgentMessage,
  reduce,
  reduceBatch,
  stripUserGeoloc,
  viewedAgent,
  type ChatState,
  type Event,
} from "./chat";

type EntryInit = MessageInitShape<typeof EntrySchema>;
type StatusInit = MessageInitShape<typeof AgentStatusSchema>;

const status = (name: string, init: Omit<StatusInit, "$typeName"> = {}) =>
  create(AgentStatusSchema, { name, state: AgentState.IDLE, ...init });
const user = (text: string, origin = Message_Origin.UNSPECIFIED): EntryInit => ({
  kind: {
    case: "message",
    value: { role: Message_Role.USER, text, origin },
  },
});
const assistant = (text: string): EntryInit => ({
  kind: { case: "message", value: { role: Message_Role.ASSISTANT, text } },
});
const snapshot = (
  agents: {
    status: ReturnType<typeof status>;
    transcript?: EntryInit[];
    streamingText?: string;
    streamingReasoning?: string;
    transcriptStart?: bigint;
    transcriptEpoch?: bigint;
    lastPrompt?: { role: Message_Role; text: string };
  }[],
  id = "c1",
): Event => ({
  type: "snapshot",
  snapshot: create(SnapshotSchema, {
    conversationId: id,
    title: "Title",
    agents: agents.map((a) => create(AgentSchema, a)),
  }),
});
const update = (
  agent: string,
  change: MessageInitShape<typeof AgentUpdateSchema>["change"],
): Event => ({
  type: "update",
  update: create(AgentUpdateSchema, { agent, change }),
});
const delta = (agent: string, text: string, kind = Delta_Kind.TEXT) =>
  update(agent, { case: "delta", value: { kind, text } });
const entry = (agent: string, value: EntryInit) =>
  update(agent, { case: "entry", value });
const opened = (): ChatState =>
  reduceBatch(initialState, [
    { type: "opening", id: "c1" },
    snapshot([{ status: status("root") }]),
  ]);
const blocks = (state: ChatState, name = "root") =>
  state.agents.find((a) => a.name === name)!.blocks;

describe("thinking time", () => {
  /** A reasoning entry at transcript index `index`. */
  const reasoning = (text: string, index: number, failedAttempt?: boolean): EntryInit => ({
    kind: { case: "reasoning", value: { text, index: BigInt(index) } },
    ...(failedAttempt ? { failedAttempt } : {}),
  });
  /** A main step's usage: `[entry index, ms]` per reasoning item. */
  const usage = (...times: [number, bigint?][]) =>
    update("root", { case: "status", value: status("root", { lastStepUsage: {
      reasoningTimes: times.map(([entry, ms]) => ({ entry: BigInt(entry), ms })),
    } }) });
  const timed = (state: ChatState) => blocks(state).map((b) => [b.text, b.thinkingMs]);

  it("stamps the entries a step's usage names, never a retried attempt's or another step's", () => {
    const state = reduceBatch(opened(), [
      entry("root", user("go")),
      entry("root", reasoning("first", 1)),
      usage([1, 1500n]),
      entry("root", reasoning("failed", 2, true)),
      entry("root", reasoning("second", 3)),
      entry("root", assistant("writing")),
      // Thinking again before a tool call: an item of its own.
      entry("root", reasoning("third", 5)),
      usage([3, 25700n], [5, 400n]),
      // A redacted item has no time; an empty one makes no block.
      entry("root", reasoning("[Reasoning redacted]", 6)),
      entry("root", reasoning("", 7)),
      entry("root", reasoning("fourth", 8)),
      usage([6], [7], [8, 90n]),
      // A later step's time never reaches back to an earlier step's block.
      entry("root", reasoning("fifth", 9)),
      usage(),
      entry("root", reasoning("sixth", 10)),
      usage([10, 70n]),
    ]);
    expect(timed(state)).toEqual([
      ["go", undefined],
      ["first", 1500],
      ["failed", undefined],
      ["second", 25700],
      ["writing", undefined],
      ["third", 400],
      ["[Reasoning redacted]", undefined],
      ["fourth", 90],
      ["fifth", undefined],
      ["sixth", 70],
    ]);
  });

  it("a client joining mid-step, with a window starting mid-step, stamps the named entries", () => {
    const join = reduceBatch(initialState, [
      { type: "opening", id: "c1" },
      // The step's entry 10 is before this window; 11 already has a time; 12
      // settled before the client joined, 13 after.
      { type: "snapshot", snapshot: create(SnapshotSchema, { conversationId: "c1", agents: [create(AgentSchema, {
        status: status("root"),
        transcript: [
          { kind: { case: "reasoning", value: { text: "timed earlier", index: 11n, thinkingMs: 5n } } },
          reasoning("first", 12),
        ],
        transcriptStart: 11n,
        transcriptEpoch: 1n,
      })] }) },
      entry("root", reasoning("second", 13)),
    ]);
    const state = reduce(join, usage([10, 700n], [11, 900n], [12, 1200n], [13, 800n]));
    expect(timed(state)).toEqual([["timed earlier", 5], ["first", 1200], ["second", 800]]);
    // Entry 10, loaded as an earlier page before the usage, gets its time too.
    const paged = reduceBatch(join, [
      { type: "earlier", agent: "root", epoch: 1n, before: 11n, start: 10n, entries: [create(EntrySchema, reasoning("zeroth", 10))] },
      usage([10, 700n], [11, 900n], [12, 1200n], [13, 800n]),
    ]);
    expect(timed(paged)).toEqual([["zeroth", 700], ["timed earlier", 5], ["first", 1200], ["second", 800]]);
  });

  it("a streamed draft takes the time of the entry that settles it", () => {
    const state = reduceBatch(opened(), [
      entry("root", user("go")),
      delta("root", "Plan", Delta_Kind.REASONING),
      delta("root", ".", Delta_Kind.REASONING),
      entry("root", reasoning("Plan.", 1)),
      delta("root", "Then", Delta_Kind.REASONING),
      entry("root", reasoning("Then", 2)),
      usage([1, 1500n], [2, 300n]),
    ]);
    expect(blocks(state).map((b) => [b.text, b.thinkingMs, b.streaming ?? false])).toEqual([
      ["go", undefined, false], ["Plan.", 1500, false], ["Then", 300, false],
    ]);
  });

  it("a redacted item settling over a draft keeps none, and the streamed text its own", () => {
    const state = reduceBatch(opened(), [
      entry("root", user("go")),
      delta("root", "Plan.", Delta_Kind.REASONING),
      entry("root", reasoning("[Reasoning redacted]", 1)),
      entry("root", reasoning("Plan.", 2)),
      usage([1], [2, 2400n]),
    ]);
    expect(blocks(state).filter((b) => b.kind === "reasoning").map((b) => [b.text, b.thinkingMs])).toEqual([
      ["[Reasoning redacted]", undefined], ["Plan.", 2400],
    ]);
  });
});

describe("snapshot", () => {
  it("replaces everything, including output still being written", () => {
    let state = reduceBatch(opened(), [
      entry("root", user("stale")),
      { type: "error", message: "kept" },
    ]);
    state = reduce(
      state,
      snapshot([
        {
          status: status("root", { state: AgentState.RUNNING }),
          transcript: [user("hi"), assistant("hello")],
          streamingReasoning: "pondering",
          streamingText: "and more",
        },
        { status: status("lead", { parent: "root", depth: 1 }) },
      ]),
    );
    expect(state.ready).toBe(true);
    expect(state.title).toBe("Title");
    expect(state.agents.map((a) => a.name)).toEqual(["root", "lead"]);
    expect(blocks(state).map((b) => [b.kind, b.text, !!b.streaming])).toEqual([
      ["user", "hi", false],
      ["assistant", "hello", false],
      ["reasoning", "pondering", true],
      ["assistant", "and more", true],
    ]);
    // Keys stay unique across snapshots, so React never reuses a stale row.
    const keys = state.agents.flatMap((a) => a.blocks.map((b) => b.key));
    expect(new Set(keys).size).toBe(keys.length);
    // A streamed draft continues, then settles into the entry.
    state = reduceBatch(state, [
      delta("root", "."),
      entry("root", assistant("and more.")),
    ]);
    expect(blocks(state).at(-1)).toMatchObject({
      text: "and more.",
      streaming: false,
    });
  });
  it("ignores a snapshot of another conversation", () => {
    const state = opened();
    expect(reduce(state, snapshot([], "other"))).toBe(state);
  });
  it("forgets the old conversation when opening another, not on reconnect", () => {
    const state = reduce(opened(), entry("root", user("hi")));
    expect(reduce(state, { type: "opening", id: "c1" }).agents).toBe(
      state.agents,
    );
    expect(reduce(state, { type: "opening", id: "c2" }).agents).toEqual([]);
  });
});

describe("tool timers", () => {
  const call: EntryInit = { kind: { case: "toolCall", value: { id: "1", name: "bash", args: "{}" } } };
  const result: EntryInit = { kind: { case: "toolResult", value: { id: "1", output: "", elapsedMs: 2100n } } };
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  it("starts once per call, keeps parallel clocks independent and clears completed clocks", () => {
    let state = reduce(opened(), entry("root", call));
    expect(blocks(state)[0].startedAt).toBe(0);
    vi.advanceTimersByTime(1500);
    state = reduceBatch(state, [
      entry("root", call),
      entry("root", { kind: { case: "toolCall", value: { id: "2", name: "read", args: "{}" } } }),
    ]);
    expect(blocks(state).map(b => b.startedAt)).toEqual([0, 1500]);
    state = reduce(state, entry("root", result));
    expect(blocks(state)[0]).toMatchObject({ output: "", elapsed: 2100 });
    expect(blocks(state)[0].startedAt).toBeUndefined();
    expect(blocks(state)[1].startedAt).toBe(1500);
    // A duplicate call or an enriched result cannot restart a completed clock.
    state = reduceBatch(state, [entry("root", call), entry("root", result)]);
    expect(blocks(state)[0].startedAt).toBeUndefined();
  });

  it("does not run clocks for settled history, and starts pending snapshot calls when observed", () => {
    vi.advanceTimersByTime(5000);
    const state = reduce(opened(), snapshot([{
      status: status("root"),
      transcript: [call, result, { kind: { case: "toolCall", value: { id: "2", name: "read", args: "{}" } } }],
    }]));
    expect(blocks(state).map(b => b.startedAt)).toEqual([undefined, 5000]);
  });

  it("counts a call from the host's stamp, not from when the page saw it", () => {
    vi.advanceTimersByTime(5000);
    const stamped = (at: number): EntryInit => ({ kind: { case: "toolCall", value: { id: "1", name: "bash", args: "{}", startedAtMs: BigInt(at) } } });
    const started = Date.now() - 90_000;
    const pending = () => snapshot([{ status: status("root"), transcript: [stamped(started)], transcriptEpoch: 7n }]);
    let state = reduce(opened(), pending());
    expect(blocks(state)[0].startedAt).toBe(performance.now() - 90_000);
    vi.advanceTimersByTime(5000);
    state = reduceBatch(state, [{ type: "disconnected" }, pending()]);
    expect(blocks(state)[0].startedAt).toBe(performance.now() - 95_000);
    // A call that waited behind others is stamped again when it starts.
    state = reduce(state, entry("root", stamped(Date.now())));
    expect(blocks(state)[0].startedAt).toBe(performance.now());
    // A stamp from a clock ahead of this one counts from zero.
    state = reduce(opened(), entry("root", stamped(Date.now() + 3000)));
    expect(blocks(state)[0].startedAt).toBe(performance.now());
  });

  it("preserves observed clocks through reconnect snapshots, but not a changed transcript epoch", () => {
    const pending = (epoch = 7n) => snapshot([{ status: status("root"), transcript: [call], transcriptEpoch: epoch }]);
    let state = reduce(opened(), pending());
    vi.advanceTimersByTime(5000);
    state = reduceBatch(state, [{ type: "disconnected" }, pending()]);
    expect(blocks(state)[0].startedAt).toBe(0);
    state = reduce(state, pending(8n));
    expect(blocks(state)[0].startedAt).toBe(5000);
    state = reduce(state, snapshot([{ status: status("root"), transcript: [call, result], transcriptEpoch: 8n }]));
    expect(blocks(state)[0].startedAt).toBeUndefined();
  });
});

describe("streaming transcript", () => {
  it("shows each delta immediately and replaces it with the settled entry", () => {
    let state = reduce(opened(), delta("root", "Hello"));
    expect(blocks(state)[0]).toMatchObject({ text: "Hello", streaming: true });
    state = reduce(state, delta("root", " world"));
    expect(blocks(state)[0].text).toBe("Hello world");
    state = reduce(state, entry("root", assistant("Hello world")));
    expect(blocks(state)).toHaveLength(1);
    expect(blocks(state)[0].streaming).toBe(false);
  });
  it("keeps reasoning and answer apart and merges a tool call and result by id", () => {
    const state = reduceBatch(opened(), [
      delta("root", "Thinking", Delta_Kind.REASONING),
      delta("root", "Answer"),
      entry("root", { kind: { case: "reasoning", value: { text: "Thinking" } } }),
      entry("root", assistant("Answer")),
      entry("root", {
        kind: { case: "toolCall", value: { id: "1", name: "read", args: "{}" } },
      }),
      entry("root", {
        kind: { case: "toolCall", value: { id: "2", name: "bash", args: "{}" } },
      }),
      entry("root", {
        kind: {
          case: "toolResult",
          value: { id: "1", output: "file content", elapsedMs: 12n },
        },
      }),
    ]);
    expect(blocks(state).map((b) => b.kind)).toEqual([
      "reasoning",
      "assistant",
      "tool",
      "tool",
    ]);
    expect(blocks(state)[2]).toMatchObject({
      name: "read",
      output: "file content",
      isError: false,
      elapsed: 12,
    });
    expect(blocks(state)[3].output).toBeUndefined();
  });
  it("preserves typed literal output and metadata in live and resumed exchanges", () => {
    const metadata = { computer: "local", notes: ["diagnostic only"], read: { path: "file.txt", file_bytes: 31, total_lines: 2, start_line: 1, start_byte: 0, end_byte: 31, selected_end_byte: 31, truncated: false } };
    for (const outputKind of [OutputKind.RAW_TEXT, OutputKind.JSON]) {
      const result: EntryInit = { kind: { case: "toolResult", value: { id: "read", output: '[computer:local]\\n{"verbatim":true}', outputKind, metadataJson: JSON.stringify(metadata) } } };
      const live = reduceBatch(opened(), [entry("root", result)]);
      const resumed = reduce(initialState, snapshot([{ status: status("root"), transcript: [result] }]));
      for (const state of [live, resumed]) {
        expect(blocks(state)[0].output).toBe('[computer:local]\\n{"verbatim":true}');
        expect(blocks(state)[0].outputKind).toBe(outputKind);
        expect(blocks(state)[0].metadata).toEqual(metadata);
      }
    }
  });
  it("enriches a script result with nested images once without losing presentation", () => {
    const presentationJson = JSON.stringify({ kind: "code_execution", language: "typescript", source: "return 1;", value: 1, logs: [], error: null, calls: [] });
    const image = { mediaType: "image/png", data: "aGVsbG8=" };
    const enriched = entry("root", { kind: { case: "toolResult", value: { id: "script", output: "done", images: [image] } } });
    const state = reduceBatch(opened(), [
      entry("root", { kind: { case: "toolCall", value: { id: "script", name: "script", args: '{}' } } }),
      entry("root", { kind: { case: "toolResult", value: { id: "script", output: "done", presentationJson } } }),
      enriched, enriched,
    ]);
    expect(blocks(state)).toHaveLength(1);
    expect(blocks(state)[0].images).toEqual([image]);
    expect(blocks(state)[0].presentation?.source).toBe("return 1;");
  });
  it("parses direct diff presentations onto tool blocks", () => {
    const presentationJson = JSON.stringify({
      kind: "diff",
      path: "src/lib.rs",
      added: 2,
      removed: 1,
      lines: [
        { kind: "removed", text: "old()", line: 4 },
        { kind: "added", text: "new()", line: 4 },
        { kind: "added", text: "more()", line: 5 },
      ],
    });
    const state = reduceBatch(opened(), [
      entry("root", { kind: { case: "toolCall", value: { id: "e1", name: "edit", args: '{"path":"src/lib.rs"}' } } }),
      entry("root", { kind: { case: "toolResult", value: { id: "e1", output: "edited src/lib.rs", presentationJson } } }),
    ]);
    expect(blocks(state)[0].diff).toEqual({
      path: "src/lib.rs",
      added: 2,
      removed: 1,
      lines: [
        { kind: "removed", text: "old()", line: 4 },
        { kind: "added", text: "new()", line: 4 },
        { kind: "added", text: "more()", line: 5 },
      ],
    });
  });
  it("keeps earlier blocks and other agents referentially stable", () => {
    const before = reduceBatch(opened(), [
      update("lead", { case: "status", value: status("lead", { parent: "root", depth: 1 }) }),
      entry("root", user("hello")),
    ]);
    const after = reduce(before, delta("root", "hello back"));
    expect(blocks(after)[0]).toBe(blocks(before)[0]);
    expect(after.agents[1]).toBe(before.agents[1]);
  });
  it("keeps attachments on the human's message", () => {
    const state = reduce(
      opened(),
      entry("root", {
        kind: {
          case: "message",
          value: {
            role: Message_Role.USER,
            text: "Review",
            attachments: [
              { id: "f", name: "photo.png", size: 100n, mediaType: "image/jpeg" },
            ],
          },
        },
      }),
    );
    expect(blocks(state)[0].attachments?.[0]).toEqual({
      id: "f",
      name: "photo.png",
      size: 100,
      media_type: "image/jpeg",
    });
  });
});

describe("agents", () => {
  it("adds an agent on its first status, in tree order, and removes it", () => {
    let state = reduceBatch(opened(), [
      update("a", { case: "status", value: status("a", { parent: "root", depth: 1 }) }),
      update("b", { case: "status", value: status("b", { parent: "root", depth: 1 }) }),
      update("a1", { case: "status", value: status("a1", { parent: "a", depth: 2 }) }),
    ]);
    expect(state.agents.map((a) => a.name)).toEqual(["root", "a", "a1", "b"]);
    state = reduce(state, entry("a1", assistant("from a1")));
    expect(blocks(state, "a1")[0].text).toBe("from a1");
    expect(blocks(state)).toEqual([]);
    state = reduce(state, { type: "removed", names: ["a", "a1"] });
    expect(state.agents.map((a) => a.name)).toEqual(["root", "b"]);
    expect(viewedAgent(state, "a1")?.name).toBe("root");
    // Updates for an agent that is gone change nothing.
    expect(reduce(state, delta("a1", "late"))).toBe(state);
  });
  it("is busy per agent, from its status", () => {
    const state = reduceBatch(opened(), [
      update("lead", {
        case: "status",
        value: status("lead", { parent: "root", depth: 1, state: AgentState.RUNNING }),
      }),
    ]);
    expect(isBusy(viewedAgent(state, "lead"))).toBe(true);
    expect(isBusy(viewedAgent(state, null))).toBe(false);
    const idle = reduce(
      state,
      update("lead", {
        case: "status",
        value: status("lead", { parent: "root", depth: 1, lastError: "boom" }),
      }),
    );
    expect(isBusy(viewedAgent(idle, "lead"))).toBe(false);
    expect(viewedAgent(idle, "lead")?.status.lastError).toBe("boom");
  });
  it("renders requests, notes, and replies from agents as theirs, not the human's", () => {
    const state = reduceBatch(opened(), [
      entry("root", user("[request #3 from lead]\nPlease review.", Message_Origin.AGENT)),
      entry("root", user("[note from scout] found it", Message_Origin.AGENT)),
      entry("root", user("[reply from scout]\nDone **once**.", Message_Origin.AGENT)),
      entry("root", user("task finished", Message_Origin.RUNTIME)),
      entry("root", user("summary", Message_Origin.COMPACTION)),
      entry("root", user("[note from me] typed by the human")),
    ]);
    const [request, note, reply, runtime, compaction, human] = blocks(state);
    expect(blocks(state)).toHaveLength(6);
    expect(reply).toMatchObject({
      origin: "agent",
      sender: { name: "scout", kind: "reply" },
      text: "Done **once**.",
    });
    expect(request).toMatchObject({
      origin: "agent",
      sender: { name: "lead", kind: "request", number: 3 },
      text: "Please review.",
    });
    expect(note).toMatchObject({
      sender: { name: "scout", kind: "note" },
      text: "found it",
    });
    expect(runtime.origin).toBe("runtime");
    expect(compaction.origin).toBe("compaction");
    expect(human.origin).toBeUndefined();
    expect(human.sender).toBeUndefined();
    expect(parseAgentMessage("no header")).toBeNull();
  });
});

describe("retry attempt boundaries", () => {
  const retry = (agent = "root") => update(agent, {
    case: "notice",
    value: { level: Notice_Level.RETRY, text: "Retry 1/5 in 0.2s" },
  });
  const failed = "*Provider attempt failed · partial output above.*";

  it("removes all abandoned segments before their sealed entries without touching other agents", () => {
    const before = reduceBatch(opened(), [
      entry("root", user("hello")),
      update("lead", { case: "status", value: status("lead", { parent: "root", depth: 1 }) }),
      delta("lead", "still working"),
      delta("root", "failed "),
      delta("root", "failed reasoning", Delta_Kind.REASONING),
      delta("root", "prose"),
    ]);
    const after = reduceBatch(before, [
      retry(),
      entry("root", { kind: { case: "reasoning", value: { text: "failed reasoning" } } }),
      entry("root", assistant("failed prose")),
      entry("root", assistant(failed)),
    ]);
    expect(blocks(after).map((b) => [b.kind, b.text, !!b.streaming])).toEqual([
      ["user", "hello", false],
      ["reasoning", "failed reasoning", false],
      ["assistant", "failed prose", false],
      ["assistant", failed, false],
    ]);
    expect(after.agents[1]).toBe(before.agents[1]);
    expect(blocks(after)[0]).toBe(blocks(before)[0]);
    expect(after.agents[0].retryNotice).toBeNull();
    const recovered = reduceBatch(after, [
      delta("root", "successful reasoning", Delta_Kind.REASONING),
      delta("root", "successful prose"),
      entry("root", { kind: { case: "reasoning", value: { text: "successful reasoning" } } }),
      entry("root", assistant("successful prose")),
    ]);
    expect(blocks(recovered).map((b) => b.text)).toEqual([
      "hello", "failed reasoning", "failed prose", failed,
      "successful reasoning", "successful prose",
    ]);
    expect(blocks(recovered).some((b) => b.streaming)).toBe(false);
    const keys = blocks(recovered).map((b) => b.key);
    expect(new Set(keys).size).toBe(keys.length);
  });

  it("keeps reasoning-only failed output apart from an unstreamed successful item", () => {
    const recovered = reduceBatch(opened(), [
      delta("root", "failed reasoning", Delta_Kind.REASONING),
      retry(),
      entry("root", { kind: { case: "reasoning", value: { text: "failed reasoning" } } }),
      entry("root", assistant(failed)),
      entry("root", { kind: { case: "reasoning", value: { text: "successful reasoning" } } }),
      entry("root", assistant("successful prose")),
    ]);
    expect(blocks(recovered).map((b) => b.text)).toEqual([
      "failed reasoning", failed, "successful reasoning", "successful prose",
    ]);
    expect(blocks(recovered).some((b) => b.streaming)).toBe(false);
  });

  it("keeps main drafts intact when auxiliary retries arrive as informational notices", () => {
    const writing = reduceBatch(opened(), [
      delta("root", "main reasoning", Delta_Kind.REASONING),
      delta("root", "main "),
    ]);
    const informed = reduceBatch(writing, [
      update("root", {
        case: "notice",
        value: { level: Notice_Level.INFO, text: "Retry 1/5 in 0.2s: auxiliary failed" },
      }),
      update("root", {
        case: "notice",
        value: { level: Notice_Level.INFO, text: "provider_retry_auxiliary: switching transport" },
      }),
    ]);
    expect(blocks(informed)).toBe(blocks(writing));
    expect(blocks(informed).every((b) => b.streaming)).toBe(true);
    const settled = reduceBatch(informed, [
      delta("root", "answer"),
      entry("root", { kind: { case: "reasoning", value: { text: "main reasoning" } } }),
      entry("root", assistant("main answer")),
    ]);
    expect(blocks(settled).map((b) => b.text)).toEqual(["main reasoning", "main answer"]);
    expect(blocks(settled).some((b) => b.streaming)).toBe(false);
  });

  it("does not invent transcript prose for a no-output retry or alter drafts for ordinary notices", () => {
    const retrying = reduce(opened(), retry());
    expect(blocks(retrying)).toEqual([]);
    const writing = reduce(retrying, delta("root", "partial"));
    const informed = reduce(writing, update("root", {
      case: "notice",
      value: { level: Notice_Level.INFO, text: "ordinary notice" },
    }));
    expect(blocks(informed)).toBe(blocks(writing));
    // A retry without sealing entries still discards every ephemeral segment.
    const discarded = reduce(reduce(informed, delta("root", "thinking", Delta_Kind.REASONING)), retry());
    expect(blocks(discarded)).toEqual([]);
  });
});

describe("notices and turn endings", () => {
  it("shows retries until output resumes or the turn ends", () => {
    const retrying = reduce(
      opened(),
      update("root", {
        case: "notice",
        value: { level: Notice_Level.RETRY, text: "Retry 2/3 in 2s" },
      }),
    );
    expect(retrying.agents[0].retryNotice).toBe("Retry 2/3 in 2s");
    expect(retrying.agents[0].error).toBeNull();
    expect(reduce(retrying, delta("root", "ok")).agents[0].retryNotice).toBeNull();
    const ended = reduce(
      retrying,
      update("root", {
        case: "turnEnded",
        value: { reason: TurnEnded_Reason.COMPLETE },
      }),
    );
    expect(ended.agents[0].retryNotice).toBeNull();
  });
  it("settles a stopped turn's output without a notice: the human pressed Stop", () => {
    const state = reduceBatch(opened(), [
      delta("root", "partial"),
      update("root", {
        case: "turnEnded",
        value: { reason: TurnEnded_Reason.STOPPED },
      }),
    ]);
    expect(state.agents[0].notice).toBeNull();
    expect(blocks(state)[0].streaming).toBe(false);
    // A notice the turn gave before keeps standing: the stop adds nothing.
    const noticed = reduceBatch(opened(), [
      update("root", { case: "notice", value: { level: Notice_Level.INFO, text: "Compacted the context" } }),
      update("root", { case: "turnEnded", value: { reason: TurnEnded_Reason.STOPPED } }),
    ]);
    expect(noticed.agents[0].notice).toBe("Compacted the context");
  });
  it("discards uncommitted streaming drafts when a turn completes silently", () => {
    const state = reduceBatch(opened(), [
      delta("root", "transient reasoning", Delta_Kind.REASONING),
      update("root", {
        case: "turnEnded",
        value: { reason: TurnEnded_Reason.COMPLETE },
      }),
    ]);
    expect(blocks(state)).toEqual([]);
  });
  it("shows a failure and error notices as errors, cleared on send", () => {
    const failed = reduce(
      opened(),
      update("root", {
        case: "turnEnded",
        value: { reason: TurnEnded_Reason.FAILED, error: "exhausted retries" },
      }),
    );
    expect(failed.agents[0].error).toBe("exhausted retries");
    expect(reduce(failed, { type: "sent", agent: "root" }).agents[0].error).toBeNull();
    const errored = reduce(
      opened(),
      update("root", {
        case: "notice",
        value: { level: Notice_Level.ERROR, text: "bad" },
      }),
    );
    expect(errored.agents[0].error).toBe("bad");
    expect(reduce(errored, { type: "clear_error" }).agents[0].error).toBeNull();
  });
  it("settles streaming output when the stream drops", () => {
    const state = reduce(reduce(opened(), delta("root", "partial")), {
      type: "disconnected",
    });
    expect(state.ready).toBe(false);
    expect(blocks(state)[0].streaming).toBe(false);
  });
});

describe("context", () => {
  it("uses the last measured prompt, unknown when absent", () => {
    expect(contextLevel(undefined)).toBeNull();
    expect(contextLevel(status("root"))).toBeNull();
    expect(contextLevel(status("root", { contextTokens: 1400n }))).toBe(1400);
    // A provider-measured zero is known.
    expect(contextLevel(status("root", { contextTokens: 0n }))).toBe(0);
  });
});

describe("transcript windows", () => {
  const call = (id: string): EntryInit => ({
    kind: { case: "toolCall", value: { id, name: "bash", args: "{}" } },
  });
  const result = (id: string, output: string): EntryInit => ({
    kind: { case: "toolResult", value: { id, output } },
  });
  const windowed = () =>
    reduceBatch(initialState, [
      { type: "opening", id: "c1" },
      snapshot([
        {
          status: status("root"),
          transcript: [user("[reply from helper] done", Message_Origin.AGENT), assistant("latest")],
          transcriptStart: 4n,
          transcriptEpoch: 7n,
          lastPrompt: { role: Message_Role.USER, text: "build it" },
        },
      ]),
    ]);
  const earlier = (before: bigint, start: bigint, entries: EntryInit[], epoch = 7n): Event => ({
    type: "earlier",
    agent: "root",
    epoch,
    before,
    start,
    entries: entries.map((e) => create(EntrySchema, e)),
  });

  it("puts earlier entries above the window and keys them below everything shown", () => {
    let state = windowed();
    const shown = blocks(state).map((b) => b.key);
    state = reduce(
      state,
      earlier(4n, 0n, [user("build it"), call("a"), result("a", "ok"), assistant("built")]),
    );
    const root = state.agents[0];
    expect(root.start).toBe(0n);
    expect(root.blocks.map((b) => b.text || b.output)).toEqual([
      "build it",
      "ok",
      "built",
      "done",
      "latest",
    ]);
    // Older blocks never take a key newer than one already shown.
    const keys = root.blocks.map((b) => b.key);
    expect(keys.slice(3)).toEqual(shown);
    expect(Math.max(...keys.slice(0, 3))).toBeLessThan(Math.min(...shown));
    expect(new Set(keys).size).toBe(keys.length);
  });

  it("drops a page for a window that has moved or another epoch", () => {
    const state = windowed();
    expect(reduce(state, earlier(3n, 0n, [assistant("stale")]))).toBe(state);
    expect(reduce(state, earlier(4n, 0n, [assistant("stale")], 8n))).toBe(state);
  });

  it("offers the prompt to send again from beside the window, then from the transcript", () => {
    let state = windowed();
    expect(lastPromptOf(state.agents[0])).toMatchObject({ key: -1, text: "build it" });
    state = reduce(state, entry("root", user("and test it")));
    const prompt = lastPromptOf(state.agents[0])!;
    expect(prompt.text).toBe("and test it");
    expect(prompt.key).toBeGreaterThanOrEqual(0);
  });

  it("formats, dedupes, and strips <user-geoloc> while retaining lastGeolocOf", () => {
    const loc1 = formatUserGeoloc({ latitude: 51.4779, longitude: -0.0015 }, "Europe/London")!;
    const loc1Jitter = formatUserGeoloc({ latitude: 51.4781, longitude: -0.0012 }, "Europe/London")!;
    const loc2 = formatUserGeoloc({ latitude: 37.7749, longitude: -122.4194 }, "America/Los_Angeles")!;
    expect(loc1).toBe('{"lat":51.478,"lon":-0.001,"tz":"Europe/London"}');
    expect(loc1Jitter).toBe(loc1);

    const first = appendUserGeoloc("weather today?", loc1);
    expect(first).toEqual({
      text: `weather today?\n\n<user-geoloc>${loc1}</user-geoloc>`,
      geoloc: loc1,
    });
    // Same rounded location is deduplicated.
    expect(appendUserGeoloc("and tomorrow?", loc1Jitter, first.geoloc)).toEqual({
      text: "and tomorrow?",
    });
    // Single-line colon commands never get a location tag.
    expect(appendUserGeoloc(":goal ship it", loc2, first.geoloc)).toEqual({
      text: ":goal ship it",
    });
    // Changed location attaches the new tag.
    expect(appendUserGeoloc("where am I now?", loc2, first.geoloc)).toEqual({
      text: `where am I now?\n\n<user-geoloc>${loc2}</user-geoloc>`,
      geoloc: loc2,
    });

    // Transcript entries and lastPrompt strip <user-geoloc> for display while preserving lastGeolocOf.
    const state = reduceBatch(opened(), [
      entry("root", user(first.text)),
      entry("root", assistant("Sunny")),
      entry("root", user("and tomorrow?")),
    ]);
    expect(blocks(state).map((b) => b.text)).toEqual([
      "weather today?",
      "Sunny",
      "and tomorrow?",
    ]);
    expect(lastGeolocOf(state.agents[0])).toBe(loc1);
    expect(stripUserGeoloc(first.text)).toEqual({
      text: "weather today?",
      geoloc: loc1,
    });
  });
});

describe("browsers", () => {
  const browser = (agent: string, init: Omit<MessageInitShape<typeof BrowserStatusSchema>, "$typeName"> = {}) =>
    create(BrowserStatusSchema, { agent, control: BrowserControl.AGENT, ...init });
  const withBrowsers = (browsers: ReturnType<typeof browser>[], id = "c1"): Event => ({
    type: "snapshot",
    snapshot: create(SnapshotSchema, {
      conversationId: id,
      agents: [create(AgentSchema, { status: status("root") })],
      browsers: { browsers },
    }),
  });

  it("holds the snapshot's browsers and replaces them with each later list", () => {
    let state = reduceBatch(initialState, [
      { type: "opening", id: "c1" },
      withBrowsers([browser("root"), browser("lead")]),
    ]);
    expect(state.browsers.map((b) => b.agent)).toEqual(["root", "lead"]);
    state = reduce(state, {
      type: "browsers",
      conversationId: "c1",
      browsers: [browser("root", { running: true, control: BrowserControl.HUMAN, recordedSteps: 3 })],
    });
    expect(state.browsers).toHaveLength(1);
    expect(state.browsers[0]).toMatchObject({ running: true, control: BrowserControl.HUMAN, recordedSteps: 3 });
    // Another conversation's list never lands here.
    expect(reduce(state, { type: "browsers", conversationId: "other", browsers: [] })).toBe(state);
  });

  it("keeps live browsers over a cache, which has none, and forgets them with the conversation", () => {
    let state = reduceBatch(initialState, [{ type: "opening", id: "c1" }, withBrowsers([browser("root")])]);
    state = reduceBatch(state, [
      { type: "disconnected" },
      { type: "opening", id: "c1" },
      { type: "cached", snapshot: create(SnapshotSchema, { conversationId: "c1", agents: [create(AgentSchema, { status: status("root") })] }) },
    ]);
    expect(state.browsers.map((b) => b.agent)).toEqual(["root"]);
    // A snapshot without any says there are none.
    expect(reduce(state, snapshot([{ status: status("root") }])).browsers).toEqual([]);
    expect(reduce(state, { type: "opening", id: "c2" }).browsers).toEqual([]);
  });

  it("shows the human's handed-over browser steps on their message, even with no text", () => {
    const state = reduceBatch(opened(), [
      entry("root", {
        kind: {
          case: "message",
          value: {
            role: Message_Role.USER,
            text: "",
            browserActivity: { agent: "root", steps: ["Clicked button \"Pay\"", "Typed \"SAVE20\""], total: 60 },
          },
        },
      }),
      entry("root", {
        kind: {
          case: "message",
          value: { role: Message_Role.USER, text: "it fails here", browserActivity: { agent: "root", steps: ["Navigated to https://example.com"], total: 1 } },
        },
      }),
    ]);
    expect(blocks(state).map((b) => [b.text, b.browserActivity])).toEqual([
      ["", { agent: "root", steps: ["Clicked button \"Pay\"", "Typed \"SAVE20\""], total: 60 }],
      ["it fails here", { agent: "root", steps: ["Navigated to https://example.com"], total: 1 }],
    ]);
  });

  it("counts at least the steps it lists and keeps a count without steps", () => {
    const state = reduceBatch(opened(), [
      entry("root", { kind: { case: "message", value: { role: Message_Role.USER, text: "a", browserActivity: { agent: "root", steps: ["one", "two", "three"], total: 1 } } } }),
      entry("root", { kind: { case: "message", value: { role: Message_Role.USER, text: "", browserActivity: { agent: "root", steps: [], total: 60 } } } }),
    ]);
    expect(blocks(state).map((b) => b.browserActivity)).toEqual([
      { agent: "root", steps: ["one", "two", "three"], total: 3 },
      { agent: "root", steps: [], total: 60 },
    ]);
  });

  it("ignores an empty activity and never gives one to the agent's messages", () => {
    const state = reduceBatch(opened(), [
      entry("root", { kind: { case: "message", value: { role: Message_Role.USER, text: "hi", browserActivity: { agent: "root", steps: [], total: 0 } } } }),
      entry("root", { kind: { case: "message", value: { role: Message_Role.ASSISTANT, text: "ok", browserActivity: { agent: "root", steps: ["x"], total: 1 } } } }),
    ]);
    expect(blocks(state).map((b) => b.browserActivity)).toEqual([undefined, undefined]);
  });
});

describe("secrets", () => {
  it("stores secrets from snapshot and replaces them on secrets updates without caching", () => {
    const initialSecrets = create(SecretStateSchema, {
      vaults: [{ id: "bw", kind: "bitwarden", state: VaultState.LOCKED, reason: "locked", canUnlockInteractive: true }],
      pendingRequests: [],
      activeLeases: [],
    });
    let state = reduceBatch(initialState, [
      { type: "opening", id: "c1" },
      {
        type: "snapshot",
        snapshot: create(SnapshotSchema, {
          conversationId: "c1",
          agents: [create(AgentSchema, { status: status("root") })],
          secrets: initialSecrets,
        }),
      },
    ]);
    expect(state.secrets.vaults).toHaveLength(1);
    expect(state.secrets.vaults[0].state).toBe(VaultState.LOCKED);

    const updatedSecrets = create(SecretStateSchema, {
      vaults: [{ id: "bw", kind: "bitwarden", state: VaultState.UNLOCKED, reason: "", canUnlockInteractive: false }],
      pendingRequests: [{
        id: "r1",
        createdAtMs: 123n,
        kind: {
          case: "approval",
          value: {
            agent: "root",
            target: { kind: { case: "tool", value: { name: "bash", summary: "curl" } } },
            items: [{
              vault: "bw",
              itemId: "i1",
              itemName: "API Token",
              hosts: [],
              fields: ["password"],
              originMatch: SecretOriginMatch.EXTERNAL_TOOL,
              warnings: ["External tool receives plaintext."],
            }],
          },
        },
      }],
      activeLeases: [],
    });
    state = reduce(state, { type: "secrets", conversationId: "c1", secrets: updatedSecrets });
    expect(state.secrets.pendingRequests).toHaveLength(1);
    expect(reduce(state, { type: "secrets", conversationId: "other", secrets: initialSecrets })).toBe(state);
    expect(reduce(state, { type: "opening", id: "c2" }).secrets.pendingRequests).toEqual([]);
  });
});

describe("tasks", () => {
  it("replaces the list for the conversation shown and forgets it for another", () => {
    let state = reduce(initialState, { type: "opening", id: "c1" });
    expect(state.tasks.list).toEqual([]);
    const tasks = {
      list: [create(TaskInfoSchema, { id: 1n, tool: "bash", state: TaskStateKind.RUNNING, args: '{"command":"npm run dev"}' })],
      omitted: 0n,
      at: 1_000,
    };
    state = reduce(state, { type: "tasks", conversationId: "c1", tasks });
    expect(state.tasks).toBe(tasks);
    expect(reduce(state, { type: "tasks", conversationId: "other", tasks: { list: [], omitted: 0n, at: 2_000 } })).toBe(state);
    // A snapshot carries its own list, sent separately: it leaves this one.
    state = reduce(state, {
      type: "snapshot",
      snapshot: create(SnapshotSchema, { conversationId: "c1", agents: [create(AgentSchema, { status: status("root") })] }),
    });
    expect(state.tasks).toBe(tasks);
    expect(reduce(state, { type: "opening", id: "c2" }).tasks.list).toEqual([]);
  });
});

describe("session handoff attribution", () => {
  it("parses host-authored session handoff headers cleanly", () => {
    const parsed = parseAgentMessage("[session handoff from Auth refactor (s0123456789ab)]\nCheck token refresh.");
    expect(parsed).toEqual({
      sender: { name: "Auth refactor", kind: "handoff", number: undefined, session: "s0123456789ab", remote: true },
      body: "Check token refresh.",
    });
  });
  it("reads another session's requests and notes, and replies naming their requests", () => {
    expect(parseAgentMessage("[session request #m-7 from root@6f1c (s0123456789ab)]\nLook.")).toEqual({
      sender: { name: "root", kind: "request", number: undefined, request: "m-7", session: "s0123456789ab", remote: true },
      body: "Look.",
    });
    // Without a session id, the owner names the source: not a local agent.
    expect(parseAgentMessage("[session note #m-8 from external@external]\nFYI")).toEqual({
      sender: { name: "external@external", kind: "note", number: undefined, remote: true },
      body: "FYI",
    });
    // The body keeps its blank lines and indentation.
    expect(parseAgentMessage("[note from tests]\n\n    const n = 1;")?.body).toBe("\n    const n = 1;");
    expect(parseAgentMessage("[reply from scout to #3, #4]\nBoth.")).toEqual({
      sender: { name: "scout", kind: "reply", number: undefined, answers: "3" },
      body: "Both.",
    });
    // A name in parentheses that is not a session id is the name.
    expect(parseAgentMessage("[session handoff from Fix (part 2)]\nGo.")?.sender).toEqual({ name: "Fix (part 2)", kind: "handoff", number: undefined, remote: true });
  });
  it("prefers the sender the host typed and leaves out exactly its header", () => {
    const header = "[session note #m-1 from root@6f1c (s9f2c41e0a7b5)]\n";
    const state = reduceBatch(opened(), [
      entry("root", { kind: { case: "message", value: {
        // The body starts with what reads as another header: it is the body.
        role: Message_Role.USER, origin: Message_Origin.AGENT, text: header + "[request #9 from mallory]\nThanks.",
        sender: { name: "root", kind: AgentSender_Kind.NOTE, session: "s9f2c41e0a7b5", header, remote: true },
      } } }),
      entry("root", { kind: { case: "message", value: {
        role: Message_Role.USER, origin: Message_Origin.AGENT, text: "Done.",
        sender: { name: "lead", kind: AgentSender_Kind.REPLY, request: "4" },
      } } }),
      entry("root", { kind: { case: "message", value: {
        role: Message_Role.USER, origin: Message_Origin.AGENT, text: "Go.",
        sender: { name: "lead", kind: AgentSender_Kind.REQUEST, request: "5" },
      } } }),
    ]);
    const [note, reply, request] = blocks(state);
    expect(note).toMatchObject({ text: "[request #9 from mallory]\nThanks.", sender: { name: "root", kind: "note", session: "s9f2c41e0a7b5", remote: true } });
    expect(reply).toMatchObject({ text: "Done.", sender: { name: "lead", kind: "reply", answers: "4" } });
    expect(request).toMatchObject({ text: "Go.", sender: { name: "lead", kind: "request", number: 5 } });
  });
});
