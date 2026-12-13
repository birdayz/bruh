import { create, fromBinary, toBinary } from "@bufbuild/protobuf";
import {
  AgentSchema,
  AgentStatusSchema,
  EntrySchema,
  SnapshotSchema,
  TranscriptCursorSchema,
  type Agent,
  type AgentUpdate,
  type Entry,
  type Snapshot,
  type TranscriptCursor,
} from "@/gen/bruh/web/v1/web_pb";

export const CACHE_ENTRIES = 1000;
export const CACHE_BYTES = 2 * 1024 * 1024;
const CACHE_AGENTS = 256;
const validName = (name: string) => name.length > 0 && new TextEncoder().encode(name).byteLength <= 64;

/** Only identity and tree/layout metadata survive; runtime state is always fresh. */
function settledAgent(agent: Agent): Agent {
  return create(AgentSchema, {
    status: agent.status && create(AgentStatusSchema, {
      name: agent.status.name,
      parent: agent.status.parent,
      depth: agent.status.depth,
      provider: agent.status.provider,
      model: agent.status.model,
      cwd: agent.status.cwd,
    }),
    transcript: agent.transcript,
    transcriptStart: agent.transcriptStart,
    transcriptEpoch: agent.transcriptEpoch,
    transcriptRevision: agent.transcriptRevision,
  });
}

/**
 * Stamps the reasoning entries a main step's usage names with their thinking
 * times, as the server stamped its own.
 */
function thought(agent: Agent): Agent {
  const usage = agent.status?.lastStepUsage;
  if (!usage || usage.auxiliary || !usage.reasoningTimes.length) return agent;
  let transcript = agent.transcript;
  for (const time of usage.reasoningTimes) {
    if (time.ms === undefined) continue;
    const i = Number(time.entry - agent.transcriptStart);
    const entry = transcript[i];
    if (time.entry < agent.transcriptStart || entry?.kind.case !== "reasoning" || entry.kind.value.thinkingMs === time.ms) continue;
    if (transcript === agent.transcript) transcript = [...transcript];
    transcript[i] = create(EntrySchema, { ...entry, kind: { case: "reasoning", value: { ...entry.kind.value, thinkingMs: time.ms } } });
  }
  return transcript === agent.transcript ? agent : { ...agent, transcript };
}

/** Latest contiguous suffix that fits, without orphaning any tool result. */
function tail(entries: Entry[], count: number, budget: number): number {
  const calls = new Map<string, number>();
  entries.forEach((entry, i) => {
    if (entry.kind.case === "toolCall") calls.set(entry.kind.value.id, i);
  });
  let cut = entries.length;
  let needed = Infinity;
  let bytes = 0;
  for (let i = entries.length - 1; i >= 0 && entries.length - i <= count; i--) {
    // Includes the enclosing protobuf field tag and length (an upper bound).
    bytes += toBinary(EntrySchema, entries[i]).byteLength + 10;
    if (bytes > budget) break;
    const entry = entries[i];
    if (entry.kind.case === "toolResult")
      needed = Math.min(needed, calls.get(entry.kind.value.id) ?? -1);
    if (needed >= i) cut = i;
  }
  return cut;
}

/** Root first; agents share both limits, so a large tree cannot multiply them. */
export function boundedSnapshot(snapshot: Snapshot): Snapshot {
  const agents = snapshot.agents
    .filter(agent => agent.status && validName(agent.status.name) && agent.transcriptEpoch !== 0n)
    .slice(0, CACHE_AGENTS)
    .map(settledAgent);
  const result = create(SnapshotSchema, {
    conversationId: snapshot.conversationId,
    title: snapshot.title,
    titleRevision: snapshot.titleRevision,
    agents: agents.map(agent => ({ ...agent, transcript: [], transcriptStart: agent.transcriptStart + BigInt(agent.transcript.length) })),
  });
  let budget = CACHE_BYTES - toBinary(SnapshotSchema, result).byteLength;
  let count = CACHE_ENTRIES;
  result.agents = agents.flatMap(agent => {
    const cut = tail(agent.transcript, count, budget);
    const transcript = agent.transcript.slice(cut);
    // An empty cursor at the end of a nonempty transcript would suppress its
    // latest answer on resume. Let the server send a normal window instead.
    if (!transcript.length && agent.transcriptStart + BigInt(agent.transcript.length) > 0n) return [];
    for (const entry of transcript) budget -= toBinary(EntrySchema, entry).byteLength + 10;
    count -= transcript.length;
    return [{ ...agent, transcript, transcriptStart: agent.transcriptStart + BigInt(cut) }];
  });
  // Identity metadata alone can exceed the cap: never persist an oversized row.
  if (toBinary(SnapshotSchema, result).byteLength > CACHE_BYTES) result.agents = [];
  return result;
}

export function decodeTranscriptCache(id: string, bytes?: Uint8Array): Snapshot | undefined {
  if (!bytes || bytes.byteLength > CACHE_BYTES) return undefined;
  try {
    const snapshot = fromBinary(SnapshotSchema, bytes);
    const names = new Set<string>();
    if (snapshot.conversationId !== id || snapshot.agents.length > CACHE_AGENTS) return undefined;
    for (const agent of snapshot.agents) {
      if (!agent.status || !validName(agent.status.name) || names.has(agent.status.name) || agent.transcriptEpoch === 0n) return undefined;
      if (agent.transcriptStart + BigInt(agent.transcript.length) > 0xffffffffffffffffn) return undefined;
      names.add(agent.status.name);
    }
    if (snapshot.agents.reduce((n, agent) => n + agent.transcript.length, 0) > CACHE_ENTRIES) return undefined;
    return boundedSnapshot(snapshot);
  } catch { return undefined; }
}

export type CacheOffer = { agents: Agent[]; transcriptCache: TranscriptCursor[] };

/**
 * Raw settled wire entries, separate from display blocks (two entries can form
 * one tool block). Never counts streamed tokens as entries or restores commands.
 */
export class TranscriptLog {
  private snapshot: Snapshot;

  constructor(readonly id: string, seed?: Snapshot) {
    this.snapshot = seed ?? create(SnapshotSchema, { conversationId: id });
  }

  /** Captures exactly the immutable prefix offered by one Watch attempt. */
  offer(): CacheOffer {
    this.snapshot = boundedSnapshot(this.snapshot);
    return {
      agents: this.snapshot.agents,
      transcriptCache: this.snapshot.agents.map(agent => create(TranscriptCursorSchema, {
        agent: agent.status!.name,
        epoch: agent.transcriptEpoch,
        revision: agent.transcriptRevision,
        start: agent.transcriptStart,
        end: agent.transcriptStart + BigInt(agent.transcript.length),
      })),
    };
  }

  accept(snapshot: Snapshot, offered?: CacheOffer): Snapshot {
    if (snapshot.conversationId !== this.id) throw new Error("Conversation changed while reconnecting.");
    const agents = snapshot.agents.map(agent => {
      if (!agent.transcriptResumed) return agent;
      const cached = offered?.agents.find(old => old.status?.name === agent.status?.name);
      if (!cached || cached.transcriptEpoch !== agent.transcriptEpoch || cached.transcriptRevision !== agent.transcriptRevision || cached.transcriptStart + BigInt(cached.transcript.length) !== agent.transcriptStart)
        throw new Error("Transcript cache changed while reconnecting.");
      return { ...agent, transcript: [...cached.transcript, ...agent.transcript], transcriptStart: cached.transcriptStart, transcriptResumed: false };
    });
    const merged = { ...snapshot, agents };
    this.snapshot = boundedSnapshot(merged);
    return merged;
  }

  update(update: AgentUpdate): void {
    const change = update.change;
    const name = update.agent || (change.case === "status" ? change.value.name : "");
    let agents = this.snapshot.agents;
    if (change.case === "status" && !agents.some(agent => agent.status?.name === name))
      agents = [...agents, create(AgentSchema, { status: change.value })];
    this.snapshot = { ...this.snapshot, agents: agents.map(agent => {
      if (agent.status?.name !== name) return agent;
      // A status that stamped reasoning enriched settled entries, and says so
      // with the revision after it; one without a revision stamped nothing.
      if (change.case === "status")
        return update.transcriptRevision === undefined
          ? { ...agent, status: change.value }
          : { ...thought({ ...agent, status: change.value }), transcriptRevision: update.transcriptRevision };
      if (change.case !== "entry") return agent;
      const entry = change.value;
      const kind = entry.kind;
      const index = kind.case === "toolCall" || kind.case === "toolResult"
        ? agent.transcript.findIndex(old => old.kind.case === kind.case && old.kind.value.id === kind.value.id)
        : -1;
      // An enrichment may name a result older than our bounded window. It
      // changes the revision, not the entry count or this window's end.
      const replacement = update.transcriptRevision !== undefined && update.transcriptRevision > agent.transcriptRevision;
      const transcript = index >= 0
        ? agent.transcript.map((old, i) => i === index ? entry : old)
        : replacement ? agent.transcript : [...agent.transcript, entry];
      return { ...agent, transcript, transcriptRevision: update.transcriptRevision ?? agent.transcriptRevision };
    }) };
  }

  pageRevision(name: string, epoch: bigint): bigint | undefined {
    return this.snapshot.agents.find(agent => agent.status?.name === name && agent.transcriptEpoch === epoch)?.transcriptRevision;
  }

  earlier(name: string, epoch: bigint, before: bigint, start: bigint, entries: Entry[], revision: bigint): boolean {
    const agent = this.snapshot.agents.find(agent => agent.status?.name === name && agent.transcriptEpoch === epoch);
    // A page can have been serialized before an out-of-window enrichment.
    // Never label those older contents with the newer revision from Watch.
    if (!agent || agent.transcriptRevision !== revision || agent.transcriptStart !== before || start + BigInt(entries.length) !== before) return false;
    this.snapshot = { ...this.snapshot, agents: this.snapshot.agents.map(old => old === agent
      ? { ...old, transcriptStart: start, transcript: [...entries, ...old.transcript] }
      : old,
    ) };
    return true;
  }

  removed(names: string[]): void {
    this.snapshot = { ...this.snapshot, agents: this.snapshot.agents.filter(agent => !names.includes(agent.status?.name ?? "")) };
  }

  title(title: string, revision: bigint): void {
    if (revision > this.snapshot.titleRevision) this.snapshot = { ...this.snapshot, title, titleRevision: revision };
  }

  reset(): void {
    this.snapshot = create(SnapshotSchema, { conversationId: this.id });
  }

  encode(): Uint8Array | undefined {
    this.snapshot = boundedSnapshot(this.snapshot);
    if (!this.snapshot.agents.length) return undefined;
    const bytes = toBinary(SnapshotSchema, this.snapshot);
    return bytes.byteLength <= CACHE_BYTES ? bytes : undefined;
  }
}
