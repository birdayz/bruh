import { create, toBinary, type MessageInitShape } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";
import {
  AgentSchema, AgentState, AgentUpdateSchema, EntrySchema, Message_Role,
  SnapshotSchema, type Agent, type Entry,
} from "@/gen/bruh/web/v1/web_pb";
import { initialState, reduce, reduceBatch } from "./chat";
import { boundedSnapshot, CACHE_BYTES, CACHE_ENTRIES, decodeTranscriptCache, TranscriptLog } from "./transcript-cache";

const message = (text: string): Entry => create(EntrySchema, {
  kind: { case: "message", value: { role: Message_Role.ASSISTANT, text } },
});
const call = (id: string): Entry => create(EntrySchema, {
  kind: { case: "toolCall", value: { id, name: "bash", args: "{}" } },
});
const result = (id: string, output = "done"): Entry => create(EntrySchema, {
  kind: { case: "toolResult", value: { id, output } },
});
const agent = (name = "root", extra: Omit<MessageInitShape<typeof AgentSchema>, "$typeName"> = {}) => create(AgentSchema, {
  status: { name, state: AgentState.RUNNING, provider: { type: "mock", name: "default" }, model: "m", lastError: "stale", pendingActions: 2, contextTokens: 100n },
  transcript: [message("old")], transcriptEpoch: 42n, transcriptRevision: 0n,
  ...extra,
});
const snapshot = (agents = [agent()]) => create(SnapshotSchema, {
  conversationId: "c1", title: "Cached title", titleRevision: 1n, agents,
});
const entry = (log: TranscriptLog, value: Entry, revision = 0n, name = "root") => log.update(create(AgentUpdateSchema, {
  agent: name, transcriptRevision: revision, change: { case: "entry", value },
}));
const cached = (log: TranscriptLog) => decodeTranscriptCache("c1", log.encode())!;
const texts = (a: Agent) => a.transcript.map(e => e.kind.case === "message" ? e.kind.value.text : e.kind.case);

describe("transcript resume", () => {
  it("joins only the offered prefix and replaces all ephemeral state", () => {
    const seed = snapshot([agent("root", { streamingText: "not cached", streamingReasoning: "not cached either", delivery: { owner: "old" } })]);
    const log = new TranscriptLog("c1", seed);
    const offered = log.offer();
    expect(offered.transcriptCache[0]).toMatchObject({ agent: "root", epoch: 42n, start: 0n, end: 1n, revision: 0n });
    const fresh = snapshot([agent("root", { transcript: [message("new")], transcriptStart: 1n, transcriptResumed: true, streamingText: "fresh draft", delivery: { owner: "fresh" } })]);
    const merged = log.accept(fresh, offered);
    expect(texts(merged.agents[0])).toEqual(["old", "new"]);
    expect(merged.agents[0].transcriptStart).toBe(0n);
    expect(merged.agents[0].streamingText).toBe("fresh draft");
    expect(merged.agents[0].delivery?.owner).toBe("fresh");
    expect(log.offer().transcriptCache[0].end).toBe(2n);
    const persisted = cached(log).agents[0];
    expect(persisted.streamingText).toBe("");
    expect(persisted.streamingReasoning).toBe("");
    expect(persisted.delivery).toBeUndefined();
    expect(persisted.lastPrompt).toBeUndefined();
    expect(persisted.status).toMatchObject({ provider: { type: "mock", name: "default" }, lastError: "", pendingActions: 0 });
    expect(persisted.status?.contextTokens).toBeUndefined();
  });

  it("unchanged resume sends no entries and does not duplicate any messages", () => {
    const log = new TranscriptLog("c1", snapshot());
    const offered = log.offer();
    const merged = log.accept(snapshot([agent("root", { transcript: [], transcriptStart: 1n, transcriptResumed: true })]), offered);
    expect(texts(merged.agents[0])).toEqual(["old"]);
    expect(log.offer().transcriptCache[0].end).toBe(1n);
  });

  it("rejects mismatched epochs, revisions, ends, missing prefixes and unsolicited deltas", () => {
    for (const extra of [{ transcriptEpoch: 43n }, { transcriptRevision: 1n }, { transcriptStart: 2n }]) {
      const log = new TranscriptLog("c1", snapshot());
      const offered = log.offer();
      expect(() => log.accept(snapshot([agent("root", { transcript: [], transcriptStart: 1n, transcriptResumed: true, ...extra })]), offered)).toThrow();
    }
    const log = new TranscriptLog("c1");
    const delta = snapshot([agent("root", { transcriptResumed: true })]);
    expect(() => log.accept(delta, log.offer())).toThrow();
    expect(() => log.accept(delta)).toThrow();
    log.reset();
    expect(log.offer().transcriptCache).toEqual([]);
  });

  it("replaces windows on epoch changes, lag recovery and agent removal", () => {
    const log = new TranscriptLog("c1", snapshot([agent(), agent("child")]));
    const offered = log.offer();
    const fresh = snapshot([agent("root", { transcript: [message("replacement")], transcriptEpoch: 99n, transcriptStart: 10n })]);
    const merged = log.accept(fresh, offered);
    expect(merged.agents).toHaveLength(1);
    expect(texts(merged.agents[0])).toEqual(["replacement"]);
    expect(log.offer().transcriptCache[0]).toMatchObject({ epoch: 99n, start: 10n, end: 11n });
    log.removed(["root"]);
    expect(log.offer().transcriptCache).toEqual([]);
  });

  it("counts settled entries, not streamed tokens, and replaces enriched results in place", () => {
    const log = new TranscriptLog("c1", snapshot([agent("root", { transcript: [call("a"), result("a")] })]));
    log.update(create(AgentUpdateSchema, { agent: "root", change: { case: "delta", value: { text: "draft" } } }));
    expect(log.offer().transcriptCache[0].end).toBe(2n);
    entry(log, result("a", "enriched"), 1n);
    expect(log.offer().transcriptCache[0]).toMatchObject({ revision: 1n, end: 2n });
    expect(cached(log).agents[0].transcript[1].kind).toMatchObject({ case: "toolResult", value: { output: "enriched" } });
    entry(log, message("completed"), 1n);
    expect(log.offer().transcriptCache[0].end).toBe(3n);
    // An enrichment outside the retained window must not append a new entry.
    entry(log, result("older", "enriched outside"), 2n);
    expect(log.offer().transcriptCache[0]).toMatchObject({ revision: 2n, end: 3n });
  });

  it("stamps cached reasoning from the step's usage without losing the next entry or moving the revision", () => {
    const reasoning = (text: string): Entry => create(EntrySchema, { kind: { case: "reasoning", value: { text } } });
    const usage = (times: { entry: bigint; ms?: bigint }[]) => log.update(create(AgentUpdateSchema, {
      agent: "root", change: { case: "status", value: { name: "root", lastStepUsage: { reasoningTimes: times } } },
    }));
    const thinking = (a: Agent) => a.transcript.map(e => e.kind.case === "reasoning" ? e.kind.value.thinkingMs : null);
    const log = new TranscriptLog("c1", snapshot([agent("root", { transcript: [message("go"), reasoning("[Reasoning redacted]"), reasoning("plan")] })]));
    usage([{ entry: 1n }, { entry: 2n, ms: 2400n }]);
    // The step's next entry, at the unchanged revision, still appends.
    entry(log, call("a"));
    const offered = log.offer();
    expect(offered.transcriptCache[0]).toMatchObject({ revision: 0n, end: 4n });
    expect(thinking(cached(log).agents[0])).toEqual([null, undefined, 2400n, null]);
    // Reconnected after stamps made while away: the last step's usage restamps.
    const fresh = snapshot([agent("root", {
      status: { name: "root", lastStepUsage: { reasoningTimes: [{ entry: 1n, ms: 900n }] } },
      transcript: [], transcriptStart: 4n, transcriptResumed: true,
    })]);
    expect(thinking(log.accept(fresh, offered).agents[0])).toEqual([null, 900n, 2400n, null]);
  });

  it("extends earlier pages only for matching epochs and contiguous boundaries", () => {
    const log = new TranscriptLog("c1", snapshot([agent("root", { transcriptStart: 10n })]));
    log.earlier("root", 41n, 10n, 9n, [message("wrong epoch")], 0n);
    log.earlier("root", 42n, 9n, 8n, [message("wrong boundary")], 0n);
    log.earlier("root", 42n, 10n, 8n, [message("wrong length")], 0n);
    expect(log.offer().transcriptCache[0].start).toBe(10n);
    log.earlier("root", 42n, 10n, 9n, [message("earlier")], 0n);
    expect(texts(cached(log).agents[0])).toEqual(["earlier", "old"]);
    expect(log.offer().transcriptCache[0]).toMatchObject({ start: 9n, end: 11n });
  });

  it("discards delayed earlier pages after an out-of-window enrichment", () => {
    const log = new TranscriptLog("c1", snapshot([agent("root", { transcriptStart: 2n })]));
    const revision = log.pageRevision("root", 42n)!;
    const page = [call("a"), result("a", "old")];
    entry(log, result("a", "enriched"), 1n);
    expect(log.earlier("root", 42n, 2n, 0n, page, revision)).toBe(false);
    expect(log.offer().transcriptCache[0]).toMatchObject({ revision: 1n, start: 2n, end: 3n });
    expect(texts(cached(log).agents[0])).toEqual(["old"]);
    expect(log.earlier("root", 42n, 2n, 0n, [call("a"), result("a", "enriched")], 1n)).toBe(true);
    expect(cached(log).agents[0].transcript[1].kind).toMatchObject({ case: "toolResult", value: { output: "enriched" } });
  });

  it("does not cache new agents until a snapshot provides their epoch", () => {
    const log = new TranscriptLog("c1", snapshot());
    log.update(create(AgentUpdateSchema, { agent: "child", change: { case: "status", value: { name: "child", parent: "root", depth: 1 } } }));
    entry(log, message("child reply"), 0n, "child");
    expect(log.offer().transcriptCache.map(cursor => cursor.agent)).toEqual(["root"]);
    log.title("New name", 3n);
    log.title("Stale name", 2n);
    expect(cached(log).title).toBe("New name");
  });
});

describe("bounded cache", () => {
  it("shares the entry limit across the tree, retaining the newest contiguous suffix", () => {
    expect(CACHE_ENTRIES).toBe(1000);
    expect(CACHE_BYTES).toBe(2 * 1024 * 1024);
    const entries = Array.from({ length: 1050 }, (_, n) => message(String(n)));
    const bounded = boundedSnapshot(snapshot([agent("root", { transcript: entries }), agent("child")]));
    expect(bounded.agents).toHaveLength(1);
    expect(bounded.agents[0].transcript).toHaveLength(1000);
    expect(bounded.agents[0].transcriptStart).toBe(50n);
    expect(texts(bounded.agents[0]).at(-1)).toBe(String(CACHE_ENTRIES + 49));
  });

  it("honors the byte budget and never splits a tool exchange", () => {
    const bounded = boundedSnapshot(snapshot([agent("root", { transcript: [message("before"), call("a"), result("a", "x".repeat(CACHE_BYTES)), message("latest")] })]));
    expect(toBinary(SnapshotSchema, bounded).byteLength).toBeLessThanOrEqual(CACHE_BYTES);
    expect(texts(bounded.agents[0])).toEqual(["latest"]);
    expect(bounded.agents[0].transcriptStart).toBe(3n);
    const tooLarge = boundedSnapshot(snapshot([agent("root", { transcript: [call("a"), result("a", "x".repeat(CACHE_BYTES))] })]));
    expect(tooLarge.agents).toEqual([]);
  });

  it("shares the byte budget across root and children and bounds agent cursors", () => {
    const bounded = boundedSnapshot(snapshot([
      agent("root", { transcript: [message("r".repeat(1500 * 1024))] }),
      agent("child", { transcript: [message("c".repeat(1500 * 1024))] }),
    ]));
    expect(toBinary(SnapshotSchema, bounded).byteLength).toBeLessThanOrEqual(2 * 1024 * 1024);
    expect(bounded.agents.map(a => a.status?.name)).toEqual(["root"]);
    const tree = boundedSnapshot(snapshot(Array.from({ length: 300 }, (_, i) => agent(`agent-${i}`, { transcript: [] }))));
    expect(tree.agents).toHaveLength(256);
    expect(new TranscriptLog("c1", tree).offer().transcriptCache).toHaveLength(256);
  });

  it("does not cut off a call when its result alone fits the entry budget", () => {
    const transcript = [call("a"), ...Array.from({ length: 1000 }, () => message("between")), result("a"), message("latest")];
    const bounded = boundedSnapshot(snapshot([agent("root", { transcript })]));
    expect(texts(bounded.agents[0])).toEqual(["latest"]);
    expect(bounded.agents[0].transcriptStart).toBe(1002n);
  });

  it("does not persist a result whose call has fallen outside its raw window", () => {
    const bounded = boundedSnapshot(snapshot([agent("root", { transcript: [result("missing"), message("later")], transcriptStart: 5n })]));
    expect(texts(bounded.agents[0])).toEqual(["later"]);
    expect(bounded.agents[0].transcriptStart).toBe(6n);
  });

  it("does not persist identity metadata that alone exceeds the byte cap", () => {
    const oversized = { ...snapshot(), title: "x".repeat(2 * 1024 * 1024) };
    expect(boundedSnapshot(oversized).agents).toEqual([]);
    expect(new TranscriptLog("c1", oversized).encode()).toBeUndefined();
  });

  it("ignores corrupt, cross-conversation, duplicate, oversized or invalid cached data", () => {
    expect(decodeTranscriptCache("c1", new Uint8Array([255]))).toBeUndefined();
    expect(decodeTranscriptCache("c2", toBinary(SnapshotSchema, snapshot()))).toBeUndefined();
    expect(decodeTranscriptCache("c1", toBinary(SnapshotSchema, snapshot([agent(), agent()])))).toBeUndefined();
    expect(decodeTranscriptCache("c1", new Uint8Array(CACHE_BYTES + 1))).toBeUndefined();
    expect(decodeTranscriptCache("c1", toBinary(SnapshotSchema, snapshot(Array.from({ length: 257 }, (_, i) => agent(`agent-${i}`, { transcript: [] })))))).toBeUndefined();
    expect(decodeTranscriptCache("c1", toBinary(SnapshotSchema, snapshot([agent("root", { transcript: Array.from({ length: 1001 }, () => message("entry")) })])))).toBeUndefined();
    expect(decodeTranscriptCache("c1", toBinary(SnapshotSchema, snapshot([agent("root", { transcriptStart: 0xffffffffffffffffn })])))).toBeUndefined();
    expect(decodeTranscriptCache("c1", toBinary(SnapshotSchema, snapshot([agent("x".repeat(65))])))).toBeUndefined();
    expect(decodeTranscriptCache("c1", toBinary(SnapshotSchema, snapshot([agent("é".repeat(33))])))).toBeUndefined();
  });
});

it("shows cached entries without enabling commands, then replaces stale drafts with fresh server output", () => {
  const log = new TranscriptLog("c1", snapshot());
  const seed = cached(log);
  let state = reduceBatch(initialState, [{ type: "opening", id: "c1" }, { type: "cached", snapshot: seed }]);
  expect(state.ready).toBe(false);
  expect(state.agents[0].blocks.map(block => block.text)).toEqual(["old"]);
  const offered = log.offer();
  const fresh = snapshot([agent("root", { transcript: [message("finished")], transcriptStart: 1n, transcriptResumed: true })]);
  state = reduce(state, { type: "snapshot", snapshot: log.accept(fresh, offered) });
  expect(state.ready).toBe(true);
  expect(state.agents[0].blocks.map(block => block.text)).toEqual(["old", "finished"]);
  expect(state.agents[0].blocks.some(block => block.streaming)).toBe(false);
  expect(reduce(state, { type: "cached", snapshot: seed })).toBe(state);
});
