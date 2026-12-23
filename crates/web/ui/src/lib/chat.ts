import { parsePanel, type PanelDoc } from "./side-panel";
import { create, createRegistry, type Registry } from "@bufbuild/protobuf";
import { anyIs, anyPack, anyUnpack, EmptySchema, type Any } from "@bufbuild/protobuf/wkt";
import {
  CommitSchema, MergeSchema, MessageSentSchema, MessageSent_Kind, PushSchema, ScheduleSchema, SkillLoadSchema, TestReportSchema, file_bruh_web_v1_effects,
  type Commit, type Merge, type MessageSent, type Push, type Schedule, type SkillLoad, type TestReport,
} from "@/gen/bruh/web/v1/effects_pb";

export type { Commit, Merge, MessageSent, Push, Schedule, SkillLoad, TestReport };
import {
  AgentState,
  Delta_Kind,
  Message_Origin,
  Message_Role,
  Notice_Level,
  OutputKind,
  SecretStateSchema,
  SessionSwitchState,
  TurnEnded_Reason,
  AgentSender_Kind,
  type AgentSender,
  type AgentStatus,
  type SessionSwitch,
  type AgentUpdate,
  type BrowserStatus,
  type Entry,
  type Reasoning,
  type Delivery,
  type Message,
  type SecretState,
  type Snapshot,
  type TaskInfo,
} from "@/gen/bruh/web/v1/web_pb";

export type Attachment = {
  id: string;
  name: string;
  size: number;
  media_type: string;
};
/** Who sent a message that came from another agent. */
export type Sender = {
  name: string;
  kind: "request" | "note" | "reply" | "handoff";
  /** The request's number, for requests. */
  number?: number;
  /** For a reply, the request it answers, when known. */
  answers?: string;
  /** The sending session's id, when it came from another session. */
  session?: string;
  /** From another session, an external client or a schedule: not an agent of this one. */
  remote?: boolean;
  /** A session request's id, as its sender knows it (only the sender can wait on it). */
  request?: string;
};
export type CodeExecution = {
  kind: "code_execution";
  language: string;
  source: string;
  value?: unknown;
  logs: string[];
  error?: string | null;
  /** `images`: how many of the result's images this call attached, after those of earlier calls. */
  calls: { name: string; arguments: string; result: string; is_error: boolean; computer?: string; elapsed_ms?: number; images?: number }[];
  /** Calls after the itemized prefix of `calls`: counted, not recorded. */
  omitted?: { calls: number; failed: number };
  /** What the execution did to files, one diff per file. */
  files?: FileDiff[];
  /** Schedule changes made after the ones in its effects: counted, not shown. */
  schedules_omitted?: number;
  /** Skill loads made after the ones in its effects: counted, not shown. */
  skills_omitted?: number;
  /** Messages sent after the ones in its effects: counted, not shown. */
  messages_omitted?: number;
  /** What the calls amounted to, one group per kind (RFC 0036). */
  activity?: ActivityGroup[];
};
/** One thing an exploring call did, as `bruh-shell` describes it, and which call. */
export type ExploreAction =
  | { kind: "read"; path: string; lines?: string; call?: number }
  | { kind: "list"; path?: string; pattern?: string; call?: number }
  | { kind: "search"; pattern: string; paths?: string[]; glob?: string; call?: number }
  | { kind: "count"; path: string; call?: number };
/**
 * A script's calls of one kind: `explore`, `edit`, `test`, `commit`, `push`,
 * `merge`, `message`, `spawn`, `skill`, `schedule`, `browser`, `command` or
 * `tool` (one group per `name`). `calls` index the presentation's `calls`.
 */
export type ActivityGroup = {
  kind: string;
  calls: number[];
  failed: number;
  name?: string;
  explore?: ExploreAction[];
  commands?: { command: string; exit?: number; call?: number }[];
  pages?: { url: string; title?: string }[];
};
const isActivity = (groups: unknown) => Array.isArray(groups) && groups.every((g) =>
  g && typeof g === "object" && typeof g.kind === "string" && Array.isArray(g.calls)
  && g.calls.every((c: unknown) => Number.isSafeInteger(c)) && Number.isSafeInteger(g.failed)
  && (g.explore == null || (Array.isArray(g.explore) && g.explore.every((a: { kind?: unknown }) => a && typeof a.kind === "string")))
  && (g.commands == null || (Array.isArray(g.commands) && g.commands.every((c: { command?: unknown }) => c && typeof c.command === "string")))
  && (g.pages == null || (Array.isArray(g.pages) && g.pages.every((p: { url?: unknown }) => p && typeof p.url === "string"))));
/** An agent a call started, as the call asked for it. */
export type AgentSpawn = {
  name: string;
  task?: string;
  provider?: string;
  model?: string;
  effort?: string;
  computer?: string;
  cwd?: string;
  /** Restricted to these of its creator's tools; all of them when absent. */
  tools?: string[];
  /** The start failed. */
  failed?: boolean;
  error?: string;
  /** The number of the request its task became, when one was queued. */
  request?: string;
};
const str = (v: unknown) => (typeof v === "string" && v ? v : undefined);
function spawnOf(args: unknown, failed: boolean, output: string): AgentSpawn | undefined {
  const a = args as Record<string, unknown> | null;
  if (!a || typeof a !== "object" || !str(a.name)) return undefined;
  const provider = a.provider as { type?: unknown; name?: unknown } | string | undefined;
  return {
    name: a.name as string,
    task: str(a.task),
    provider: typeof provider === "string" ? str(provider)
      : provider && str(provider.type) ? `${provider.type}/${str(provider.name) ?? "default"}` : undefined,
    model: str(a.model),
    effort: str(a.effort),
    computer: str(a.computer),
    cwd: str(a.cwd),
    tools: Array.isArray(a.tools) && a.tools.every((t) => typeof t === "string") ? (a.tools as string[]) : undefined,
    failed: failed || undefined,
    error: failed ? str(output.trim()) : undefined,
    request: failed ? undefined : /\bRequest #(\d+) queued\b/.exec(output)?.[1],
  };
}

/** Where a script's sent message, or an agent it started, is in the transcript. */
export const sentAnchor = (blockKey: number, index: number) => `sent-${blockKey}-${index}`;
export const spawnAnchor = (blockKey: number, index: number) => `spawn-${blockKey}-${index}`;

/**
 * For each reply in `blocks` that names a request, where that request's card
 * is: the latest one sent to that agent with that number before the reply (a
 * script's message, or an agent's start with its task), else the first after
 * it (a background script collected later). A reply whose request has no card
 * among `blocks` (an earlier page, a direct `agents` send) has none.
 */
export function requestTargets(blocks: readonly Block[]): Map<number, string> {
  const cards = new Map<string, string>();
  const targets = new Map<number, string>();
  // Replies with no card before them, by what they answer: a background
  // script's cards come with its collection, which can follow the reply.
  const waiting = new Map<string, number[]>();
  for (const block of blocks) {
    if (block.kind === "tool") {
      const found = (key: string, id: string) => {
        cards.set(key, id);
        for (const reply of waiting.get(key) ?? []) targets.set(reply, id);
        waiting.delete(key);
      };
      block.messages?.forEach((m, i) => {
        if (m.to.case === "agent" && m.request) found(`${m.to.value}#${m.request}`, sentAnchor(block.key, i));
      });
      agentSpawns(block).forEach((spawn, i) => {
        if (spawn.request) found(`${spawn.name}#${spawn.request}`, spawnAnchor(block.key, i));
      });
    } else if (block.sender?.kind === "reply" && block.sender.answers && !block.sender.remote) {
      const key = `${block.sender.name}#${block.sender.answers}`;
      const card = cards.get(key);
      if (card) targets.set(block.key, card);
      else waiting.set(key, [...(waiting.get(key) ?? []), block.key]);
    }
  }
  return targets;
}
const parse = (text?: string): unknown => { try { return JSON.parse(text ?? ""); } catch { return undefined; } };
/**
 * Agents a call started: an `agents` create call, or a script's
 * `agents.spawn` (or `agents` create) calls, read from their arguments.
 */
export function agentSpawns(block: Pick<Block, "name" | "args" | "isError" | "output" | "presentation">): AgentSpawn[] {
  if (block.name === "agents") {
    const args = parse(block.args) as { action?: unknown } | undefined;
    const spawn = args?.action === "create" && block.output !== undefined ? spawnOf(args, !!block.isError, block.output) : undefined;
    return spawn ? [spawn] : [];
  }
  return (block.presentation?.calls ?? []).flatMap((call) => {
    const args = parse(call.arguments) as { action?: unknown } | undefined;
    const spawn = call.name === "agents.spawn" || (call.name === "agents" && args?.action === "create")
      ? spawnOf(args, call.is_error, call.result) : undefined;
    return spawn ? [spawn] : [];
  });
}
const knownEffects = createRegistry(file_bruh_web_v1_effects);
/**
 * The messages `effects` hold, for a JSON transport: proto3 JSON names an
 * `Any`'s message by type, and protobuf-es refuses a whole response with a
 * name it cannot resolve. A kind this build does not know (a newer host's)
 * decodes as an empty `google.protobuf.Empty` instead, which `effectsOf`
 * skips like any other unknown kind.
 */
export const effectsRegistry: Registry = Object.assign({}, knownEffects, {
  getMessage: (typeName: string) => knownEffects.getMessage(typeName) ?? EmptySchema,
});
/** One effect for a result's `effects`, as a host sends it (the demo and tests). */
export function packEffect(message: Commit | Push | Merge | TestReport | Schedule | SkillLoad | MessageSent): Any {
  switch (message.$typeName) {
    case "bruh.web.v1.MessageSent": return anyPack(MessageSentSchema, message);
    case "bruh.web.v1.SkillLoad": return anyPack(SkillLoadSchema, message);
    case "bruh.web.v1.Schedule": return anyPack(ScheduleSchema, message);
    case "bruh.web.v1.Commit": return anyPack(CommitSchema, message);
    case "bruh.web.v1.Push": return anyPack(PushSchema, message);
    case "bruh.web.v1.Merge": return anyPack(MergeSchema, message);
    case "bruh.web.v1.TestReport": return anyPack(TestReportSchema, message);
  }
}
/** What a call did beyond its text, by kind (a script's nested calls' too). */
export type Effects = {
  /** Commits it made. */
  commits?: Commit[];
  /** Pushes it sent. */
  pushes?: Push[];
  /** Merges it made, fast-forwarded or stopped in. */
  merges?: Merge[];
  /** Test runs it reported. */
  tests?: TestReport[];
  /** Project schedules it created, changed or deleted. */
  schedules?: Schedule[];
  /** Skills it loaded into the conversation. */
  skills?: SkillLoad[];
  /** Messages it sent to other agents or sessions. */
  messages?: MessageSent[];
  /** Schedule changes after the listed ones: counted, not shown. */
  schedulesOmitted?: number;
  /** Skill loads after the listed ones: counted, not shown. */
  skillsOmitted?: number;
  /** Messages sent after the listed ones: counted, not shown. */
  messagesOmitted?: number;
};
/**
 * What a call did beyond its text, from its result's `effects`: each a
 * message of effects.proto in a `google.protobuf.Any`. A kind this client
 * does not know, or one that does not decode, is skipped.
 */
export function effectsOf(effects: readonly Any[]): Effects {
  const out: Effects = {};
  for (const any of effects) {
    try {
      if (anyIs(any, CommitSchema)) (out.commits ??= []).push(anyUnpack(any, CommitSchema)!);
      else if (anyIs(any, PushSchema)) (out.pushes ??= []).push(anyUnpack(any, PushSchema)!);
      else if (anyIs(any, MergeSchema)) (out.merges ??= []).push(anyUnpack(any, MergeSchema)!);
      else if (anyIs(any, ScheduleSchema)) (out.schedules ??= []).push(anyUnpack(any, ScheduleSchema)!);
      else if (anyIs(any, SkillLoadSchema)) (out.skills ??= []).push(anyUnpack(any, SkillLoadSchema)!);
      else if (anyIs(any, MessageSentSchema)) {
        // As the host reads them: one without a receiver or a known kind is no message.
        const message = anyUnpack(any, MessageSentSchema)!;
        if (message.to.case && (message.kind === MessageSent_Kind.REQUEST || message.kind === MessageSent_Kind.NOTE))
          (out.messages ??= []).push(message);
      }
      else if (anyIs(any, TestReportSchema)) (out.tests ??= []).push(anyUnpack(any, TestReportSchema)!);
    } catch { /* One that does not decode is not shown. */ }
  }
  return out;
}
/**
 * Where each commit of the conversation went: hash → `remote/branch`, from every
 * push in it, whichever call showed the commit. The transcript is append-only;
 * a card learns it was pushed from this, not from a change to its own call.
 */
export function pushedCommits(blocks: Block[]): Map<string, string> {
  const pushed = new Map<string, string>();
  for (const block of blocks)
    for (const push of block.pushes ?? [])
      for (const hash of push.commits)
        if (!pushed.has(hash)) pushed.set(hash, `${push.remote}/${push.branch}`);
  return pushed;
}
/**
 * One line per commit of `block`: where it was pushed, or empty. A string, so a
 * memoized block re-renders only when its own commits' state changes. A
 * summary line's abbreviated hash matches the full one it starts.
 */
export function pushedLines(block: Block, pushed: Map<string, string>): string | undefined {
  if (!block.commits?.length || !pushed.size) return undefined;
  const lines = block.commits.map((commit) => {
    const exact = pushed.get(commit.hash);
    if (exact || commit.hash.length >= 40) return exact ?? "";
    for (const [hash, where] of pushed) if (hash.startsWith(commit.hash)) return where;
    return "";
  });
  return lines.some(Boolean) ? lines.join("\n") : undefined;
}
export type FileDiff = {
  path?: string;
  added: number;
  removed: number;
  lines: { kind: "context" | "added" | "removed" | "hunk" | "summary" | string; text: string; line?: number }[];
};
/** A diff as unified text: `+`, `-` and ` ` prefixes, hunk headers as they are. */
export function unifiedDiff(diff: FileDiff): string {
  return diff.lines.map(line => line.kind === "added" ? `+${line.text}` : line.kind === "removed" ? `-${line.text}` : line.kind === "context" ? ` ${line.text}` : line.text).join("\n");
}
function isFileDiff(value: unknown): value is FileDiff {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const d = value as FileDiff;
  return (
    (d.path == null || typeof d.path === "string") &&
    Number.isInteger(d.added) &&
    d.added >= 0 &&
    Number.isInteger(d.removed) &&
    d.removed >= 0 &&
    Array.isArray(d.lines) &&
    d.lines.every(
      (line) =>
        line &&
        typeof line === "object" &&
        typeof line.kind === "string" &&
        typeof line.text === "string" &&
        (line.line == null || Number.isInteger(line.line)),
    )
  );
}
export function parsePresentation(text?: string): CodeExecution | undefined {
  try {
    const p = JSON.parse(text ?? "");
    if (p?.kind === "code_execution" && typeof p.language === "string" && typeof p.source === "string" && Array.isArray(p.logs) && p.logs.every((log: unknown) => typeof log === "string") && (p.error == null || typeof p.error === "string") && Array.isArray(p.calls) && p.calls.every((c: CodeExecution["calls"][number]) => c && typeof c.name === "string" && typeof c.arguments === "string" && typeof c.result === "string" && typeof c.is_error === "boolean" && (c.computer == null || typeof c.computer === "string") && (c.elapsed_ms == null || Number.isFinite(c.elapsed_ms)) && (c.images == null || (Number.isSafeInteger(c.images) && c.images >= 0))) && (p.omitted == null || (Number.isInteger(p.omitted.calls) && Number.isInteger(p.omitted.failed))) && (p.files == null || (Array.isArray(p.files) && p.files.every(isFileDiff))) && [p.schedules_omitted, p.skills_omitted, p.messages_omitted].every((n) => n == null || (Number.isSafeInteger(n) && n >= 0)) && (p.activity == null || isActivity(p.activity))) return p;
  } catch { /* Unknown presentation retains the ordinary tool output. */ }
  return undefined;
}
export function parseDiffPresentation(text?: string): FileDiff | undefined {
  try {
    const p = JSON.parse(text ?? "");
    if (p?.kind === "diff" && isFileDiff(p)) {
      return { path: p.path, added: p.added, removed: p.removed, lines: p.lines };
    }
  } catch { /* Unknown presentation retains the ordinary tool output. */ }
  return undefined;
}
export type ResultMetadata = { computer?: string; notes?: string[]; read?: { path: string; file_bytes: number; total_lines: number; start_line: number; start_byte: number; end_byte: number; selected_end_byte: number; truncated: boolean } };
export function parseResultMetadata(text?: string): ResultMetadata | undefined {
  try {
    const value: unknown = JSON.parse(text ?? "");
    if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
    const metadata = value as ResultMetadata;
    if (metadata.computer != null && typeof metadata.computer !== "string") return undefined;
    if (metadata.notes != null && (!Array.isArray(metadata.notes) || !metadata.notes.every(note => typeof note === "string"))) return undefined;
    if (metadata.read != null && (typeof metadata.read !== "object" || typeof metadata.read.path !== "string" || typeof metadata.read.truncated !== "boolean" || ![metadata.read.file_bytes, metadata.read.total_lines, metadata.read.start_line, metadata.read.start_byte, metadata.read.end_byte, metadata.read.selected_end_byte].every(n => Number.isSafeInteger(n) && n >= 0))) return undefined;
    return metadata;
  } catch { return undefined; }
}
/** Steps the human took in an agent's browser, handed over with a message. */
export type BrowserActivity = { agent: string; steps: string[]; total: number };
export type ToolImage = { mediaType: string; data: string };
export function toolImageUrl(image: ToolImage): string | undefined {
  if (!["image/png", "image/jpeg", "image/webp", "image/gif"].includes(image.mediaType) || !image.data.length || image.data.length % 4 !== 0 || !/^[A-Za-z0-9+/]*={0,2}$/.test(image.data)) return undefined;
  return `data:${image.mediaType};base64,${image.data}`;
}
export type Block = {
  key: number;
  kind: "user" | "assistant" | "reasoning" | "tool";
  text: string;
  streaming?: boolean;
  attachments?: Attachment[];
  images?: ToolImage[];
  /** Where a user message came from; absent for the human. */
  origin?: "agent" | "runtime" | "compaction";
  sender?: Sender;
  /** The `<user-geoloc>` payload stripped from this human message, if any. */
  geoloc?: string;
  browserActivity?: BrowserActivity;
  toolId?: string;
  name?: string;
  args?: string;
  output?: string;
  outputKind?: OutputKind;
  metadata?: ResultMetadata;
  isError?: boolean;
  elapsed?: number;
  /**
   * Reasoning: from the output before it (the request's start for a step's
   * first) to its last streamed text, when measured.
   */
  thinkingMs?: number;
  /** Display-only output of a provider attempt that failed and was retried. */
  failedAttempt?: boolean;
  /** Monotonic browser time when this pending call was first observed. */
  startedAt?: number;
  presentation?: CodeExecution;
  /** Single-file diff presentation from direct `edit` / `write` tools. */
  diff?: FileDiff;
} & Effects;
export type Info = {
  default_model?: string;
  models: string[];
  context_window: number | null;
  efforts: string[];
};
export type Chat = {
  id: string;
  title: string;
  model: string;
  activity: number;
  revision: bigint;
  /** The directory it works in: its project. */
  cwd: string;
};
export type AgentView = {
  name: string;
  status: AgentStatus;
  blocks: Block[];
  /**
   * Where `blocks` begins in the agent's whole transcript; above zero, earlier
   * entries can be asked for with `epoch`.
   */
  start: bigint;
  epoch: bigint;
  /** The latest message the human typed to it, in `blocks` or not. */
  lastPrompt?: Message;
  delivery?: Delivery;
  notice: string | null;
  retryNotice: string | null;
  error: string | null;
  /**
   * The block each settled reasoning entry without a time became, by the
   * entry's transcript index (`Reasoning.index`): what a step's usage names
   * when it brings their times.
   */
  unthought?: ReadonlyMap<bigint, number>;
};
export type ChatState = {
  /** The conversation being watched. */
  id: string | null;
  title: string;
  titleRevision: bigint;
  /** A snapshot of `id` has arrived and the stream is live. */
  ready: boolean;
  /**
   * A live snapshot of `id` has arrived since it was selected: its history is
   * known, even while the stream reconnects.
   */
  loaded: boolean;
  /** Tree order: the root first, each agent followed by those it created. */
  agents: AgentView[];
  /** The agents' browsers, the root first: the latest list, never cached. */
  browsers: BrowserStatus[];
  /** Vault statuses, pending approval/unlock requests, and active leases. */
  secrets: SecretState;
  /** The root's background tasks: the latest list, never cached. */
  tasks: Tasks;
  /** What the agents published to the session panel; null before a live snapshot says. */
  panel: PanelDoc | null;
  nextKey: number;
  /**
   * Keys for earlier blocks count down from here, so a block shown later
   * but older never looks newer than one already there.
   */
  earlierKey: number;
  /** Active session-switch progress (`PREPARING` / `CLOSING`), anchored locally. */
  sessionSwitch: {
    switch: SessionSwitch;
    anchoredAt: number;
    closingStarted: number | null;
  } | null;
  /** A command's failure. */
  error: string | null;
};
/**
 * The root's background tasks as last sent, oldest first; how many older ones
 * it left out; and when it arrived (`Date.now()`), which an open task's
 * `elapsedMs` is as of.
 */
export type Tasks = { list: TaskInfo[]; omitted: bigint; at: number };
export type Event =
  | { type: "opening"; id: string | null }
  | { type: "snapshot"; snapshot: Snapshot }
  | { type: "cached"; snapshot: Snapshot }
  /** Entries from before an agent's window, ending where it starts. */
  | {
      type: "earlier";
      agent: string;
      epoch: bigint;
      before: bigint;
      start: bigint;
      entries: Entry[];
    }
  | { type: "update"; update: AgentUpdate }
  | { type: "removed"; names: string[] }
  | { type: "title"; conversationId: string; title: string; revision: bigint }
  | { type: "browsers"; conversationId: string; browsers: BrowserStatus[] }
  | { type: "secrets"; conversationId: string; secrets: SecretState }
  | { type: "tasks"; conversationId: string; tasks: Tasks }
  | { type: "panel"; conversationId: string; panel: PanelDoc }
  | { type: "session_switch"; conversationId: string; sessionSwitch: SessionSwitch | null; now: number }
  | { type: "sent"; agent: string }
  | { type: "disconnected" }
  | { type: "error"; message: string }
  | { type: "clear_error" };

export const initialState: ChatState = {
  id: null,
  title: "",
  titleRevision: 0n,
  ready: false,
  loaded: false,
  agents: [],
  browsers: [],
  secrets: create(SecretStateSchema, {}),
  tasks: { list: [], omitted: 0n, at: 0 },
  panel: null,
  nextKey: 0,
  earlierKey: -1,
  sessionSwitch: null,
  error: null,
};

const settle = (blocks: Block[]) =>
  blocks.some((b) => b.streaming)
    ? blocks.map((b) => (b.streaming ? { ...b, streaming: false } : b))
    : blocks;

const ORIGINS: Partial<Record<Message_Origin, Block["origin"]>> = {
  [Message_Origin.AGENT]: "agent",
  [Message_Origin.RUNTIME]: "runtime",
  [Message_Origin.COMPACTION]: "compaction",
};

/**
 * A request, note, or reply header from another agent or session, then the
 * body: what a host without `Message.sender` sent (crates/web/src/sender.rs
 * reads the same headers).
 */
export function parseAgentMessage(
  text: string,
): { sender: Sender; body: string } | null {
  // The header line, then one space or line break: the body keeps the rest.
  const reply = /^\[reply from ([^\s\]]+)(?: to #(\d+)(?:, #\d+)*)?\](?: |\n)?/.exec(text);
  if (reply) {
    return {
      sender: { name: reply[1], kind: "reply", number: undefined, ...(reply[2] ? { answers: reply[2] } : {}) },
      body: text.slice(reply[0].length),
    };
  }
  const match = /^\[(request #(\d+)|session (request|note) #([^\s\]]+)|session handoff|note) from ([^\]\n]+)\](?: |\n)?/.exec(text);
  if (!match) return null;
  let name = match[5].trim();
  const remote = !!match[3] || match[1] === "session handoff";
  // `… (s0123456789ab)`: the sending session's id.
  const fromSession = /^(.*) \((s[0-9a-f]{12})\)$/.exec(name);
  const session = fromSession && remote ? fromSession[2] : undefined;
  if (session) name = fromSession![1];
  // Another session's agent comes as `agent@owner`; without a session id,
  // the owner is what names the source.
  if (match[3] && session) name = name.split("@")[0];
  const kind: Sender["kind"] = match[2] || match[3] === "request"
    ? "request"
    : match[1] === "session handoff"
      ? "handoff"
      : "note";
  return {
    sender: {
      name,
      kind,
      number: match[2] ? Number(match[2]) : undefined,
      ...(match[3] === "request" ? { request: match[4] } : {}),
      ...(session ? { session } : {}),
      ...(remote ? { remote } : {}),
    },
    body: text.slice(match[0].length),
  };
}

/** Who sent a message, as the host typed it (`Message.sender`). */
function senderOf(s: AgentSender): Sender {
  const kind = s.kind === AgentSender_Kind.REQUEST ? "request" : s.kind === AgentSender_Kind.REPLY ? "reply" : s.kind === AgentSender_Kind.HANDOFF ? "handoff" : "note";
  // A remote request's id is its sender's receipt, kept as written.
  const number = kind === "request" && !s.remote && /^\d+$/.test(s.request) ? Number(s.request) : undefined;
  return {
    name: s.name, kind, number,
    ...(kind === "reply" && s.request ? { answers: s.request } : {}),
    ...(s.session ? { session: s.session } : {}),
    ...(s.remote ? { remote: true } : {}),
    ...(kind === "request" && number === undefined && s.request ? { request: s.request } : {}),
  };
}

type Blocks = { blocks: Block[]; nextKey: number };

function applyDelta(
  { blocks, nextKey }: Blocks,
  kind: "assistant" | "reasoning",
  text: string,
): Blocks {
  if (!text) return { blocks, nextKey };
  const last = blocks.at(-1);
  if (last?.streaming && last.kind === kind)
    return {
      nextKey,
      blocks: [...blocks.slice(0, -1), { ...last, text: last.text + text }],
    };
  return {
    nextKey: nextKey + 1,
    blocks: [...blocks, { key: nextKey, kind, text, streaming: true }],
  };
}

function applyEntry({ blocks, nextKey }: Blocks, entry: Entry): Blocks {
  const e = entry.kind;
  if (e.case === "toolCall" || e.case === "toolResult") {
    const id = e.value.id;
    const index = blocks.findIndex((b) => b.kind === "tool" && b.toolId === id);
    const old: Block =
      index >= 0
        ? blocks[index]
        : { key: nextKey, kind: "tool", text: "", toolId: id };
    const presentation = e.case === "toolResult" ? parsePresentation(e.value.presentationJson) : undefined;
    const block: Block =
      e.case === "toolCall"
        ? { ...old, name: e.value.name, args: e.value.args, startedAt: old.output === undefined ? old.startedAt ?? performance.now() : undefined }
        : {
            ...old,
            startedAt: undefined,
            output: e.value.output,
            outputKind: e.value.outputKind,
            metadata: parseResultMetadata(e.value.metadataJson),
            presentation: presentation ?? old.presentation,
            diff: parseDiffPresentation(e.value.presentationJson) ?? old.diff,
            // A result without effects keeps the ones an earlier copy had.
            ...(e.value.effects.length ? {
              commits: undefined, pushes: undefined, merges: undefined, tests: undefined, schedules: undefined, skills: undefined, messages: undefined,
              ...effectsOf(e.value.effects),
              schedulesOmitted: presentation?.schedules_omitted || undefined,
              skillsOmitted: presentation?.skills_omitted || undefined,
              messagesOmitted: presentation?.messages_omitted || undefined,
            } : {}),
            images: e.value.images.length ? e.value.images.map(image => ({ mediaType: image.mediaType, data: image.data })) : old.images,
            isError: e.value.isError,
            elapsed:
              e.value.elapsedMs === undefined
                ? old.elapsed
                : Number(e.value.elapsedMs),
          };
    if (index >= 0)
      return { nextKey, blocks: blocks.map((b, i) => (i === index ? block : b)) };
    return { nextKey: nextKey + 1, blocks: [...blocks, block] };
  }
  if (e.case === undefined) return { blocks, nextKey };
  const kind: Block["kind"] =
    e.case === "reasoning"
      ? "reasoning"
      : e.value.role === Message_Role.USER
        ? "user"
        : "assistant";
  let text = e.value.text;
  const extra: Partial<Block> = {};
  if (e.case === "reasoning" && e.value.thinkingMs !== undefined)
    extra.thinkingMs = Number(e.value.thinkingMs);
  if (entry.failedAttempt) extra.failedAttempt = true;
  if (e.case === "message") {
    if (e.value.attachments.length)
      extra.attachments = e.value.attachments.map((a) => ({
        id: a.id,
        name: a.name,
        size: Number(a.size),
        media_type: a.mediaType,
      }));
    const activity = e.value.browserActivity;
    if (kind === "user" && activity && (activity.steps.length || activity.total))
      extra.browserActivity = {
        agent: activity.agent,
        steps: activity.steps,
        total: Math.max(activity.total, activity.steps.length),
      };
    const origin = kind === "user" ? ORIGINS[e.value.origin] : undefined;
    if (origin) extra.origin = origin;
    if (origin === "agent") {
      // The host's reading of the header wins; the text keeps the header
      // (for older readers), which is left out here.
      const typed = e.value.sender;
      if (typed && typed.kind !== AgentSender_Kind.UNSPECIFIED) {
        extra.sender = senderOf(typed);
        if (typed.header && text.startsWith(typed.header)) text = text.slice(typed.header.length);
      } else {
        const parsed = parseAgentMessage(text);
        if (parsed) {
          extra.sender = parsed.sender;
          text = parsed.body;
        }
      }
    } else if (kind === "user" && !origin) {
      const stripped = stripUserGeoloc(text);
      text = stripped.text;
      if (stripped.geoloc) extra.geoloc = stripped.geoloc;
    }
  }
  const draft =
    kind === "user" ? -1 : blocks.findLastIndex((b) => b.kind === kind && b.streaming);
  if (draft >= 0)
    return {
      nextKey,
      blocks: blocks.map((b, i) =>
        i === draft ? { ...b, ...extra, text, streaming: false } : b,
      ),
    };
  if (!text && !extra.attachments?.length && !extra.browserActivity) return { blocks, nextKey };
  return {
    nextKey: nextKey + 1,
    blocks: [...blocks, { key: nextKey, kind, text, ...extra }],
  };
}

/**
 * A main step's usage names each of its reasoning entries by transcript index,
 * with its time when it has one; `unthought` says which block each became.
 * Only the named blocks are stamped, and they wait no longer.
 */
export function stampThinking(
  blocks: Block[],
  unthought: ReadonlyMap<bigint, number> | undefined,
  times: { entry: bigint; ms?: bigint }[],
): { blocks: Block[]; unthought: ReadonlyMap<bigint, number> | undefined } {
  if (!unthought?.size || !times.length) return { blocks, unthought };
  const at = new Map<number, number>();
  const waiting = new Map(unthought);
  for (const time of times) {
    const key = waiting.get(time.entry);
    waiting.delete(time.entry);
    if (key !== undefined && time.ms !== undefined) at.set(key, Number(time.ms));
  }
  return {
    blocks: at.size ? blocks.map((b) => (at.has(b.key) ? { ...b, thinkingMs: at.get(b.key) } : b)) : blocks,
    unthought: waiting,
  };
}

function updateAgent(
  state: ChatState,
  name: string,
  change: (agent: AgentView) => AgentView,
): ChatState {
  const index = state.agents.findIndex((a) => a.name === name);
  if (index < 0) return state;
  return {
    ...state,
    agents: state.agents.map((a, i) => (i === index ? change(a) : a)),
  };
}

/** Where a new agent goes in tree order: after its parent's last descendant. */
function insertAgent(agents: AgentView[], agent: AgentView): AgentView[] {
  const parent = agents.findIndex((a) => a.name === agent.status.parent);
  if (parent < 0) return [...agents, agent];
  let end = parent + 1;
  while (end < agents.length && agents[end].status.depth > agents[parent].status.depth)
    end++;
  return [...agents.slice(0, end), agent, ...agents.slice(end)];
}

function applyUpdate(state: ChatState, update: AgentUpdate): ChatState {
  const c = update.change;
  const name =
    update.agent || (c.case === "status" ? c.value.name : update.agent);
  switch (c.case) {
    case "status": {
      if (!state.agents.some((a) => a.name === name))
        return {
          ...state,
          agents: insertAgent(state.agents, {
            name,
            status: c.value,
            blocks: [],
            // New since the snapshot: all of it arrives here.
            start: 0n,
            epoch: 0n,
            notice: null,
            retryNotice: null,
            error: null,
          }),
        };
      const usage = c.value.lastStepUsage;
      if (!usage || usage.auxiliary) return updateAgent(state, name, (a) => ({ ...a, status: c.value }));
      return updateAgent(state, name, (a) => ({
        ...a,
        status: c.value,
        ...stampThinking(a.blocks, a.unthought, usage.reasoningTimes),
      }));
    }
    case "delivery":
      return updateAgent(state, name, (a) =>
        a.delivery?.owner === c.value.owner && a.delivery.revision >= c.value.revision
          ? a
          : { ...a, delivery: c.value },
      );
    case "delta":
    case "entry": {
      const agent = state.agents.find((a) => a.name === name);
      if (!agent) return state;
      const next =
        c.case === "delta"
          ? applyDelta(
              { blocks: agent.blocks, nextKey: state.nextKey },
              c.value.kind === Delta_Kind.REASONING ? "reasoning" : "assistant",
              c.value.text,
            )
          : applyEntry({ blocks: agent.blocks, nextKey: state.nextKey }, c.value);
      // The block a reasoning entry settles, for its step's usage to name.
      let unthought = agent.unthought;
      const e = c.case === "entry" ? c.value : undefined;
      if (e && awaitsTime(e)) {
        const draft = agent.blocks.findLast((b) => b.kind === "reasoning" && b.streaming);
        const key = draft ? draft.key : next.nextKey > state.nextKey ? state.nextKey : undefined;
        if (key !== undefined) unthought = new Map(unthought).set(e.kind.value.index, key);
      }
      return {
        ...updateAgent(state, name, (a) => ({
          ...a,
          blocks: next.blocks,
          retryNotice: null,
          unthought,
        })),
        nextKey: next.nextKey,
      };
    }
    case "notice": {
      const { level, text } = c.value;
      // Retry retires all ephemeral segments before sealed display-only
      // partials arrive; no later item may reconcile against a failed draft.
      return updateAgent(state, name, (a) =>
        level === Notice_Level.RETRY
          ? { ...a, blocks: a.blocks.filter((b) => !b.streaming), retryNotice: text }
          : level === Notice_Level.ERROR
            ? { ...a, error: text, retryNotice: null }
            : { ...a, notice: text, retryNotice: null },
      );
    }
    case "turnEnded": {
      const { reason, error } = c.value;
      return updateAgent(state, name, (a) => ({
        ...a,
        blocks:
          reason === TurnEnded_Reason.COMPLETE
            ? a.blocks.filter((b) => !b.streaming)
            : settle(a.blocks),
        retryNotice: null,
        // A stop says nothing: the human pressed it, and its output settles.
        error:
          reason === TurnEnded_Reason.FAILED
            ? error || "The response failed."
            : a.error,
      }));
    }
    default:
      return state;
  }
}

/** Blocks for entries that come before everything shown. */
export function blocksOf(entries: Entry[], firstKey: number): Blocks & { unthought: Map<bigint, number> } {
  let acc: Blocks = { blocks: [], nextKey: 0 };
  // Keys count up from zero here, so a block's provisional key is its place.
  const waiting = new Map<bigint, number>();
  for (const entry of entries) {
    const before = acc.nextKey;
    acc = applyEntry(acc, entry);
    if (acc.nextKey > before && awaitsTime(entry)) waiting.set(entry.kind.value.index, before);
  }
  // Keyed from `firstKey` down, oldest lowest.
  const count = acc.blocks.length;
  const key = (i: number) => firstKey - (count - 1 - i);
  return {
    blocks: acc.blocks.map((b, i) => ({ ...b, key: key(i) })),
    nextKey: firstKey - count,
    unthought: new Map([...waiting].map(([index, i]) => [index, key(i)])),
  };
}

/** A reasoning entry its step's usage may still bring a time for. */
function awaitsTime(entry: Entry): entry is Entry & { kind: { case: "reasoning"; value: Reasoning } } {
  return entry.kind.case === "reasoning" && !entry.failedAttempt && entry.kind.value.thinkingMs === undefined;
}

function withEarlier(
  state: ChatState,
  event: Extract<Event, { type: "earlier" }>,
): ChatState {
  const agent = state.agents.find((a) => a.name === event.agent);
  // A reply for a window that has moved since it was asked for.
  if (!agent || agent.epoch !== event.epoch || agent.start !== event.before)
    return state;
  const earlier = blocksOf(event.entries, state.earlierKey);
  return {
    ...updateAgent(state, event.agent, (a) => ({
      ...a,
      blocks: [...earlier.blocks, ...a.blocks],
      start: event.start,
      // A page loaded mid-step holds some of the reasoning its usage will name.
      unthought: earlier.unthought.size ? new Map([...earlier.unthought, ...(a.unthought ?? [])]) : a.unthought,
    })),
    earlierKey: earlier.nextKey,
  };
}

/**
 * The latest message the human typed to `agent`, to send again: a block when
 * it is shown, otherwise the one the snapshot carried beside its window.
 */
export function lastPromptOf(agent: AgentView | undefined): Block | undefined {
  const shown = agent?.blocks.findLast((b) => b.kind === "user" && !b.origin);
  if (shown || !agent?.lastPrompt) return shown;
  const stripped = stripUserGeoloc(agent.lastPrompt.text);
  return {
    key: -1,
    kind: "user",
    text: stripped.text,
    ...(stripped.geoloc ? { geoloc: stripped.geoloc } : {}),
    attachments: agent.lastPrompt.attachments.map((a) => ({
      id: a.id,
      name: a.name,
      size: Number(a.size),
      media_type: a.mediaType,
    })),
  };
}

const USER_GEOLOC_RE = /(?:^|\n\n)<user-geoloc>([^\n<]*?)<\/user-geoloc>$/;

export function stripUserGeoloc(text: string): { text: string; geoloc?: string } {
  const match = USER_GEOLOC_RE.exec(text);
  if (!match) return { text };
  return {
    text: text.slice(0, match.index),
    geoloc: match[1],
  };
}

/** Round coordinates to ~100m (3 decimals) so GPS jitter does not trigger resends. */
export function formatUserGeoloc(
  coords: { latitude: number; longitude: number },
  timeZone?: string,
): string | null {
  if (
    !Number.isFinite(coords.latitude) ||
    !Number.isFinite(coords.longitude) ||
    Math.abs(coords.latitude) > 90 ||
    Math.abs(coords.longitude) > 180
  )
    return null;
  const lat = Math.round(coords.latitude * 1000) / 1000;
  const lon = Math.round(coords.longitude * 1000) / 1000;
  const tz =
    timeZone ??
    (() => {
      try {
        return Intl.DateTimeFormat().resolvedOptions().timeZone;
      } catch {
        return undefined;
      }
    })();
  return JSON.stringify(tz ? { lat, lon, tz } : { lat, lon });
}

export function appendUserGeoloc(
  text: string,
  geoloc: string | null | undefined,
  lastGeoloc?: string | null,
): { text: string; geoloc?: string } {
  if (!geoloc || geoloc === lastGeoloc) return { text };
  // Single-line colon commands are handled by plugin command dispatch on the server.
  if (text.startsWith(":") && !text.includes("\n") && !text.includes("\r"))
    return { text };
  const tagged = text
    ? `${text}\n\n<user-geoloc>${geoloc}</user-geoloc>`
    : `<user-geoloc>${geoloc}</user-geoloc>`;
  if (new TextEncoder().encode(tagged).length > 128 * 1024) return { text };
  return { text: tagged, geoloc };
}

/** The latest `<user-geoloc>` payload visible in `agent`'s transcript or lastPrompt. */
export function lastGeolocOf(agent: AgentView | undefined): string | undefined {
  const fromBlocks = agent?.blocks.findLast(
    (b) => b.kind === "user" && !b.origin && b.geoloc,
  )?.geoloc;
  if (fromBlocks) return fromBlocks;
  if (agent?.lastPrompt) return stripUserGeoloc(agent.lastPrompt.text).geoloc;
  return undefined;
}

function fromSnapshot(state: ChatState, snapshot: Snapshot): ChatState {
  let nextKey = state.nextKey;
  const agents = snapshot.agents.flatMap((agent): AgentView[] => {
    if (!agent.status) return [];
    let acc: Blocks = { blocks: [], nextKey };
    // Reasoning without a time may still get one from its step's usage.
    const unthought = new Map<bigint, number>();
    for (const entry of agent.transcript) {
      const before = acc.nextKey;
      acc = applyEntry(acc, entry);
      if (acc.nextKey > before && awaitsTime(entry)) unthought.set(entry.kind.value.index, before);
    }
    acc = applyDelta(acc, "reasoning", agent.streamingReasoning);
    acc = applyDelta(acc, "assistant", agent.streamingText);
    nextKey = acc.nextKey;
    const previous = state.agents.find(a => a.name === agent.status!.name && a.epoch === agent.transcriptEpoch);
    const starts = new Map(previous?.blocks.filter(b => b.startedAt !== undefined).map(b => [b.toolId, b.startedAt]));
    return [
      {
        name: agent.status.name,
        status: agent.status,
        blocks: acc.blocks.map(b => b.startedAt !== undefined && starts.has(b.toolId) ? { ...b, startedAt: starts.get(b.toolId) } : b),
        start: agent.transcriptStart,
        epoch: agent.transcriptEpoch,
        unthought,
        lastPrompt: agent.lastPrompt,
        delivery: agent.delivery,
        notice: null,
        retryNotice: null,
        error: null,
      },
    ];
  });
  return {
    ...state,
    id: snapshot.conversationId,
    title: (snapshot.titleRevision ?? 0n) >= state.titleRevision ? snapshot.title : state.title,
    titleRevision: (snapshot.titleRevision ?? 0n) >= state.titleRevision ? (snapshot.titleRevision ?? 0n) : state.titleRevision,
    ready: true,
    agents,
    nextKey,
  };
}

export function reduce(state: ChatState, event: Event): ChatState {
  switch (event.type) {
    case "opening":
      return event.id === state.id
        ? { ...state, ready: false }
        : { ...initialState, id: event.id, nextKey: state.nextKey };
    case "snapshot":
    case "cached":
      if (state.id && event.snapshot.conversationId !== state.id) return state;
      if (event.type === "cached" && state.ready) return state;
      return {
        ...fromSnapshot(state, event.snapshot),
        ready: event.type === "snapshot",
        loaded: state.loaded || event.type === "snapshot",
        // A cache keeps no browsers or secrets: they are only ever as of now.
        browsers: event.type === "snapshot" ? (event.snapshot.browsers?.browsers ?? []) : state.browsers,
        secrets: event.type === "snapshot" ? (event.snapshot.secrets ?? create(SecretStateSchema, {})) : state.secrets,
        panel: event.type === "snapshot" ? (event.snapshot.panel ? parsePanel(event.snapshot.panel.sectionsJson) : null) : state.panel,
      };
    case "earlier":
      return withEarlier(state, event);
    case "update":
      return applyUpdate(state, event.update);
    case "removed":
      return {
        ...state,
        agents: state.agents.filter((a) => !event.names.includes(a.name)),
      };
    case "title":
      return event.conversationId !== state.id || event.revision <= state.titleRevision ? state : { ...state, title: event.title, titleRevision: event.revision };
    case "browsers":
      return event.conversationId !== state.id ? state : { ...state, browsers: event.browsers };
    case "secrets":
      return event.conversationId !== state.id ? state : { ...state, secrets: event.secrets };
    case "tasks":
      return event.conversationId !== state.id ? state : { ...state, tasks: event.tasks };
    case "panel":
      return event.conversationId !== state.id ? state : { ...state, panel: event.panel };
    case "session_switch": {
      if (state.id !== event.conversationId) return state;
      const sw = event.sessionSwitch;
      if (
        !sw ||
        sw.state === SessionSwitchState.FAILED ||
        sw.state === SessionSwitchState.SWITCHED ||
        sw.state === SessionSwitchState.UNSPECIFIED
      ) {
        return { ...state, sessionSwitch: null };
      }
      const isClosing = sw.state === SessionSwitchState.CLOSING;
      const closingStarted = isClosing
        ? (state.sessionSwitch?.closingStarted ?? event.now)
        : null;
      return {
        ...state,
        sessionSwitch: {
          switch: sw,
          anchoredAt: event.now,
          closingStarted,
        },
      };
    }
    case "sent":
      return {
        ...updateAgent(state, event.agent, (a) => ({
          ...a,
          notice: null,
          error: null,
        })),
        error: null,
      };
    case "disconnected":
      return {
        ...state,
        ready: false,
        agents: state.agents.map((a) => ({
          ...a,
          blocks: settle(a.blocks),
          retryNotice: null,
        })),
      };
    case "error":
      return { ...state, error: event.message };
    case "clear_error":
      return {
        ...state,
        error: null,
        agents: state.agents.map((a) =>
          a.error || a.notice || a.retryNotice
            ? { ...a, error: null, notice: null, retryNotice: null }
            : a,
        ),
      };
  }
}
export function reduceBatch(state: ChatState, events: Event[]) {
  return events.reduce(reduce, state);
}

export const isBusy = (agent: AgentView | undefined) =>
  agent?.status.state === AgentState.RUNNING;

/** The agent being viewed: the named one, or the root. */
export function viewedAgent(state: ChatState, name: string | null) {
  return state.agents.find((a) => a.name === name) ?? state.agents[0];
}

/** The last measured prompt, or null before the first model response. */
export function contextLevel(status: AgentStatus | undefined): number | null {
  if (status?.contextTokens === undefined) return null;
  return Number(status.contextTokens);
}
