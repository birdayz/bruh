// The only private-transcript compatibility boundary. cc-session-io is pinned:
// this is NOT an official Agent SDK history import API. Never repair the caller's
// transcript, invent a missing tool result, or read a native credential store.
import { mkdir, chmod, readdir, readFile, appendFile, writeFile, rename, rm } from 'node:fs/promises';
import { join } from 'node:path';
import { homedir } from 'node:os';
import { randomUUID } from 'node:crypto';
import { createSession } from 'cc-session-io';

export const MCP_PREFIX = 'mcp__bruh__';
export const CONTINUE_PROMPT = 'Continue from the preceding conversation and tool results.';
export const WIRE_NAME = /^[A-Za-z0-9_-]{1,50}$/;
export const NATIVE_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const CALL_ID = /^[A-Za-z0-9_-]{1,64}$/;

function bareToolName(name) {
  return typeof name === 'string' && name.startsWith(MCP_PREFIX)
    ? name.slice(MCP_PREFIX.length) : name;
}

export class BridgeError extends Error {}

export function requireValue(condition, message) {
  if (!condition) throw new BridgeError(message);
}

function checkImage(block) {
  requireValue(block.source?.type === 'base64'
    && typeof block.source.media_type === 'string'
    && typeof block.source.data === 'string', 'Unsupported image encoding');
}

export function validateBlocks(blocks, role, { result = false } = {}) {
  requireValue(Array.isArray(blocks) && blocks.length > 0, 'Empty or malformed message content');
  for (const block of blocks) {
    requireValue(block && typeof block === 'object', 'Malformed content block');
    switch (block.type) {
      case 'text':
        requireValue(typeof block.text === 'string', 'Malformed text block');
        break;
      case 'image':
        requireValue(role === 'user', 'Unsupported assistant image');
        checkImage(block);
        break;
      case 'thinking':
        requireValue(role === 'assistant' && !result
          && typeof block.thinking === 'string' && typeof block.signature === 'string',
        'Malformed signed reasoning');
        break;
      case 'redacted_thinking':
        requireValue(role === 'assistant' && !result && typeof block.data === 'string',
          'Malformed redacted reasoning');
        break;
      case 'tool_use':
        requireValue(role === 'assistant' && !result && typeof block.id === 'string' && CALL_ID.test(block.id)
          && typeof block.name === 'string' && WIRE_NAME.test(bareToolName(block.name)) && block.input !== null
          && typeof block.input === 'object' && !Array.isArray(block.input), 'Malformed tool call');
        break;
      case 'tool_result':
        requireValue(role === 'user' && !result && typeof block.tool_use_id === 'string' && CALL_ID.test(block.tool_use_id),
          'Malformed tool result');
        requireValue(block.is_error === undefined || typeof block.is_error === 'boolean',
          'Malformed tool error flag');
        if (typeof block.content !== 'string') {
          // An empty tool result is valid. Other user messages must have content.
          requireValue(Array.isArray(block.content), 'Malformed tool result content');
          // Claude Code 2.1.292 dropped images inside failed MCP results, including
          // when those results are imported from history. Rust projects these
          // as labeled adjacent user images; never accept the lossy shape.
          requireValue(!block.is_error || !block.content.some(part => part?.type === 'image'),
            'Images from failed tools must be adjacent user blocks, not inside the error result');
          if (block.content.length) validateBlocks(block.content, 'user', { result: true });
        }
        break;
      default:
        throw new BridgeError('Unsupported content block');
    }
  }
}

export function validateHistory(messages) {
  requireValue(Array.isArray(messages) && messages.length > 0, 'Missing conversation');
  const seen = new Set();
  const pending = new Set();
  for (const message of messages) {
    requireValue(message && ['user', 'assistant'].includes(message.role), 'Invalid message role');
    validateBlocks(message.content, message.role);
    if (message.role === 'assistant') {
      requireValue(pending.size === 0, 'History contains an unanswered tool call');
      for (const block of message.content) {
        if (block.type !== 'tool_use') continue;
        requireValue(!seen.has(block.id), 'History contains duplicate tool IDs');
        seen.add(block.id);
        pending.add(block.id);
      }
    } else {
      for (const block of message.content) {
        if (block.type !== 'tool_result') continue;
        requireValue(pending.delete(block.tool_use_id), 'History contains an unmatched tool result');
      }
    }
  }
  requireValue(pending.size === 0, 'History contains an unanswered tool call');
}

export function nativeHistory(messages) {
  return messages.map(message => ({
    role: message.role,
    content: message.content.map(block => block.type === 'tool_use'
      ? { ...block, name: MCP_PREFIX + bareToolName(block.name) }
      : structuredClone(block)),
  }));
}

// A fresh SDK query needs a user prompt. A result-ended history is imported in
// full and followed by a synthetic continuation. This intentional semantic
// difference is documented in the crate README; uninterrupted MCP continuation
// does not use the synthetic prompt.
export async function prepareHistory(messages, { directory, model, version }) {
  validateHistory(messages);
  const last = messages.at(-1);
  const ordinaryPrompt = last.role === 'user'
    && last.content.every(block => block.type !== 'tool_result');
  const prompt = ordinaryPrompt
    ? structuredClone(last.content)
    : [{ type: 'text', text: CONTINUE_PROMPT }];
  const prior = ordinaryPrompt ? messages.slice(0, -1) : messages;
  if (!prior.length) return { prompt };

  await mkdir(directory, { recursive: true, mode: 0o700 });
  const session = createSession({
    projectPath: directory,
    claudeDir: join(directory, 'transcripts'),
    cwd: directory,
    model,
    version,
  });
  // Do not use importMessages: it silently repairs incomplete tool exchanges.
  for (const message of nativeHistory(prior)) {
    if (message.role === 'user') session.addUserMessage(message.content);
    else session.addAssistantMessage(message.content, { model });
  }
  session.save();
  await chmod(session.jsonlPath, 0o600);
  return { prompt, resume: session.jsonlPath };
}

// The CLI persists its own transcript under CLAUDE_CONFIG_DIR/projects. Unlike
// a reconstruction, resuming it replays the exact bytes of every earlier
// request, including SDK-injected context, so the prompt cache prefix holds.
async function nativeTranscript(env, session) {
  const config = env.CLAUDE_CONFIG_DIR || join(env.HOME || homedir(), '.claude');
  const projects = join(config, 'projects');
  let directories;
  try {
    directories = await readdir(projects, { withFileTypes: true });
  } catch {
    return null;
  }
  for (const directory of directories) {
    if (!directory.isDirectory()) continue;
    const path = join(projects, directory.name, `${session}.jsonl`);
    try {
      return { path, text: await readFile(path, 'utf8') };
    } catch {
      // Not this project.
    }
  }
  return null;
}

/**
 * Locate a checkpoint bruh recorded at a response boundary. It must be the
 * native entry ending that exact API response; anything else is a cache miss
 * the caller rebuilds from authoritative history, never a guess.
 */
export async function nativeCheckpoint(env, { session, at, message }) {
  const transcript = await nativeTranscript(env, session);
  requireValue(transcript, 'Native session transcript is unavailable');
  const entries = new Map();
  for (const line of transcript.text.split('\n')) {
    if (!line) continue;
    let entry;
    try { entry = JSON.parse(line); } catch { continue; }
    if (typeof entry?.uuid === 'string') entries.set(entry.uuid, entry);
  }
  const entry = entries.get(at);
  requireValue(entry?.type === 'assistant' && entry.message?.id === message,
    'Native session checkpoint is unavailable');
  return { path: transcript.path, text: transcript.text, entries, entry,
    terminated: transcript.text.endsWith('\n') };
}

const MISSING_TOOL = '<tool_use_error>Error: No such tool available: ';

// The CLI answers a call to a tool it was not given itself, as a sibling of the
// checkpoint entry. On resume it splices every such sibling back into the chain
// and keeps the first result per call, which would replace bruh's. No bruh
// checkpoint follows that answer: bruh never accepts it.
function missingToolAnswer(entry, calls) {
  const content = entry?.type === 'user' ? entry.message?.content : null;
  return Array.isArray(content) && content.length > 0 && content.every(block => {
    if (block?.type !== 'tool_result' || !calls.has(block.tool_use_id) || block.is_error !== true) return false;
    const text = typeof block.content === 'string' ? block.content : block.content?.[0]?.text;
    return typeof text === 'string' && text.startsWith(MISSING_TOOL);
  });
}

/**
 * Append bruh's results for the checkpoint's tool calls as the CLI's own result
 * entries, then resume after them. A killed CLI's dangling calls would
 * otherwise be replaced with "interrupted" errors on resume. Returns the uuid
 * of the last appended entry.
 */
export async function appendResults({ path, text, entries, entry, terminated }, content) {
  validateBlocks(content, 'user');
  const calls = new Map();
  for (let current = entry; current?.type === 'assistant'
    && current.message?.id === entry.message.id; current = entries.get(current.parentUuid)) {
    for (const block of current.message.content ?? []) {
      if (block?.type === 'tool_use') calls.set(block.id, current.uuid);
    }
  }
  let prompt;
  for (let current = entry, depth = 0; current && depth < 10000;
    current = entries.get(current.parentUuid), depth++) {
    if (current.type === 'user' && typeof current.promptId === 'string') {
      prompt = current.promptId;
      break;
    }
  }
  const results = content.filter(block => block.type === 'tool_result');
  const rest = content.filter(block => block.type !== 'tool_result');
  requireValue(results.length === calls.size
    && new Set(results.map(block => block.tool_use_id)).size === calls.size
    && results.every(block => calls.has(block.tool_use_id)),
  'Native checkpoint does not match the tool result batch');
  const common = {};
  for (const key of ['userType', 'entrypoint', 'cwd', 'sessionId', 'version', 'gitBranch']) {
    if (entry[key] !== undefined) common[key] = entry[key];
  }
  let parent = entry.uuid;
  const lines = [];
  const add = (message, extra = {}) => {
    const uuid = randomUUID();
    lines.push(JSON.stringify({ parentUuid: parent, isSidechain: false,
      ...(prompt ? { promptId: prompt } : {}), type: 'user', message, uuid,
      timestamp: new Date().toISOString(), ...extra, ...common }));
    parent = uuid;
  };
  for (const block of results) {
    add({ role: 'user', content: [block] }, { sourceToolAssistantUUID: calls.get(block.tool_use_id) });
  }
  if (rest.length) add({ role: 'user', content: rest });
  const kept = text.split('\n').filter(line => {
    if (!line) return false;
    try { return !missingToolAnswer(JSON.parse(line), calls); } catch { return true; }
  });
  if (kept.length === text.split('\n').filter(Boolean).length) {
    // A CLI killed mid-write can leave a partial last line; never extend it.
    await appendFile(path, (terminated ? '' : '\n') + lines.join('\n') + '\n');
    return parent;
  }
  const temporary = `${path}.${randomUUID()}.tmp`;
  try {
    await writeFile(temporary, [...kept, ...lines].join('\n') + '\n', { mode: 0o600, flag: 'wx' });
    await rename(temporary, path);
  } catch (error) {
    await rm(temporary, { force: true });
    throw error;
  }
  return parent;
}

export function toolResultContent(content) {
  if (typeof content === 'string') return [{ type: 'text', text: content }];
  if (!content.length) return [{ type: 'text', text: '' }];
  return content.map(block => block.type === 'text'
    ? { type: 'text', text: block.text }
    : { type: 'image', data: block.source.data, mimeType: block.source.media_type });
}
