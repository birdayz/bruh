// JSONL protocol v1. Only protocol frames go to stdout. This process never
// executes tools: its MCP handlers wait for results from bruh's executor.
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { CallToolRequestSchema, ListToolsRequestSchema } from '@modelcontextprotocol/sdk/types.js';
import { mkdtemp, mkdir, rm, realpath, stat } from 'node:fs/promises';
import { join, isAbsolute } from 'node:path';
import { pathToFileURL } from 'node:url';
import { once } from 'node:events';
import { spawn } from 'node:child_process';
import { installedClaude } from './claude.mjs';
import {
  BridgeError, MCP_PREFIX, WIRE_NAME, NATIVE_ID, CONTINUE_PROMPT, requireValue, prepareHistory,
  validateBlocks, toolResultContent, nativeCheckpoint, appendResults,
} from './history.mjs';

export const INPUT_LIMIT = 32 * 1024 * 1024;
export const OUTPUT_LIMIT = 8 * 1024 * 1024;
// The native MCP client otherwise saves text >50k chars outside our actor and
// substitutes a file reference. Its documented per-tool opt-up stops at 500k.
// Error text has a separate ~11k clipping path, so use a conservative 10k cap.
export const MCP_RESULT_CHAR_LIMIT = 500000;
export const MCP_ERROR_CHAR_LIMIT = 10000;
const ID = /^[A-Za-z0-9_-]{1,128}$/;
const TOOL_ID = /^[A-Za-z0-9_-]{1,64}$/;
// A safety net only: Rust expires cached runtimes well before this.
const IDLE_MS = 60 * 60 * 1000;
const CONTEXT_DISCOVERY_MS = 5000;
// How long a CLI about to be killed gets to persist its checkpoint entry.
const SETTLE_MS = 500;
// The structured `/usage` control request. Experimental in the pinned SDK;
// a missing method or an invalid reply fails this read, never inference.
const USAGE = 'usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET';
const REQUEST_LIMIT = 4096;
const ASSISTANT_ERRORS = new Set([
  'authentication_failed', 'oauth_org_not_allowed', 'account_on_hold', 'verification_required',
  'billing_error', 'rate_limit', 'overloaded', 'invalid_request', 'model_not_found', 'server_error',
  'unknown', 'max_output_tokens', 'cloud_credential_error',
]);
// The native CLI answers a response that stopped like this without visible
// text by prompting the model again with a hidden meta message.
const NUDGED_STOPS = new Set(['end_turn', 'stop_sequence']);

const visible = text => typeof text === 'string' && text.trim().length > 0;

function attemptError(run) {
  if (!run.ended) return 'SDK retried a model response after streaming started';
  const stop = /^[a-z_]{1,32}$/.test(run.stopReason ?? '') ? run.stopReason : 'unknown';
  return `SDK started another model response after a completed one (stop_reason=${stop})`;
}

// The acknowledgement is deliberately after yield: the pinned SDK's prompt
// pump awaits its stdin write before requesting the next message. Waiting for
// this ack before returning MCP results orders steering ahead of those results.
// This FIFO behavior is a compatibility assumption, covered by separate probes.
export class PromptQueue {
  entries = [];
  waiter = null;
  inflight = null;
  closed = false;

  push(message) {
    if (this.closed) return Promise.reject(new BridgeError('Input is closed'));
    return new Promise((resolve, reject) => {
      this.entries.push({ message, resolve, reject });
      this.waiter?.();
      this.waiter = null;
    });
  }

  async *[Symbol.asyncIterator]() {
    try {
      while (!this.closed) {
        if (!this.entries.length) {
          await new Promise(resolve => { this.waiter = resolve; });
          continue;
        }
        const entry = this.entries.shift();
        this.inflight = entry;
        yield entry.message;
        entry.resolve();
        this.inflight = null;
      }
    } finally {
      this.close();
    }
  }

  close() {
    this.closed = true;
    const error = new BridgeError('Input is closed');
    this.inflight?.reject(error);
    this.inflight = null;
    for (const entry of this.entries.splice(0)) entry.reject(error);
    this.waiter?.();
    this.waiter = null;
  }
}

function userMessage(content) {
  return { type: 'user', message: { role: 'user', content }, parent_tool_use_id: null,
    client_composed: true, priority: 'next' };
}

export function createToolServer(tools, call, onError = async () => {}) {
  const server = new McpServer({ name: 'bruh', version: '1.0.0' }, { capabilities: { tools: {} } });
  const names = new Set(tools.map(tool => tool.name));
  // No JSON Schema -> Zod round-trip and no tool execution/argument validation:
  // bruh receives the model's original input and performs both itself.
  server.server.setRequestHandler(ListToolsRequestSchema, () => ({
    tools: tools.map(tool => ({ name: tool.name, description: tool.description,
      inputSchema: tool.parameters,
      _meta: { 'anthropic/maxResultSizeChars': MCP_RESULT_CHAR_LIMIT } })),
  }));
  server.server.setRequestHandler(CallToolRequestSchema, async request => {
    try {
      const name = request.params.name;
      const id = request.params._meta?.['claudecode/toolUseId'];
      requireValue(names.has(name), 'SDK requested an unadvertised tool');
      requireValue(typeof id === 'string' && TOOL_ID.test(id), 'SDK omitted the tool-use ID');
      return await call(name, id);
    } catch (error) {
      await onError(error);
      throw error;
    }
  });
  return { type: 'sdk', name: 'bruh', instance: server, alwaysLoad: true };
}

function validateConfig(config) {
  requireValue(config && typeof config.model === 'string' && config.model.length > 0,
    'Missing model');
  requireValue(typeof config.system === 'string', 'Missing system instructions');
  requireValue(config.effort === undefined || config.effort === null
    || typeof config.effort === 'string', 'Invalid effort');
  requireValue(['auto', 'none'].includes(config.tool_choice), 'Invalid tool choice');
  requireValue(Array.isArray(config.tools), 'Missing tool definitions');
  const names = new Set();
  for (const tool of config.tools) {
    requireValue(tool && typeof tool.name === 'string' && WIRE_NAME.test(tool.name)
      && !names.has(tool.name), 'Invalid or duplicate tool name');
    requireValue(typeof tool.description === 'string' && tool.parameters?.type === 'object',
      'Invalid tool definition');
    names.add(tool.name);
  }
}

// The CLI renders its working directory into the first user message. Every
// actor shares one stable directory so that prefix, and the cache, survive.
function sdkOptions(directory, cwd, env, cli) {
  return {
    cwd,
    pathToClaudeCodeExecutable: cli.executable,
    env: {
      ...env,
      TMPDIR: directory,
      TMP: directory,
      TEMP: directory,
      CLAUDE_CODE_TMPDIR: directory,
      XDG_CACHE_HOME: join(directory, 'cache'),
      CLAUDE_CODE_DEBUG_LOGS_DIR: join(directory, 'debug.log'),
      OTEL_LOG_RAW_API_BODIES: '0',
      CLAUDE_AGENT_SDK_CLIENT_APP: 'bruh/claude-code-sdk',
      ENABLE_CLAUDEAI_MCP_SERVERS: '0',
      ENABLE_TOOL_SEARCH: 'false',
      DISABLE_AUTO_COMPACT: '1',
      // Every accepted protocol request is bounded by INPUT_LIMIT bytes. This
      // dominates its token estimate, including image-bearing MCP results.
      MAX_MCP_OUTPUT_TOKENS: String(INPUT_LIMIT),
    },
    tools: [],
    skills: [],
    plugins: [],
    settingSources: [],
    strictMcpConfig: true,
    permissionMode: 'dontAsk',
    persistSession: false,
    verbatimPrompts: true,
    includePartialMessages: true,
    settings: {
      autoMemoryEnabled: false,
      disableAllHooks: true,
      claudeMdExcludes: ['**/*'],
      includeGitInstructions: false,
      // Opus 4.7 and later default thinking display to "omitted" (empty
      // thinking blocks); this asks the CLI for summaries, keeping its own
      // per-model thinking shape.
      showThinkingSummaries: true,
    },
    // Diagnostics can contain prompts, headers or native credential paths.
    // Never forward subprocess stderr to the bruh terminal or protocol stream.
    stderr: () => {},
  };
}

// Without `at`, the run writes a new native session; with it, the run resumes
// that session's transcript after the checkpoint bruh recorded.
function validateNative(native, messages) {
  if (native === undefined || native === null) return null;
  requireValue(typeof native === 'object' && typeof native.session === 'string'
    && NATIVE_ID.test(native.session), 'Invalid native session');
  if (native.at === undefined) {
    requireValue(native.message === undefined && native.results === undefined,
      'Invalid native session');
    return { session: native.session };
  }
  requireValue(typeof native.at === 'string' && NATIVE_ID.test(native.at)
    && typeof native.message === 'string' && native.message.length > 0
    && native.message.length <= 256, 'Invalid native checkpoint');
  requireValue(native.results === undefined || Array.isArray(native.results),
    'Invalid native tool results');
  requireValue(Array.isArray(messages) && messages.length <= 1
    && (messages.length === 1 || native.results !== undefined), 'Missing user prompt');
  for (const message of messages) {
    requireValue(message?.role === 'user', 'Native resume accepts only user input');
    validateBlocks(message.content, 'user');
    requireValue(message.content.every(block => block.type !== 'tool_result'),
      'Native resume accepts only user input');
  }
  return { session: native.session, at: native.at, message: native.message,
    results: native.results };
}

function windowsOf(message) {
  const windows = {};
  for (const [model, usage] of Object.entries(message.modelUsage ?? {})) {
    if (Number.isSafeInteger(usage.contextWindow) && usage.contextWindow > 0) {
      windows[model] = usage.contextWindow;
    }
  }
  return windows;
}

function safeError(error) {
  return error instanceof BridgeError ? error.message : 'Claude Code SDK operation failed';
}

export class Bridge {
  constructor({ workdir, cwd = null, emit, query, env = process.env, idleMs = IDLE_MS,
    contextDiscoveryMs = CONTEXT_DISCOVERY_MS, settleMs = SETTLE_MS, cli = installedClaude }) {
    requireValue(typeof workdir === 'string' && isAbsolute(workdir), 'Missing private bridge directory');
    requireValue(cwd === null || (typeof cwd === 'string' && isAbsolute(cwd)),
      'Invalid SDK working directory');
    requireValue(typeof query === 'function', 'Missing SDK implementation');
    requireValue(Number.isFinite(contextDiscoveryMs) && contextDiscoveryMs >= 0,
      'Invalid context discovery deadline');
    this.workdir = workdir;
    this.cwd = cwd;
    this.emit = emit;
    this.query = query;
    this.cli = cli;
    this.env = env;
    this.idleMs = idleMs;
    this.contextDiscoveryMs = contextDiscoveryMs;
    this.settleMs = settleMs;
    this.run = null;
    this.closed = false;
    this.ids = new Set();
  }

  async send(id, type, fields = {}) {
    await this.emit({ v: 1, id, type, ...fields });
  }

  arm(run) {
    clearTimeout(run.timer);
    run.timer = setTimeout(() => { void this.fail(run, new BridgeError('SDK runtime expired')); }, this.idleMs);
    run.timer.unref();
  }

  async handle(command) {
    requireValue(!this.closed, 'Bridge is closed');
    requireValue(command?.v === 1 && typeof command.id === 'string' && ID.test(command.id),
      'Invalid protocol envelope');
    requireValue(!this.ids.has(command.id), 'Duplicate request ID');
    // Each actor has a bounded lifetime/capacity in Rust. Still bound this set
    // independently rather than retaining unbounded request IDs in a live CLI.
    requireValue(this.ids.size < REQUEST_LIMIT, 'SDK runtime request limit reached');
    this.ids.add(command.id);
    if (command.op === 'catalog') return this.catalog(command);
    if (command.op === 'start') return this.start(command);
    if (command.op === 'continue') return this.continue(command);
    if (command.op === 'probe') return this.probe(command);
    if (command.op === 'usage') return this.usage(command);
    throw new BridgeError('Unknown bridge operation');
  }

  async newRun(id) {
    requireValue(!this.run && !this.closed, 'SDK runtime is already active or closed');
    const cli = await this.cli(this.env);
    requireValue(!this.run && !this.closed, 'SDK runtime is already active or closed');
    const directory = await mkdtemp(join(this.workdir, 'query-'));
    if (this.closed) {
      await rm(directory, { recursive: true, force: true });
      throw new BridgeError('Bridge is closed');
    }
    await mkdir(join(directory, 'cwd'), { mode: 0o700 });
    if (this.closed) {
      await rm(directory, { recursive: true, force: true });
      throw new BridgeError('Bridge is closed');
    }
    const run = {
      id, directory, cli, queue: new PromptQueue(), phase: 'generating', stopped: false,
      query: null, child: null, childExit: null,
      handlers: new Map(), results: new Map(), dispatched: new Set(),
      calls: new Map(), batch: new Set(), names: new Set(), unadvertised: false, modelMessageId: null,
      started: false, ended: false, visible: false, stopReason: null, blockIndexes: new Set(),
      blocks: new Map(), completedIds: new Set(), timer: null,
      session: null, resuming: false, nativeAt: null, nativeEntries: 0,
    };
    this.run = run;
    this.arm(run);
    return run;
  }

  spawnSdkProcess(run, options) {
    requireValue(!run.stopped && !this.closed, 'SDK runtime is closed');
    requireValue(!run.child, 'SDK attempted to spawn a second process');
    // The public SDK spawn hook supplies the selected installed CLI and
    // every argument. Retain direct process ownership so cancellation can kill
    // it BEFORE SDK graceful-close synthesizes interrupted tool results and
    // starts another inference. Inherit Rust's process group; never detach.
    const child = spawn(options.command, options.args, {
      cwd: options.cwd, env: options.env, signal: options.signal,
      stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true,
    });
    run.child = child;
    run.childExit = new Promise(resolve => {
      child.once('exit', resolve);
      // An AbortError from a forwarded signal is not proof of process exit.
      // Only a failed spawn (no PID) can settle through the error event.
      child.once('error', () => { if (child.pid === undefined) resolve(); });
    });
    child.stderr.resume();
    return child;
  }

  async catalog({ id }) {
    const run = await this.newRun(id);
    try {
      const directory = join(run.directory, 'cwd');
      run.query = this.query({ prompt: run.queue, options: {
        ...sdkOptions(directory, this.cwd ?? directory, this.env, run.cli),
        spawnClaudeCodeProcess: options => this.spawnSdkProcess(run, options),
        allowedTools: [],
        canUseTool: async () => ({ behavior: 'deny', message: 'Tools are unavailable', interrupt: true }),
      } });
      // This control request initializes Claude Code, not a model turn. The
      // input iterable contains no prompt, so no inference is requested.
      const supported = await run.query.supportedModels();
      requireValue(Array.isArray(supported), 'Invalid SDK model catalog');
      // Own these records: late control replies must not mutate SDK metadata or
      // an already published catalog. Only summary rawMaxTokens is capacity.
      const models = supported.map(({ contextWindow, ...model }) => model);
      if (run.stopped) return;
      // Preserve the mandatory list before optional controls. Rust's outer
      // deadline may expire sooner than discovery after slow initialization.
      await this.send(id, 'catalog_ready', { models: models.map(model => ({ ...model })) });
      await this.discoverContext(run, models);
      if (run.stopped) return;
      await this.dispose(run);
      if (!this.closed) await this.send(id, 'catalog', { models });
    } catch (error) {
      await this.fail(run, error);
    }
  }

  // Plan usage for a human quota view, read by the CLI with its own login.
  // Prompt-free like the catalog: no input, so no inference. The local
  // transcript scan is skipped, and only plan facts cross the protocol.
  async usage({ id }) {
    const run = await this.newRun(id);
    try {
      const directory = join(run.directory, 'cwd');
      run.query = this.query({ prompt: run.queue, options: {
        ...sdkOptions(directory, this.cwd ?? directory, this.env, run.cli),
        spawnClaudeCodeProcess: options => this.spawnSdkProcess(run, options),
        allowedTools: [],
        canUseTool: async () => ({ behavior: 'deny', message: 'Tools are unavailable', interrupt: true }),
      } });
      requireValue(typeof run.query[USAGE] === 'function', 'Claude Agent SDK cannot report plan usage');
      const reply = await run.query[USAGE]({ skipBehaviors: true });
      requireValue(reply !== null && typeof reply === 'object', 'Invalid SDK plan usage');
      const usage = {
        subscription_type: reply.subscription_type ?? null,
        rate_limits_available: reply.rate_limits_available,
        rate_limits: reply.rate_limits ?? null,
      };
      if (run.stopped) return;
      await this.dispose(run);
      if (!this.closed) await this.send(id, 'usage', { usage });
    } catch (error) {
      await this.fail(run, error);
    }
  }

  // Adapted from OpenCode v2.2.3's prompt-free context probe; see bundled NOTICE.
  // A single budget bounds the entire catalog, not each model separately.
  // Never fall back to a prompt or the token-count API for missing metadata.
  async discoverContext(run, models) {
    if (!this.contextDiscoveryMs || typeof run.query.setModel !== 'function'
      || typeof run.query.getContextUsage !== 'function') return;
    let expired = false;
    const deadline = performance.now() + this.contextDiscoveryMs;
    const active = () => !expired && !run.stopped && !this.closed && performance.now() < deadline;
    let timer;
    const stop = new Promise(resolve => {
      run.cancelDiscovery = () => { expired = true; resolve(); };
      timer = setTimeout(run.cancelDiscovery, this.contextDiscoveryMs);
    });
    const discovery = (async () => {
      for (const model of models) {
        if (!active()) return;
        try {
          await run.query.setModel(model.value);
          if (!active()) return;
          const usage = await run.query.getContextUsage({ detail: 'summary' });
          if (!active()) return;
          if (Number.isSafeInteger(usage?.rawMaxTokens) && usage.rawMaxTokens > 0) {
            model.contextWindow = usage.rawMaxTokens;
          }
        } catch {
          // Optional per-selector metadata: preserve successful observations
          // and the native catalog, never expose raw control/auth errors.
        }
      }
    })();
    try {
      await Promise.race([discovery, stop]);
    } finally {
      expired = true;
      clearTimeout(timer);
      run.cancelDiscovery = null;
    }
  }

  async start({ id, config, messages, native }) {
    validateConfig(config);
    const plan = validateNative(native, messages);
    const run = await this.newRun(id);
    run.session = plan?.session ?? null;
    run.resuming = Boolean(plan?.at);
    try {
      const directory = join(run.directory, 'cwd');
      let prompt;
      let session = {};
      if (plan?.at) {
        const checkpoint = await nativeCheckpoint(this.env, plan);
        const at = plan.results ? await appendResults(checkpoint, plan.results) : plan.at;
        prompt = messages.length ? structuredClone(messages[0].content)
          : [{ type: 'text', text: CONTINUE_PROMPT }];
        session = { resume: plan.session, resumeSessionAt: at };
      } else {
        const history = await prepareHistory(messages, { directory, model: config.model, version: run.cli.version });
        prompt = history.prompt;
        // A reconstruction forks into a new native session so later requests
        // can resume the CLI's own transcript instead of rebuilding again.
        if (history.resume) {
          session = { resume: history.resume, ...(plan ? { forkSession: true, sessionId: plan.session } : {}) };
        } else if (plan) {
          session = { sessionId: plan.session };
        }
      }
      if (run.stopped || this.closed) {
        await rm(run.directory, { recursive: true, force: true });
        return;
      }
      const tools = config.tool_choice === 'none' ? [] : config.tools;
      run.names = new Set(tools.map(tool => tool.name));
      const allowed = tools.map(tool => MCP_PREFIX + tool.name);
      const options = {
        ...sdkOptions(directory, this.cwd ?? directory, this.env, run.cli),
        persistSession: Boolean(plan),
        spawnClaudeCodeProcess: options => this.spawnSdkProcess(run, options),
        model: config.model,
        systemPrompt: config.system,
        ...(config.effort ? { effort: config.effort } : {}),
        ...session,
        allowedTools: allowed,
        canUseTool: async (name, input) => {
          if (allowed.includes(name)) return { behavior: 'allow', updatedInput: input };
          void this.fail(run, new BridgeError('SDK requested an unadvertised tool'));
          return { behavior: 'deny', message: 'Only bruh tools are available', interrupt: true };
        },
        ...(tools.length ? { mcpServers: { bruh: createToolServer(tools,
          (name, callId) => this.toolCall(run, name, callId), error => this.fail(run, error)) } } : {}),
      };
      // Enqueue before constructing query but do not await the consumer's ack.
      void run.queue.push(userMessage(prompt)).catch(() => {});
      run.query = this.query({ prompt: run.queue, options });
      run.pump = this.consume(run).catch(error => this.fail(run, error));
    } catch (error) {
      await this.fail(run, error);
    }
  }

  async toolCall(run, name, id) {
    try {
      requireValue(!run.stopped, 'SDK query is closed');
      requireValue(!run.dispatched.has(id), 'SDK dispatched a duplicate tool ID');
      const emitted = run.calls.get(id);
      requireValue(!emitted || emitted === name, 'SDK tool name does not match its tool-use ID');
      requireValue(run.phase !== 'parked' || emitted === name, 'SDK dispatched an unknown tool ID');
      run.dispatched.add(id);
      if (run.results.has(id)) {
        const result = run.results.get(id);
        run.results.delete(id);
        return result;
      }
      // Control messages can reach this handler before the matching streamed
      // block. At the model boundary we verify all such provisional IDs.
      return await new Promise(resolve => { run.handlers.set(id, { name, resolve }); });
    } catch (error) {
      await this.fail(run, error);
      return { content: [{ type: 'text', text: 'Tool bridge closed' }], isError: true };
    }
  }

  async probe({ id }) {
    const run = this.run;
    requireValue(run && ['parked', 'idle'].includes(run.phase) && !run.stopped, 'No parked SDK query');
    requireValue(this.ids.size < REQUEST_LIMIT, 'SDK runtime has no continuation capacity');
    // No input is delivered, no callback is settled, and the old request owns
    // the runtime until continue. Probing cannot extend an expired actor's life.
    await this.send(id, 'ready', { kind: run.phase === 'idle' ? 'final' : 'tools', pending: [...run.batch] });
  }

  async continue({ id, messages }) {
    const run = this.run;
    requireValue(run && ['parked', 'idle'].includes(run.phase) && !run.stopped, 'No parked SDK query');
    const results = new Map();
    const steering = [];
    requireValue(Array.isArray(messages) && messages.length > 0, 'Missing continuation input');
    for (const message of messages) {
      requireValue(message?.role === 'user', 'Continuation must contain user messages');
      validateBlocks(message.content, 'user');
      const content = [];
      for (const block of message.content) {
        if (block.type !== 'tool_result') { content.push(block); continue; }
        requireValue(run.batch.has(block.tool_use_id) && !results.has(block.tool_use_id),
          'Unknown or duplicate tool result');
        const resultContent = toolResultContent(block.content);
        const textLength = resultContent.filter(part => part.type === 'text')
          .reduce((length, part, index) => length + part.text.length + (index ? 1 : 0), 0);
        requireValue(textLength <= (block.is_error ? MCP_ERROR_CHAR_LIMIT : MCP_RESULT_CHAR_LIMIT),
          'Tool result exceeds the SDK MCP retention limit; reconstruct from authoritative history');
        results.set(block.tool_use_id, { content: resultContent, isError: block.is_error === true });
      }
      if (content.length) steering.push(content);
    }
    requireValue(results.size === run.batch.size, 'Incomplete tool result batch');
    requireValue(run.phase !== 'idle' || steering.length > 0, 'Missing user prompt');
    // Switch ownership BEFORE unblocking anything. New deltas and failures now
    // belong to this request, not the completed response.
    run.id = id;
    run.phase = 'generating';
    run.started = false;
    run.ended = false;
    run.visible = false;
    run.modelMessageId = null;
    run.stopReason = null;
    run.blockIndexes.clear();
    run.blocks.clear();
    run.batch.clear();
    this.arm(run);
    try {
      for (const content of steering) await run.queue.push(userMessage(content));
      requireValue(!run.stopped, 'SDK query ended while accepting input');
      for (const [callId, result] of results) {
        const handler = run.handlers.get(callId);
        if (handler) {
          run.handlers.delete(callId);
          handler.resolve(result);
        } else {
          requireValue(!run.dispatched.has(callId) && !run.results.has(callId), 'Tool result was already delivered');
          run.results.set(callId, result);
        }
      }
    } catch (error) {
      await this.fail(run, error);
    }
  }

  async streamEvent(run, original) {
    requireValue(run.phase === 'generating', 'SDK advanced while waiting for bruh tool results');
    const event = structuredClone(original);
    switch (event.type) {
      case 'message_start':
        // Restarting after even a partial block would duplicate terminal output
        // or executable calls. Be stricter than the SDK and reject a second
        // attempt within one provider response, even if it emitted no text.
        requireValue(!run.started, attemptError(run));
        requireValue(run.results.size === 0, 'SDK advanced before accepting bruh tool results');
        requireValue(typeof event.message?.id === 'string', 'Malformed SDK message start');
        run.started = true;
        run.resuming = false;
        run.modelMessageId = event.message.id;
        run.nativeAt = null;
        run.nativeEntries = 0;
        break;
      case 'content_block_start': {
        requireValue(run.started && !run.ended && Number.isInteger(event.index)
          && !run.blockIndexes.has(event.index), 'Malformed SDK block start');
        run.blockIndexes.add(event.index);
        run.blocks.set(event.index, event.content_block?.type);
        if (event.content_block?.type === 'text' && visible(event.content_block.text)) run.visible = true;
        if (event.content_block?.type === 'tool_use') {
          const block = event.content_block;
          requireValue(typeof block.name === 'string', 'SDK emitted an invalid tool call');
          // A bare name is a native Claude Code tool (Write, Edit, Bash) the
          // model reached for unprompted: never advertised, so bruh's to reject.
          const name = block.name.startsWith(MCP_PREFIX) ? block.name.slice(MCP_PREFIX.length) : block.name;
          const advertised = block.name.startsWith(MCP_PREFIX) && run.names.has(name);
          requireValue((advertised || (run.names.size > 0 && WIRE_NAME.test(name)))
            && typeof block.id === 'string' && TOOL_ID.test(block.id) && !run.calls.has(block.id),
          'SDK emitted an invalid tool call');
          if (!advertised) run.unadvertised = true;
          const handler = run.handlers.get(block.id);
          requireValue(!handler || handler.name === name, 'SDK tool-use metadata mismatch');
          run.calls.set(block.id, name);
          run.batch.add(block.id);
          block.name = name;
        }
        break;
      }
      case 'content_block_delta':
        requireValue(run.blocks.has(event.index) && !run.ended, 'SDK delta has no open block');
        if (event.delta?.type === 'text_delta' && visible(event.delta.text)) run.visible = true;
        break;
      case 'content_block_stop':
        requireValue(run.blocks.delete(event.index), 'SDK closed an unknown block');
        break;
      case 'message_delta':
        requireValue(run.started && !run.ended, 'SDK delta has no message');
        if (event.delta?.stop_reason) run.stopReason = event.delta.stop_reason;
        break;
      case 'message_stop':
        requireValue(run.started && !run.ended && run.blocks.size === 0, 'SDK message ended incompletely');
        // A safety classifier can stop a response mid-call: that call never runs.
        requireValue(run.batch.size === 0 || ['tool_use', 'refusal'].includes(run.stopReason),
          'SDK tool boundary has no tool stop reason');
        requireValue(run.stopReason !== 'tool_use' || run.batch.size > 0, 'SDK tool boundary contains no calls');
        run.ended = true;
        run.completedIds.add(run.modelMessageId);
        for (const [id, handler] of run.handlers) {
          requireValue(run.calls.get(id) === handler.name, 'SDK dispatched an unknown tool ID');
        }
        break;
      case 'ping':
        return;
      default:
        throw new BridgeError('Unsupported SDK streaming event');
    }
    await this.send(run.id, 'event', { event });
    this.arm(run);
    if (event.type === 'message_stop' && run.stopReason === 'refusal') {
      // The CLI answers a refusal by prompting again with its own classifier
      // notice. That is neither bruh's request nor its history: kill the CLI
      // before it infers, and let Rust report the refusal. Its native entry
      // holds an unfinished call, so no checkpoint resumes there.
      const id = run.id;
      await this.dispose(run);
      await this.send(id, 'boundary', { kind: 'final', context_windows: {} });
    } else if (event.type === 'message_stop' && run.batch.size > 0 && run.unadvertised) {
      // A call to a tool this request did not advertise (typically one only
      // history still names) is bruh's to reject, as data. The CLI would answer
      // it itself and infer again: kill it, and let the next request resume
      // this checkpoint with bruh's results.
      const id = run.id;
      const checkpoint = await this.persisted(this.checkpoint(run));
      if (run.stopped) return;
      await this.dispose(run);
      await this.send(id, 'boundary', { kind: 'tools', reusable: false, ...checkpoint });
    } else if (event.type === 'message_stop' && run.batch.size > 0) {
      run.phase = 'parked';
      await this.send(run.id, 'boundary', { kind: 'tools', ...this.checkpoint(run) });
    } else if (event.type === 'message_stop' && !run.visible && NUDGED_STOPS.has(run.stopReason)) {
      // That nudge is neither bruh's request nor its history. End this response
      // as it stands and kill the CLI before the nudge's inference; Rust reports
      // the silent answer.
      const id = run.id;
      await this.dispose(run);
      await this.send(id, 'boundary', { kind: 'final', context_windows: {} });
    }
  }

  async assistantFallback(run, message) {
    if (message.error) {
      // An API error is not evidence that the checkpoint was unusable.
      // Rebuilding here would submit the same request a second time.
      run.resuming = false;
      const category = ASSISTANT_ERRORS.has(message.error) ? message.error : 'unknown';
      const hint = category === 'authentication_failed'
        ? '. The Claude Code login is missing, invalid or expired. Run `claude auth login`'
          + ' (using this provider\'s CLAUDE_CONFIG_DIR if configured), then retry.'
        : '';
      throw new BridgeError(`Claude Code reported an assistant error (error=${category})${hint}`);
    }
    const body = message.message;
    // Completed SDK assistant wrappers duplicate the partial stream. They can
    // arrive after a tools boundary; discard only the exact same API message.
    if (body?.id === run.modelMessageId || run.completedIds.has(body?.id)) {
      if (body.id === run.modelMessageId && !run.ended) {
        this.observeEntry(run, message);
        // Rust fills a thinking block whose streamed signature is empty from this copy.
        for (const block of body.content ?? []) {
          if (block?.type === 'thinking' && typeof block.thinking === 'string' && typeof block.signature === 'string') {
            await this.send(run.id, 'event', { event: { type: 'assistant_thinking', thinking: block.thinking, signature: block.signature } });
          }
        }
      }
      return;
    }
    requireValue(!run.started, attemptError(run));
    requireValue(body?.id && Array.isArray(body.content) && typeof body.stop_reason === 'string',
      'SDK omitted its streaming response boundary');
    await this.streamEvent(run, { type: 'message_start', message: { ...body, content: [] } });
    for (const [index, block] of body.content.entries()) {
      let start = block;
      const deltas = [];
      if (block.type === 'text') {
        start = { type: 'text', text: '' };
        deltas.push({ type: 'text_delta', text: block.text });
      } else if (block.type === 'thinking') {
        start = { type: 'thinking', thinking: '', signature: '' };
        deltas.push({ type: 'thinking_delta', thinking: block.thinking });
        deltas.push({ type: 'signature_delta', signature: block.signature });
      } else if (block.type === 'tool_use') {
        start = { ...block, input: {} };
        deltas.push({ type: 'input_json_delta', partial_json: JSON.stringify(block.input) });
      }
      await this.streamEvent(run, { type: 'content_block_start', index, content_block: start });
      for (const delta of deltas) await this.streamEvent(run, { type: 'content_block_delta', index, delta });
      await this.streamEvent(run, { type: 'content_block_stop', index });
    }
    await this.streamEvent(run, { type: 'message_delta', delta: {
      stop_reason: body.stop_reason, stop_sequence: body.stop_sequence ?? null,
      ...(body.stop_details ? { stop_details: body.stop_details } : {}),
    }, usage: body.usage ?? {} });
    this.observeEntry(run, message);
    await this.streamEvent(run, { type: 'message_stop' });
  }

  // The CLI persists one transcript entry per content block, each yielded as
  // an assistant message before that block's stop.
  observeEntry(run, message) {
    if (typeof message.uuid !== 'string' || !NATIVE_ID.test(message.uuid)) return;
    run.nativeAt = message.uuid;
    run.nativeEntries++;
  }

  // A checkpoint names the native entry ending this response. If any block's
  // entry went unobserved, resuming there would silently drop output.
  checkpoint(run) {
    if (!run.session || !run.nativeAt || run.nativeEntries !== run.blockIndexes.size) return {};
    return { native: { session: run.session, at: run.nativeAt, message: run.modelMessageId } };
  }

  // The CLI writes its transcript shortly after yielding an entry. Report the
  // checkpoint only once it is on disk, or a kill would make it unresumable.
  async persisted(checkpoint) {
    if (!checkpoint.native) return checkpoint;
    const deadline = performance.now() + this.settleMs;
    for (;;) {
      try {
        await nativeCheckpoint(this.env, checkpoint.native);
        return checkpoint;
      } catch {
        if (performance.now() >= deadline) return {};
        await new Promise(resolve => setTimeout(resolve, 10));
      }
    }
  }

  async consume(run) {
    for await (const message of run.query) {
      if (run.stopped) return;
      // Every 30s a still-pending top-level tool yields a heartbeat whose
      // parent_tool_use_id is that call's own id; it is not subagent output.
      if (message.type === 'tool_progress' && message.heartbeat === true) continue;
      if (message.parent_tool_use_id != null) throw new BridgeError('Unexpected SDK subagent output');
      if (message.type === 'system' && message.subtype === 'init') {
        requireValue(Array.isArray(message.tools), 'SDK omitted its tool catalog');
        for (const name of message.tools) {
          requireValue(typeof name === 'string' && name.startsWith(MCP_PREFIX)
            && run.names.has(name.slice(MCP_PREFIX.length)), 'SDK enabled an unadvertised tool');
        }
      } else if (message.type === 'stream_event') {
        await this.streamEvent(run, message.event);
      } else if (message.type === 'assistant') {
        await this.assistantFallback(run, message);
      } else if (message.type === 'result') {
        requireValue(message.subtype === 'success' && message.is_error !== true
          && !message.deferred_tool_use && message.stop_reason !== 'tool_deferred',
        'Claude Code reported an unsuccessful query result');
        requireValue(run.phase === 'generating' && run.ended && run.batch.size === 0
          && run.handlers.size === 0 && run.results.size === 0,
        'SDK ended before completing the current response');
        const id = run.id;
        const contextWindows = windowsOf(message);
        run.phase = 'idle';
        this.arm(run);
        await this.send(id, 'boundary', { kind: 'final', context_windows: contextWindows, reusable: true,
          ...this.checkpoint(run) });
      } else if (message.type === 'system' && message.subtype === 'compact_boundary') {
        throw new BridgeError('SDK compacted bruh-owned history');
      }
    }
    if (!run.stopped) throw new BridgeError('SDK stream ended without a successful result');
  }

  dispose(run) {
    if (run.disposal) return run.disposal;
    run.stopped = true;
    clearTimeout(run.timer);
    run.cancelDiscovery?.();
    run.disposal = this.finishDisposal(run);
    return run.disposal;
  }

  async finishDisposal(run) {
    // Merely closing the SDK leaves a grace window in which its native loop
    // may turn interrupted tools into results and infer again. Kill and reap
    // the owned CLI before closing stdin or answering any parked MCP request.
    if (run.child) {
      if (run.child.exitCode === null && run.child.signalCode === null) run.child.kill('SIGKILL');
      await run.childExit;
    }
    try { run.query?.close(); } catch { /* Rust also terminates the process tree. */ }
    run.queue.close();
    for (const handler of run.handlers.values()) {
      handler.resolve({ content: [{ type: 'text', text: 'Tool bridge closed' }], isError: true });
    }
    run.handlers.clear();
    run.results.clear();
    if (this.run === run) this.run = null;
    await rm(run.directory, { recursive: true, force: true });
  }

  async fail(run, error) {
    if (run.stopped) return;
    const id = run.id;
    // No model output yet: rebuilding from authoritative history is safe.
    const recoverable = run.resuming;
    await this.dispose(run);
    await this.send(id, 'error', { message: safeError(error), ...(recoverable ? { recoverable: true } : {}) });
  }

  async reject(command, error) {
    const id = typeof command?.id === 'string' && ID.test(command.id) ? command.id : 'protocol';
    if (this.run) await this.dispose(this.run);
    await this.send(id, 'error', { message: safeError(error) });
  }

  async close() {
    this.closed = true;
    if (this.run) await this.dispose(this.run);
  }
}

export function requireSupportedPlatform(platform = process.platform) {
  // Native cache isolation is verified only on Linux. Older macOS runtimes
  // ignored XDG_CACHE_HOME and logged MCP errors under the native home.
  requireValue(platform === 'linux', 'Claude Code SDK bridge currently requires Linux');
}

export async function main() {
  requireSupportedPlatform();
  const root = process.env.BRUH_SDK_WORKDIR;
  requireValue(typeof root === 'string' && isAbsolute(root), 'Missing private bridge directory');
  const workdir = await realpath(root);
  const info = await stat(workdir);
  requireValue(info.isDirectory() && (process.platform === 'win32' || (info.mode & 0o077) === 0),
    'Bridge directory is not private');
  const shared = process.env.BRUH_SDK_CWD;
  requireValue(typeof shared === 'string' && isAbsolute(shared), 'Missing SDK working directory');
  const cwd = await realpath(shared);
  requireValue((await stat(cwd)).isDirectory(), 'Missing SDK working directory');
  const emit = async frame => {
    const line = JSON.stringify(frame) + '\n';
    requireValue(Buffer.byteLength(line) <= OUTPUT_LIMIT, 'SDK protocol output exceeded its byte limit');
    if (!process.stdout.write(line)) await once(process.stdout, 'drain');
  };
  // The SDK computes some cache locations at import time. Keep host-side
  // diagnostics private too, without changing HOME or native auth discovery.
  process.env.XDG_CACHE_HOME = join(workdir, 'cache');
  process.env.TMPDIR = workdir;
  process.env.TMP = workdir;
  process.env.TEMP = workdir;
  process.env.CLAUDE_CODE_TMPDIR = workdir;
  process.env.CLAUDE_CODE_DEBUG_LOGS_DIR = join(workdir, 'debug.log');
  process.env.OTEL_LOG_RAW_API_BODIES = '0';
  const { query } = await import('@anthropic-ai/claude-agent-sdk');
  const bridge = new Bridge({ workdir, cwd, emit, query });
  process.stdin.once('end', () => { void bridge.close().catch(() => {}); });
  process.stdout.once('error', () => { void bridge.close().finally(() => process.exit(1)); });
  // Process chunks directly rather than readline: reject an oversized line
  // before it has been buffered in full. EOF always closes the active SDK.
  let buffer = Buffer.alloc(0);
  const shutdown = () => { void bridge.close().finally(() => process.exit(0)); };
  process.once('SIGTERM', shutdown);
  process.once('SIGINT', shutdown);
  try {
    for await (const chunk of process.stdin) {
      buffer = Buffer.concat([buffer, chunk]);
      for (;;) {
        const end = buffer.indexOf(10);
        if (end < 0) {
          requireValue(buffer.length <= INPUT_LIMIT, 'Protocol input exceeded its byte limit');
          break;
        }
        requireValue(end <= INPUT_LIMIT, 'Protocol input exceeded its byte limit');
        const line = buffer.subarray(0, end);
        buffer = buffer.subarray(end + 1);
        let command;
        try {
          command = JSON.parse(line.toString('utf8'));
          await bridge.handle(command);
        } catch (error) {
          await bridge.reject(command, error instanceof SyntaxError
            ? new BridgeError('Malformed protocol JSON') : error);
        }
      }
    }
    requireValue(buffer.length === 0, 'Incomplete protocol frame');
  } catch (error) {
    await bridge.reject(null, error);
  } finally {
    await bridge.close();
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch(error => {
    // No raw error output: SDK exceptions may contain private prompt material.
    process.stdout.write(JSON.stringify({ v: 1, id: 'protocol', type: 'error',
      message: `Claude Code bridge initialization failed: ${safeError(error)}` }) + '\n');
    process.exitCode = 1;
  });
}
