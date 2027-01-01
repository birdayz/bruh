import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Code } from "@connectrpc/connect";
import { AgentState, Message_Role, TurnEnded_Reason, type WatchResponse } from "@/gen/bruh/web/v1/web_pb";

const fetchSpy = vi.fn();
beforeEach(() => fetchSpy.mockClear());
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  expect(fetchSpy).not.toHaveBeenCalled();
});

/** Loads the demo as page `search` would and returns the client it took over. */
async function open(search = "") {
  vi.resetModules();
  vi.stubGlobal("location", { search });
  vi.stubGlobal("fetch", fetchSpy);
  await import("./demo");
  return (await import("@/lib/rpc")).client;
}
type Client = Awaited<ReturnType<typeof open>>;

it("answers device discovery and both schedule panels without a host", async () => {
  await open();
  expect(await (await fetch("/api/phone/devices")).json()).toEqual({ available: true, devices: [] });
  const listed = await (await fetch("/api/schedules?project=demo")).json();
  expect(listed.nextOffset).toBeNull();
  expect(listed.schedules.map((s: { name: string; target: { conversationId: string } }) => [s.name, s.target.conversationId])).toEqual([
    ["Hourly build check", "schedules"],
    ["Standup summary", "standup"],
  ]);
  expect(await (await fetch("/api/schedule-runs?offset=0")).json()).toEqual({ runs: [], nextOffset: null });
});

/** The first message of a stream, which is then cancelled. */
async function first<T>(start: (options: { signal: AbortSignal }) => AsyncIterable<T>) {
  const abort = new AbortController();
  try {
    for await (const message of start({ signal: abort.signal })) return message;
  } finally {
    abort.abort();
  }
  throw new Error("The stream ended before its first message.");
}

/** Reads a stream in the background until it is closed. */
function collect<T>(start: (options: { signal: AbortSignal }) => AsyncIterable<T>) {
  const abort = new AbortController();
  const items: T[] = [];
  const done = (async () => {
    for await (const item of start({ signal: abort.signal })) items.push(item);
  })().catch(() => {});
  return { items, close: () => (abort.abort(), done) };
}

/** What a conversation's stream said about its agents, in order. */
const changes = (items: WatchResponse[]) =>
  items.flatMap(({ update }) => (update.case === "agent" ? [update.value.change] : []));

async function conversations(client: Client) {
  const { update } = await first((options) => client.watchConversations({}, options));
  if (update.case !== "snapshot") throw new Error(`Unexpected ${update.case}`);
  return update.value.conversations;
}

async function snapshot(client: Client, conversationId: string) {
  const { update } = await first((options) => client.watch({ conversationId }, options));
  if (update.case !== "snapshot") throw new Error(`Unexpected ${update.case}`);
  return update.value;
}

/** A conversation's stream, with the first message delivered. */
async function watching(client: Client, conversationId = "new") {
  vi.useFakeTimers({ toFake: ["setTimeout"] });
  const stream = collect((options) => client.watch({ conversationId }, options));
  await vi.advanceTimersByTimeAsync(50);
  return stream;
}

it("lists six projects, with the first two titles and Kyoto in place", async () => {
  const client = await open();
  const list = await conversations(client);
  expect(list).toHaveLength(36);
  expect(list.slice(0, 2).map((chat) => chat.title)).toEqual(["Tighten up the settings panel", "Preview the new landing page"]);
  expect(list[4]).toMatchObject({ id: "chat4", title: "Kyoto and Osaka itinerary" });
  expect(new Set(list.map((chat) => chat.cwd)).size).toBe(6);
  expect((await client.getAccount({})).cwd).toBe(list[0].cwd);
});

it("grows with ?many, empties with ?empty and signs out with ?login", async () => {
  const many = await open("?many");
  const list = await conversations(many);
  expect(list).toHaveLength(120);
  expect(new Set(list.map((chat) => chat.cwd)).size).toBe(17);
  expect((await many.listProviders({})).providers.length).toBeGreaterThan(7);
  const empty = await open("?empty");
  expect(await conversations(empty)).toHaveLength(0);
  expect((await empty.listProviders({})).providers).toHaveLength(0);
  expect((await empty.listProviders({})).defaultProvider).toBeUndefined();
  const first = await open("?first");
  expect((await first.listProviders({})).firstRun).toBe(true);
  const [server] = (await first.getProviderSetup({})).providers;
  await first.saveProviderSetup({ provider: server.id, select: true });
  expect((await first.listProviders({})).firstRun).toBe(false);
  const login = await open("?login");
  await expect(login.getAccount({})).rejects.toMatchObject({ code: Code.Unauthenticated });
});

it("reports usage for a ready provider and models for each", async () => {
  const client = await open();
  const { providers } = await client.listProviders({});
  expect(providers.map((p) => p.available)).toEqual([true, true, true, false]);
  const { report } = await client.getProviderQuota({ provider: providers[0].id });
  expect(report?.snapshot?.meters.map((meter) => meter.sourceLabel)).toEqual(["5 hours", "Weekly"]);
  const info = await client.getModelInfo({ provider: providers[1].id });
  expect(info.models).toContain(info.defaultModel);
});

it("shows tool calls, a long page and a busy agent tree", async () => {
  const client = await open();
  const kinds = (await snapshot(client, "chat0")).agents[0].transcript.map((entry) => entry.kind.case);
  expect(kinds).toEqual(["message", "reasoning", "toolCall", "toolResult", "message"]);
  expect((await snapshot(client, "new")).agents[0].transcript).toHaveLength(0);
  const long = (await snapshot(client, "long")).agents[0].transcript;
  expect(long.some((entry) => entry.kind.case === "toolResult" && entry.kind.value.isError)).toBe(true);
  const fix = long.find((entry) => entry.kind.case === "toolResult" && entry.kind.value.id === "fix");
  const { parsePresentation } = await import("@/lib/chat");
  const script = parsePresentation(fix?.kind.case === "toolResult" ? fix.kind.value.presentationJson : undefined);
  expect(script?.files?.[0].added).toBe(1);
  expect(script?.calls[0].name).toBe("read");
  const busy = await snapshot(client, "agents");
  expect(busy.agents.map((agent) => agent.status?.name)).toEqual(["root", "visuals", "tests", "navigation"]);
  expect(busy.agents[0].status?.state).toBe(AgentState.RUNNING);
  expect(busy.taskList?.tasks).toHaveLength(4);
});

it("shows every schedule action under the scripts that made them", async () => {
  const client = await open();
  const { effectsOf } = await import("@/lib/chat");
  const { Schedule_Action: Action } = await import("@/gen/bruh/web/v1/effects_pb");
  const scripts = (await snapshot(client, "schedules")).agents[0].transcript.flatMap((entry) =>
    entry.kind.case === "toolResult" ? [effectsOf(entry.kind.value.effects).schedules ?? []] : []);
  expect(scripts.map((changes) => changes.map((s) => [s.action, s.name]))).toEqual([
    [[Action.CREATED, "Look at the deploy"], [Action.CREATED, "Hourly build check"], [Action.CREATED, "Standup summary"]],
    [[Action.UPDATED, "Hourly build check"], [Action.PAUSED, "Standup summary"], [Action.DELETED, "Look at the deploy"]],
    [[Action.RESUMED, "Standup summary"]],
  ]);
  // Pausing and resuming change the state, not the standup's definition.
  const standups = scripts.flat().filter((s) => s.name === "Standup summary");
  const definitions = standups.map(({ message, timing, target }) => JSON.stringify({ message, timing, target }));
  expect(new Set(definitions).size).toBe(1);
  expect(standups[0].message.split("\n")).toHaveLength(2);
});

it("shows a direct skill load and a script's two", async () => {
  const client = await open();
  const { effectsOf } = await import("@/lib/chat");
  const loads = (await snapshot(client, "skills")).agents[0].transcript.flatMap((entry) =>
    entry.kind.case === "toolResult" ? [effectsOf(entry.kind.value.effects).skills?.map((s) => s.name) ?? []] : []);
  expect(loads).toEqual([["code-review"], ["ui-copy", "browser"]]);
});

it("shows what scripts sent and what came back, then the replies, typed", async () => {
  const client = await open();
  const { effectsOf } = await import("@/lib/chat");
  const { AgentSender_Kind: Kind } = await import("@/gen/bruh/web/v1/web_pb");
  const transcript = (await snapshot(client, "messages")).agents[0].transcript;
  const sent = transcript.flatMap((entry) =>
    entry.kind.case === "toolResult" ? [effectsOf(entry.kind.value.effects).messages?.map((m) =>
      [m.to.case === "session" ? m.to.value.title : m.to.value, m.request, m.outcome.case ?? "queued"]) ?? []] : []);
  expect(sent).toEqual([
    [["reviewer", "1", "queued"], ["Docs site", "", "queued"]],
    [["tests", "2", "answer"], ["navigation", "3", "failure"]],
  ]);
  const senders = transcript.flatMap((entry) =>
    entry.kind.case === "message" && entry.kind.value.sender ? [entry.kind.value.sender] : []);
  // Each as the host writes it: the header leads the text.
  const texts = transcript.flatMap((entry) => entry.kind.case === "message" && entry.kind.value.sender ? [entry.kind.value.text] : []);
  expect(texts.map((text) => text.split("\n")[0])).toEqual([
    "[reply from reviewer to #1]",
    "[session note #m-1 from root@6f1c3a (s9f2c41e0a7b5)]",
  ]);
  expect(senders.map((s) => s.header)).toEqual(texts.map((text) => text.split("\n")[0] + "\n"));
  expect(senders.map((s) => [s.name, s.kind, s.request, s.session])).toEqual([
    ["reviewer", Kind.REPLY, "1", ""],
    ["root", Kind.NOTE, "", "s9f2c41e0a7b5"],
  ]);
});

it("remembers where a conversation started and which model was picked", async () => {
  const client = await open();
  const { id } = await client.createConversation({ cwd: "/home/demo/projects/japan-trip" });
  expect((await snapshot(client, id)).agents[0].status?.cwd).toBe("/home/demo/projects/japan-trip");
  await client.configure({ conversationId: id, model: "aurora-2-max" });
  expect((await snapshot(client, id)).agents[0].status?.model).toBe("aurora-2-max");
});

it("answers a sent message on the open stream", async () => {
  const client = await open();
  const stream = await watching(client);
  await client.send({ conversationId: "new", agent: "", text: "Hello" });
  await vi.advanceTimersByTimeAsync(10_000);
  await stream.close();
  const seen = changes(stream.items).map((change) => change.case);
  expect(seen[0]).toBe("entry");
  expect(seen.filter((change) => change === "delta").length).toBeGreaterThan(5);
  expect(changes(stream.items).flatMap((change) => (change.case === "turnEnded" ? [change.value.reason] : []))).toEqual([TurnEnded_Reason.COMPLETE]);
});

it("ends the turn when Stop is pressed", async () => {
  const client = await open();
  const stream = await watching(client);
  await client.send({ conversationId: "new", agent: "", text: "Hello" });
  await vi.advanceTimersByTimeAsync(600);
  await client.stop({ conversationId: "new" });
  await vi.advanceTimersByTimeAsync(5_000);
  await stream.close();
  const seen = changes(stream.items);
  expect(seen.flatMap((change) => (change.case === "turnEnded" ? [change.value.reason] : []))).toEqual([TurnEnded_Reason.STOPPED]);
  const answered = seen.some((c) => c.case === "entry" && c.value.kind.case === "message" && c.value.kind.value.role === Message_Role.ASSISTANT);
  expect(answered).toBe(false);
});

it("sends a reply only to the watch it was sent on", async () => {
  const client = await open();
  const older = await watching(client);
  await client.send({ conversationId: "new", agent: "", text: "Hello" });
  await older.close();
  const newer = collect((options) => client.watch({ conversationId: "new" }, options));
  await vi.advanceTimersByTimeAsync(10_000);
  await newer.close();
  expect(newer.items.map(({ update }) => update.case)).toEqual(["snapshot"]);
});

it("keeps the newer watch when an older one for the same conversation closes", async () => {
  const client = await open();
  const older = await watching(client);
  const newer = collect((options) => client.watch({ conversationId: "new" }, options));
  await vi.advanceTimersByTimeAsync(50);
  await older.close();
  await client.send({ conversationId: "new", agent: "", text: "Hello" });
  await vi.advanceTimersByTimeAsync(10_000);
  await newer.close();
  expect(changes(newer.items).some((change) => change.case === "turnEnded")).toBe(true);
});

it("sends heartbeats on a quiet stream", async () => {
  const client = await open();
  vi.useFakeTimers({ toFake: ["setTimeout"] });
  const stream = collect((options) => client.watchHost({}, options));
  await vi.advanceTimersByTimeAsync(31_000);
  await stream.close();
  expect(stream.items.map(({ update }) => update.case)).toEqual(["mcp", "heartbeat", "heartbeat"]);
});

it("fails what it does not fake without a request", async () => {
  const client = await open();
  await expect(client.forkConversation({ sourceConversationId: "chat0" })).rejects.toMatchObject({ code: Code.Unimplemented });
  const { binaryClient } = await import("@/lib/rpc");
  await expect(binaryClient.browserInput({ conversationId: "chat0" })).rejects.toMatchObject({ code: Code.Unimplemented });
});
