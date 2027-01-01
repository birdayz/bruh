import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, mkdir, readdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setImmediate as turn, setTimeout as sleep } from 'node:timers/promises';
import { Bridge, createToolServer, PromptQueue, requireSupportedPlatform } from '../bridge.mjs';
import { MCP_PREFIX, CONTINUE_PROMPT } from '../history.mjs';

const tool = name => ({ name, description: 'test', parameters: {
  type: 'object', properties: { value: { anyOf: [{ const: 1 }, { type: 'string' }] } },
} });
const config = { model: 'test-model', system: 'Full system\n/commands @mentions untouched',
  tools: [tool('t_a'), tool('t_b')], tool_choice: 'auto' };
const prompt = [{ role: 'user', content: [{ type: 'text', text: 'hello' }] }];
const resultMessage = blocks => [{ role: 'user', content: blocks }];
const result = (id, value, isError = false) => ({ type: 'tool_result', tool_use_id: id,
  content: value, is_error: isError });

class FakeQuery {
  messages = [];
  waiter = null;
  closed = false;
  received = [];
  controlCalls = [];
  model = undefined;
  constructor(args, controls = {}) {
    this.args = args;
    this.controls = controls;
    // Like the SDK, await the input write before requesting the next item.
    this.inputPump = (async () => {
      try { for await (const message of args.prompt) this.received.push(message); } catch {}
    })();
  }
  push(message) { this.messages.push(message); this.waiter?.(); this.waiter = null; }
  async *[Symbol.asyncIterator]() {
    while (!this.closed) {
      if (!this.messages.length) { await new Promise(resolve => { this.waiter = resolve; }); continue; }
      yield this.messages.shift();
    }
  }
  supportedModels() {
    this.controlCalls.push({ method: 'supportedModels' });
    return Promise.resolve(this.controls.models ?? [{ value: 'test-model', displayName: 'Test', description: 'sdk' }]);
  }
  async setModel(model) {
    this.controlCalls.push({ method: 'setModel', model });
    await this.controls.setModel?.(model);
    this.model = model;
  }
  async getContextUsage(options) {
    this.controlCalls.push({ method: 'getContextUsage', model: this.model, options });
    return this.controls.getContextUsage
      ? this.controls.getContextUsage(this.model, options) : { rawMaxTokens: undefined };
  }
  async usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET(options) {
    this.controlCalls.push({ method: 'usage', options });
    if (this.controls.usage) return this.controls.usage(options);
    throw new Error('private native diagnostic');
  }
  close() { this.closed = true; this.waiter?.(); this.waiter = null; }
}

async function harness(t, extra = {}) {
  const workdir = await mkdtemp(join(tmpdir(), 'bruh-bridge-test-'));
  const frames = [];
  const queries = [];
  const { query = args => new FakeQuery(args), ...options } = extra;
  const bridge = new Bridge({ workdir, emit: frame => { frames.push(frame); },
    cli: async () => ({ executable: '/native/claude', version: '2.1.321' }),
    env: { HOME: '/native-home', SOME_KEY: 'inherited-not-read' },
    query: args => { const q = query(args); queries.push(q); return q; }, ...options });
  t.after(async () => { await bridge.close(); await rm(workdir, { recursive: true, force: true }); });
  return { workdir, frames, queries, bridge };
}

async function waitFor(check) {
  for (let n = 0; n < 100; n++) { if (check()) return; await sleep(2); }
  assert.fail('condition did not become true');
}

function sendEvents(q, events) {
  for (const event of events) q.push({ type: 'stream_event', event, parent_tool_use_id: null });
}

function messageEvents(id, blocks, stopReason) {
  const events = [{ type: 'message_start', message: { id, type: 'message', role: 'assistant',
    model: 'test-model', content: [], usage: { input_tokens: 10, output_tokens: 0 } } }];
  for (const [index, block] of blocks.entries()) {
    events.push({ type: 'content_block_start', index, content_block: block });
    if (block.type === 'text') events.push({ type: 'content_block_delta', index,
      delta: { type: 'text_delta', text: 'answer' } });
    if (block.type === 'tool_use') events.push({ type: 'content_block_delta', index,
      delta: { type: 'input_json_delta', partial_json: '{"value":1}' } });
    events.push({ type: 'content_block_stop', index });
  }
  events.push({ type: 'message_delta', delta: { stop_reason: stopReason }, usage: { output_tokens: 4 } });
  events.push({ type: 'message_stop' });
  return events;
}
const use = (id, name) => ({ type: 'tool_use', id, name: MCP_PREFIX + name, input: {} });
const answer = id => messageEvents(id, [{ type: 'text', text: '' }], 'end_turn');

async function start(h, cfg = config) {
  await h.bridge.handle({ v: 1, id: 'start', op: 'start', config: cfg, messages: prompt });
  return h.queries[0];
}

async function mcpClient(server) {
  let nextId = 0;
  const pending = new Map();
  const transport = { start: async () => {}, close: async () => {},
    send: async response => { pending.get(response.id)?.(response); pending.delete(response.id); } };
  await server.instance.connect(transport);
  const request = (method, params) => new Promise(resolve => {
    const id = ++nextId;
    pending.set(id, resolve);
    transport.onmessage({ jsonrpc: '2.0', id, method, params });
  });
  await request('initialize', { protocolVersion: '2025-06-18', capabilities: {},
    clientInfo: { name: 'test', version: '1' } });
  transport.onmessage({ jsonrpc: '2.0', method: 'notifications/initialized' });
  return {
    request,
    call: (name, id) => request('tools/call', { name, arguments: { ignored: true },
      ...(id ? { _meta: { 'claudecode/toolUseId': id } } : {}) }),
  };
}

test('unsupported platforms fail rather than claiming native artifact isolation', () => {
  assert.doesNotThrow(() => requireSupportedPlatform('linux'));
  assert.throws(() => requireSupportedPlatform('darwin'), /requires Linux/);
  assert.throws(() => requireSupportedPlatform('win32'), /requires Linux/);
});

test('catalog refreshes from the installed CLI without disabling native catalog downloads', async t => {
  const h = await harness(t);
  await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
  const options = h.queries[0].args.options;
  assert.equal(options.pathToClaudeCodeExecutable, '/native/claude');
  assert.equal(options.env.CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC, undefined);
  assert.equal(options.env.DISABLE_TELEMETRY, undefined);
  assert.equal(options.env.DO_NOT_TRACK, undefined);
});

test('runs ask the CLI for thinking summaries', async t => {
  // Opus 4.7 and later default to "omitted": thinking blocks with no text.
  const h = await harness(t);
  await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
  assert.equal(h.queries[0].args.options.settings.showThinkingSummaries, true);
});

test('native traffic preferences supplied by the user remain unchanged', async t => {
  const env = { HOME: '/native-home', CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
    DISABLE_TELEMETRY: '1', DO_NOT_TRACK: '1' };
  const h = await harness(t, { env });
  await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
  for (const key of ['CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC', 'DISABLE_TELEMETRY', 'DO_NOT_TRACK']) {
    assert.equal(h.queries[0].args.options.env[key], '1');
  }
  assert.deepEqual(env, { HOME: '/native-home', CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
    DISABLE_TELEMETRY: '1', DO_NOT_TRACK: '1' });
});

test('catalog initializes control channel without sending an inference prompt', async t => {
  const h = await harness(t);
  await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
  assert.deepEqual(h.queries[0].received, []);
  assert.equal(h.queries[0].closed, true);
  const catalog = finalCatalog(h);
  assert.equal(catalog.type, 'catalog');
  assert.equal(catalog.models[0].value, 'test-model');
  assert.deepEqual(await readdir(h.workdir), []);
});

test('plan usage is a prompt-free control read that forwards only plan facts', async t => {
  const rateLimits = { five_hour: { utilization: 4, resets_at: '2026-11-20T05:00:00+00:00' },
    limits: [{ kind: 'session', group: 'session', percent: 4, resets_at: null, severity: 'normal',
      is_active: true, scope: null }] };
  const reply = { session: { total_cost_usd: 1.5, model_usage: {} }, subscription_type: 'max',
    rate_limits_available: true, rate_limits: rateLimits, behaviors: { day: {} } };
  const h = await harness(t, { query: args => new FakeQuery(args, { usage: async () => reply }) });
  await h.bridge.handle({ v: 1, id: 'usage', op: 'usage' });
  const q = h.queries[0];
  assert.deepEqual(q.received, []);
  assert.deepEqual(q.controlCalls, [{ method: 'usage', options: { skipBehaviors: true } }]);
  assert.deepEqual(q.args.options.allowedTools, []);
  assert.deepEqual(q.args.options.tools, []);
  assert.equal(q.args.options.mcpServers, undefined);
  assert.equal(q.closed, true);
  assert.deepEqual(h.frames, [{ v: 1, id: 'usage', type: 'usage', usage: {
    subscription_type: 'max', rate_limits_available: true, rate_limits: rateLimits } }]);
  assert.deepEqual(await readdir(h.workdir), []);
});

test('plan usage failures are authored and close the actor', async t => {
  for (const [controls, message] of [
    [{}, 'Claude Code SDK operation failed'],
    [{ usage: async () => null }, 'Invalid SDK plan usage'],
  ]) {
    const h = await harness(t, { query: args => new FakeQuery(args, controls) });
    await h.bridge.handle({ v: 1, id: 'usage', op: 'usage' });
    assert.deepEqual(h.frames, [{ v: 1, id: 'usage', type: 'error', message }]);
    assert.equal(h.queries[0].closed, true);
    assert.deepEqual(h.queries[0].received, []);
    assert.deepEqual(await readdir(h.workdir), []);
  }
  const h = await harness(t, { query: args => {
    const q = new FakeQuery(args);
    q.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET = undefined;
    return q;
  } });
  await h.bridge.handle({ v: 1, id: 'usage', op: 'usage' });
  assert.deepEqual(h.frames, [{ v: 1, id: 'usage', type: 'error',
    message: 'Claude Agent SDK cannot report plan usage' }]);
});

const catalogModels = selectors => selectors.map(value => ({
  value, displayName: value, description: 'sdk', resolvedModel: 'same-resolved-model',
}));
const contextCalls = selectors => selectors.flatMap(model => [
  { method: 'setModel', model },
  { method: 'getContextUsage', model, options: { detail: 'summary' } },
]);
function deferred() {
  let resolve;
  const promise = new Promise(done => { resolve = done; });
  return { promise, resolve };
}

function finalCatalog(h) {
  assert.deepEqual(h.frames.map(frame => frame.type), ['catalog_ready', 'catalog']);
  const [ready, final] = h.frames;
  assert.deepEqual(ready, { v: 1, id: final.id, type: 'catalog_ready',
    models: final.models.map(({ contextWindow, ...model }) => model),
  });
  assert.notEqual(ready.models, final.models, 'ready metadata must be a separate snapshot');
  for (let i = 0; i < ready.models.length; i++) assert.notEqual(ready.models[i], final.models[i]);
  return final;
}

function fakeClock(t) {
  let now = 0;
  t.mock.timers.enable({ apis: ['setTimeout'] });
  t.mock.method(performance, 'now', () => now);
  return {
    get now() { return now; },
    tick(ms) { now += ms; t.mock.timers.tick(ms); },
    elapseWithoutTimers(ms) { now += ms; },
  };
}

test('catalog discovers exact selector raw capacities without prompts or tools and reaps its actor', async t => {
  const selectors = ['default', 'sonnet', 'sonnet[1m]'];
  const models = catalogModels(selectors).map(model => ({ ...model, contextWindow: 42 }));
  const original = structuredClone(models);
  const capacities = new Map([['default', 200000], ['sonnet', 256000], ['sonnet[1m]', 1000000]]);
  let child;
  const h = await harness(t, { query: args => {
    const q = new FakeQuery(args, { models,
      getContextUsage: model => ({ rawMaxTokens: capacities.get(model), maxTokens: 123456 }),
    });
    child = args.options.spawnClaudeCodeProcess({ command: process.execPath,
      args: ['-e', 'setInterval(() => {}, 10000)'], cwd: args.options.cwd,
      env: { PATH: process.env.PATH } });
    const close = q.close.bind(q);
    q.close = () => {
      assert.equal(child.signalCode, 'SIGKILL', 'native actor must be reaped before SDK closure');
      close();
    };
    return q;
  } });
  await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
  const q = h.queries[0];
  await q.inputPump;
  assert.deepEqual(q.controlCalls, [{ method: 'supportedModels' }, ...contextCalls(selectors)]);
  const catalog = finalCatalog(h);
  assert.deepEqual(catalog, { v: 1, id: 'catalog', type: 'catalog', models: models.map(model => ({
    ...model, contextWindow: capacities.get(model.value),
  })) });
  assert.deepEqual(models, original, 'SDK metadata must not be mutated');
  assert.notEqual(catalog.models, models);
  for (let i = 0; i < models.length; i++) assert.notEqual(catalog.models[i], models[i]);
  assert.deepEqual(q.received, []);
  assert.deepEqual(q.args.options.tools, []);
  assert.deepEqual(q.args.options.allowedTools, []);
  assert.equal(q.args.options.mcpServers, undefined);
  assert.equal(child.signalCode, 'SIGKILL');
  assert.equal(q.closed, true);
  assert.equal(h.bridge.run, null);
  assert.deepEqual(await readdir(h.workdir), []);
});

test('catalog preserves models and successful observations around per-selector control failures', async t => {
  const selectors = ['first', 'set-fails', 'usage-fails', 'last'];
  const models = catalogModels(selectors).map(model => ({ ...model, contextWindow: 999 }));
  const original = structuredClone(models);
  const h = await harness(t, { query: args => new FakeQuery(args, { models,
    setModel: model => { if (model === 'set-fails') throw new Error('private setModel error'); },
    getContextUsage: model => {
      if (model === 'usage-fails') throw new Error('private context error');
      return { rawMaxTokens: model === 'first' ? 200000 : 1000000, maxTokens: 1000 };
    },
  }) });
  await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
  const returned = finalCatalog(h).models;
  assert.deepEqual(returned.map(model => model.value), selectors);
  assert.equal(returned[0].contextWindow, 200000);
  assert.equal(Object.hasOwn(returned[1], 'contextWindow'), false);
  assert.equal(Object.hasOwn(returned[2], 'contextWindow'), false);
  assert.equal(returned[3].contextWindow, 1000000);
  assert.deepEqual(h.queries[0].controlCalls, [
    { method: 'supportedModels' }, ...contextCalls(['first']),
    { method: 'setModel', model: 'set-fails' }, ...contextCalls(['usage-fails', 'last']),
  ]);
  assert.deepEqual(models, original);
  assert.deepEqual(h.frames.map(frame => frame.type), ['catalog_ready', 'catalog']);
  assert.equal(JSON.stringify(h.frames).includes('private'), false);
  assert.equal(h.queries[0].closed, true);
  assert.deepEqual(await readdir(h.workdir), []);
});

test('catalog accepts only positive safe-integer rawMaxTokens and never falls back to maxTokens', async t => {
  const invalid = [undefined, null, 0, -1, 1.5, '200000', Number.MAX_SAFE_INTEGER + 1,
    Infinity, -Infinity, NaN, true, {}];
  const cases = invalid.map((rawMaxTokens, index) => [String(index), { rawMaxTokens, maxTokens: 200000 }]);
  cases.push(['missing-response', undefined], ['null-response', null],
    ['minimum', { rawMaxTokens: 1, maxTokens: 90000 }],
    ['maximum', { rawMaxTokens: Number.MAX_SAFE_INTEGER, maxTokens: 90000 }]);
  const models = catalogModels(cases.map(([selector]) => selector))
    .map(model => ({ ...model, contextWindow: 777 }));
  const original = structuredClone(models);
  const replies = new Map(cases);
  const h = await harness(t, { query: args => new FakeQuery(args, { models,
    getContextUsage: model => replies.get(model),
  }) });
  await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
  const returned = finalCatalog(h).models;
  assert.deepEqual(returned.map(model => model.value), models.map(model => model.value));
  for (const model of returned.slice(0, -2)) {
    assert.equal(Object.hasOwn(model, 'contextWindow'), false, model.value);
  }
  assert.equal(returned.at(-2).contextWindow, 1);
  assert.equal(returned.at(-1).contextWindow, Number.MAX_SAFE_INTEGER);
  assert.deepEqual(models, original);
  assert.deepEqual(h.queries[0].controlCalls,
    [{ method: 'supportedModels' }, ...contextCalls(models.map(model => model.value))]);
  assert.equal(h.queries[0].closed, true);
  assert.deepEqual(await readdir(h.workdir), []);
});

test('zero discovery budget skips all context controls and strips stale capacities', async t => {
  const models = catalogModels(['default', 'sonnet[1m]']).map(model => ({ ...model, contextWindow: 123 }));
  const h = await harness(t, { contextDiscoveryMs: 0,
    query: args => new FakeQuery(args, { models }),
  });
  await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
  assert.deepEqual(finalCatalog(h).models, catalogModels(['default', 'sonnet[1m]']));
  assert.deepEqual(h.queries[0].controlCalls, [{ method: 'supportedModels' }]);
  assert.deepEqual(h.queries[0].received, []);
  assert.equal(h.queries[0].closed, true);
  assert.deepEqual(await readdir(h.workdir), []);
});

for (const missing of [['setModel'], ['getContextUsage'], ['setModel', 'getContextUsage']]) {
  test(`catalog retains models without capacities when SDK lacks ${missing.join(' and ')}`, async t => {
    const models = catalogModels(['default', 'sonnet[1m]']).map(model => ({ ...model, contextWindow: 123 }));
    const original = structuredClone(models);
    const h = await harness(t, { query: args => {
      const q = new FakeQuery(args, { models });
      for (const method of missing) q[method] = undefined;
      return q;
    } });
    await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
    assert.deepEqual(finalCatalog(h).models, catalogModels(['default', 'sonnet[1m]']));
    assert.deepEqual(models, original);
    assert.deepEqual(h.queries[0].controlCalls, [{ method: 'supportedModels' }]);
    assert.deepEqual(h.queries[0].received, []);
    assert.equal(h.queries[0].closed, true);
    assert.deepEqual(await readdir(h.workdir), []);
  });
}

test('catalog shares one discovery deadline across selectors and checks it after controls resolve', async t => {
  let now = 0;
  t.mock.method(performance, 'now', () => now);
  const selectors = ['first', 'second', 'expired', 'unvisited'];
  const h = await harness(t, { contextDiscoveryMs: 100,
    query: args => new FakeQuery(args, { models: catalogModels(selectors),
      setModel: model => { if (model === 'expired') now = 101; },
      getContextUsage: model => {
        now = model === 'first' ? 40 : 80;
        return { rawMaxTokens: model === 'first' ? 200000 : 1000000 };
      },
    }),
  });
  await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
  assert.deepEqual(finalCatalog(h).models, catalogModels(selectors).map((model, index) => ({
    ...model, ...(index < 2 ? { contextWindow: index === 0 ? 200000 : 1000000 } : {}),
  })));
  assert.deepEqual(h.queries[0].controlCalls, [
    { method: 'supportedModels' }, ...contextCalls(['first', 'second']),
    { method: 'setModel', model: 'expired' },
  ]);
  assert.equal(h.queries[0].closed, true);
  assert.deepEqual(await readdir(h.workdir), []);
});

for (const blocked of ['setModel', 'getContextUsage']) {
  test(`catalog timeout preserves completed prefix and ignores late ${blocked} resolution`, { timeout: 2000 }, async t => {
    const gate = deferred();
    const selectors = ['first', 'blocked', 'unvisited'];
    const h = await harness(t, { contextDiscoveryMs: 100,
      query: args => new FakeQuery(args, { models: catalogModels(selectors),
        setModel: model => model === 'blocked' && blocked === 'setModel' ? gate.promise : undefined,
        getContextUsage: model => model === 'blocked' && blocked === 'getContextUsage'
          ? gate.promise : { rawMaxTokens: 200000 },
      }),
    });
    const pending = h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
    await waitFor(() => h.queries[0]?.controlCalls.some(call => call.method === blocked && call.model === 'blocked'));
    await pending;
    const q = h.queries[0];
    const frame = finalCatalog(h);
    const readySnapshot = structuredClone(h.frames[0]);
    assert.deepEqual(frame.models, catalogModels(selectors).map((model, index) => ({
      ...model, ...(index === 0 ? { contextWindow: 200000 } : {}),
    })));
    const calls = [{ method: 'supportedModels' }, ...contextCalls(['first']),
      { method: 'setModel', model: 'blocked' },
      ...(blocked === 'getContextUsage'
        ? [{ method: 'getContextUsage', model: 'blocked', options: { detail: 'summary' } }] : []),
    ];
    assert.deepEqual(q.controlCalls, calls);
    assert.equal(q.closed, true);
    assert.deepEqual(q.received, []);
    assert.equal(h.bridge.run, null);
    assert.deepEqual(await readdir(h.workdir), []);
    const snapshot = structuredClone(frame);
    gate.resolve({ rawMaxTokens: 1000000 });
    await sleep(0);
    assert.deepEqual(q.controlCalls, calls, 'late completion cannot issue another control');
    assert.deepEqual(frame, snapshot, 'published catalog cannot gain a late capacity');
    assert.deepEqual(h.frames, [readySnapshot, snapshot]);
  });

  test(`closing during context discovery cancels pending ${blocked} without late success or controls`, { timeout: 2000 }, async t => {
    const gate = deferred();
    const models = catalogModels(['blocked', 'unvisited']);
    const h = await harness(t, { contextDiscoveryMs: 10000,
      query: args => new FakeQuery(args, { models,
        setModel: model => model === 'blocked' && blocked === 'setModel' ? gate.promise : undefined,
        getContextUsage: () => gate.promise,
      }),
    });
    const pending = h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
    await waitFor(() => h.queries[0]?.controlCalls.some(call => call.method === blocked));
    await h.bridge.close();
    await pending;
    const q = h.queries[0];
    const calls = structuredClone(q.controlCalls);
    const frames = structuredClone(h.frames);
    assert.equal(q.closed, true);
    assert.deepEqual(q.received, []);
    assert.equal(h.frames.some(frame => frame.type === 'catalog'), false);
    assert.deepEqual(h.frames, [{ v: 1, id: 'catalog', type: 'catalog_ready', models }]);
    assert.deepEqual(await readdir(h.workdir), []);
    gate.resolve({ rawMaxTokens: 1000000 });
    await sleep(0);
    assert.deepEqual(q.controlCalls, calls);
    assert.deepEqual(h.frames, frames);
    assert.deepEqual(models, catalogModels(['blocked', 'unvisited']));
  });
}

test('unmodified default discovery budget publishes partial catalog and closes at exactly 5000ms', { timeout: 2000 }, async t => {
  const clock = fakeClock(t);
  const gate = deferred();
  const blocked = deferred();
  const selectors = ['first', 'blocked', 'unvisited'];
  let closedAt;
  let publishedAt;
  const h = await harness(t, { query: args => {
    const q = new FakeQuery(args, { models: catalogModels(selectors),
      getContextUsage: model => {
        if (model === 'blocked') { blocked.resolve(); return gate.promise; }
        return { rawMaxTokens: 200000 };
      },
    });
    const close = q.close.bind(q);
    q.close = () => { closedAt = clock.now; close(); };
    return q;
  } });
  const emit = h.bridge.emit;
  h.bridge.emit = frame => {
    if (frame.type === 'catalog') publishedAt = clock.now;
    return emit(frame);
  };
  let settled = false;
  const pending = h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' })
    .then(() => { settled = true; });
  await blocked.promise;
  const q = h.queries[0];
  const readySnapshot = structuredClone(h.frames[0]);
  assert.deepEqual(readySnapshot, { v: 1, id: 'catalog', type: 'catalog_ready', models: catalogModels(selectors) });
  clock.tick(4999);
  await turn();
  assert.equal(settled, false);
  assert.equal(q.closed, false);
  assert.deepEqual(h.frames, [readySnapshot]);
  clock.tick(1);
  await turn();
  assert.equal(q.closed, true, 'the default timer must expire at 5000ms, not 50000ms');
  assert.equal(closedAt, 5000);
  await pending;
  assert.equal(publishedAt, 5000);
  const catalog = finalCatalog(h);
  assert.deepEqual(catalog.models, catalogModels(selectors).map((model, index) => ({
    ...model, ...(index === 0 ? { contextWindow: 200000 } : {}),
  })));
  const calls = [{ method: 'supportedModels' }, ...contextCalls(['first', 'blocked'])];
  assert.deepEqual(q.controlCalls, calls);
  assert.deepEqual(q.received, []);
  assert.deepEqual(await readdir(h.workdir), []);
  const snapshot = structuredClone(h.frames);
  gate.resolve({ rawMaxTokens: 1000000 });
  await turn();
  assert.deepEqual(q.controlCalls, calls);
  assert.deepEqual(h.frames, snapshot);
});

for (const elapsed of [5000, 5001]) {
  test(`summary resolving at ${elapsed}ms is expired even before the deadline timer fires`, async t => {
    const clock = fakeClock(t);
    const selectors = ['expired-summary', 'unvisited'];
    const h = await harness(t, { query: args => new FakeQuery(args, { models: catalogModels(selectors),
      getContextUsage: () => {
        // Deliberately advance only performance.now(), not the fake timer queue.
        clock.elapseWithoutTimers(elapsed);
        return { rawMaxTokens: 1000000, maxTokens: 200000 };
      },
    }) });
    await h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' });
    assert.deepEqual(finalCatalog(h).models, catalogModels(selectors),
      'the completed but expired summary must not contribute capacity');
    assert.deepEqual(h.queries[0].controlCalls,
      [{ method: 'supportedModels' }, ...contextCalls(['expired-summary'])]);
    assert.equal(clock.now, elapsed);
    assert.equal(h.queries[0].closed, true);
    assert.deepEqual(h.queries[0].received, []);
    assert.deepEqual(await readdir(h.workdir), []);
  });
}

test('slow supportedModels publishes immutable readiness before optional controls outlive the outer deadline', { timeout: 2000 }, async t => {
  const clock = fakeClock(t);
  const created = deferred();
  const readySent = deferred();
  const firstSummary = deferred();
  const blocked = deferred();
  const gate = deferred();
  const selectors = ['default', 'sonnet', 'sonnet[1m]'];
  const models = catalogModels(selectors).map(model => ({ ...model, contextWindow: 42 }));
  const original = structuredClone(models);
  const h = await harness(t, { query: args => {
    const delayedModels = new Promise(resolve => { setTimeout(() => resolve(models), 26000); });
    const q = new FakeQuery(args, { models: delayedModels,
      setModel: model => {
        if (model === 'sonnet') { blocked.resolve(); return gate.promise; }
      },
      getContextUsage: () => firstSummary.promise,
    });
    created.resolve(q);
    return q;
  } });
  const emit = h.bridge.emit;
  h.bridge.emit = frame => {
    const emitted = emit(frame);
    if (frame.type === 'catalog_ready') {
      assert.equal(clock.now, 26000);
      assert.deepEqual(h.queries[0].controlCalls, [{ method: 'supportedModels' }],
        'readiness must be emitted before any optional discovery control');
      readySent.resolve(frame);
    }
    return emitted;
  };
  let settled = false;
  const pending = h.bridge.handle({ v: 1, id: 'catalog', op: 'catalog' })
    .then(() => { settled = true; });
  const q = await created.promise;
  clock.tick(25999);
  await turn();
  assert.deepEqual(h.frames, []);
  assert.equal(settled, false);
  clock.tick(1);
  const ready = await readySent.promise;
  const readySnapshot = structuredClone(ready);
  assert.deepEqual(ready, { v: 1, id: 'catalog', type: 'catalog_ready', models: catalogModels(selectors) });
  firstSummary.resolve({ rawMaxTokens: 200000 });
  await blocked.promise;
  assert.deepEqual(ready, readySnapshot, 'a completed observation must not enrich the ready frame by reference');
  assert.deepEqual(models, original);
  clock.tick(4000);
  await turn();
  assert.equal(clock.now, 30000);
  assert.equal(settled, false, 'optional discovery is still pending at the outer catalog deadline');
  assert.equal(q.closed, false);
  assert.deepEqual(h.frames, [readySnapshot], 'the complete selector list is already available to the caller');
  clock.tick(1000);
  await turn();
  assert.equal(q.closed, true);
  await pending;
  assert.equal(clock.now, 31000);
  assert.deepEqual(finalCatalog(h).models, catalogModels(selectors).map((model, index) => ({
    ...model, ...(index === 0 ? { contextWindow: 200000 } : {}),
  })));
  assert.deepEqual(ready, readySnapshot);
  const calls = [{ method: 'supportedModels' }, ...contextCalls(['default']),
    { method: 'setModel', model: 'sonnet' }];
  assert.deepEqual(q.controlCalls, calls);
  assert.deepEqual(q.received, []);
  assert.deepEqual(await readdir(h.workdir), []);
  const snapshot = structuredClone(h.frames);
  gate.resolve();
  await turn();
  assert.deepEqual(q.controlCalls, calls);
  assert.deepEqual(h.frames, snapshot);
});

test('SDK options isolate tools/settings while preserving native auth and the full system prompt', async t => {
  const h = await harness(t);
  const q = await start(h);
  const options = q.args.options;
  assert.deepEqual(options.tools, []);
  assert.deepEqual(options.settingSources, []);
  assert.deepEqual(options.plugins, []);
  assert.deepEqual(options.skills, []);
  assert.equal(options.strictMcpConfig, true);
  assert.equal(options.permissionMode, 'dontAsk');
  assert.equal(options.pathToClaudeCodeExecutable, '/native/claude');
  assert.equal(options.env.CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC, undefined);
  assert.equal(options.persistSession, false);
  assert.equal(options.systemPrompt, config.system);
  assert.equal(options.verbatimPrompts, true);
  assert.equal(options.env.HOME, '/native-home');
  assert.equal(options.env.CLAUDE_CONFIG_DIR, undefined);
  assert.ok(options.env.XDG_CACHE_HOME.startsWith(h.workdir + '/'));
  assert.ok(options.env.CLAUDE_CODE_DEBUG_LOGS_DIR.startsWith(h.workdir + '/'));
  assert.equal(options.env.OTEL_LOG_RAW_API_BODIES, '0');
  assert.equal(options.env.CLAUDE_AGENT_SDK_CLIENT_APP, 'bruh/claude-code-sdk');
  assert.equal(options.env.MAX_MCP_OUTPUT_TOKENS, '33554432');
  assert.equal(options.env.DISABLE_AUTO_COMPACT, '1');
  assert.equal(options.env.ENABLE_CLAUDEAI_MCP_SERVERS, '0');
  assert.ok(options.cwd.startsWith(h.workdir + '/'));
  assert.deepEqual(options.allowedTools, ['mcp__bruh__t_a', 'mcp__bruh__t_b']);
  const client = await mcpClient(options.mcpServers.bruh);
  const listed = await client.request('tools/list', {});
  assert.deepEqual(listed.result.tools[0].inputSchema, config.tools[0].parameters);
  assert.deepEqual(listed.result.tools[0]._meta, { 'anthropic/maxResultSizeChars': 500000 });
});

test('tool choice none withholds all tools', async t => {
  const h = await harness(t);
  const q = await start(h, { ...config, tool_choice: 'none' });
  assert.equal(q.args.options.mcpServers, undefined);
  assert.deepEqual(q.args.options.allowedTools, []);
});

test('parallel calls yield once; bruh results resume the same query, paired by ID in reverse order', async t => {
  const h = await harness(t);
  const q = await start(h);
  const client = await mcpClient(q.args.options.mcpServers.bruh);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a'), use('toolu_b', 't_b')], 'tool_use'));
  await waitFor(() => h.frames.some(frame => frame.type === 'boundary'));
  assert.equal(h.frames.at(-1).kind, 'tools');
  assert.equal(q.closed, false);
  const a = client.call('t_a', 'toolu_a');
  const b = client.call('t_b', 'toolu_b');
  await h.bridge.handle({ v: 1, id: 'next', op: 'continue', messages: resultMessage([
    result('toolu_b', 'B', true), result('toolu_a', 'A'),
  ]) });
  assert.equal((await a).result.content[0].text, 'A');
  assert.deepEqual((await b).result, { content: [{ type: 'text', text: 'B' }], isError: true });
  assert.equal(h.queries.length, 1);
  // A completed wrapper may be queued behind the early tool boundary.
  q.push({ type: 'assistant', message: { id: 'msg_tools', content: [use('toolu_a', 't_a')] } });
  sendEvents(q, answer('msg_final'));
  await waitFor(() => h.frames.some(frame => frame.id === 'next' && frame.event?.type === 'message_stop'));
  assert.equal(h.frames.filter(frame => frame.type === 'boundary').length, 1,
    'message_stop is not final success');
  q.push({ type: 'result', subtype: 'success', is_error: false,
    modelUsage: { 'test-model': { contextWindow: 200000 } } });
  await waitFor(() => h.frames.at(-1)?.kind === 'final');
  assert.equal(h.frames.at(-1).id, 'next');
  assert.deepEqual(h.frames.at(-1).context_windows, { 'test-model': 200000 });
  assert.equal(h.frames.at(-1).reusable, true);
  assert.equal(q.closed, false);
  assert.equal(h.frames.find(frame => frame.event?.content_block?.type === 'tool_use')
    .event.content_block.name, 't_a');
  await h.bridge.close();
  assert.equal(q.closed, true);
  assert.deepEqual(await readdir(h.workdir), []);
});

async function finishAnswer(h, q, id) {
  sendEvents(q, answer(id));
  q.push({ type: 'result', subtype: 'success', is_error: false });
  await waitFor(() => h.bridge.run?.phase === 'idle' && h.frames.at(-1)?.kind === 'final');
  assert.equal(h.frames.at(-1).reusable, true);
}

test('final answers retain the same SDK query across user turns and subsequent tool calls', async t => {
  const h = await harness(t);
  const q = await start(h);
  await finishAnswer(h, q, 'first');
  const run = h.bridge.run;
  await h.bridge.handle({ v: 1, id: 'probe', op: 'probe' });
  assert.deepEqual(h.frames.at(-1), { v: 1, id: 'probe', type: 'ready', kind: 'final', pending: [] });
  assert.equal(run.id, 'start');
  assert.equal(q.received.length, 1);
  assert.equal(q.closed, false);
  const followup = [{ role: 'user', content: [
    { type: 'text', text: '/literal @followup' },
    { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'AA==' } },
  ] }];
  await h.bridge.handle({ v: 1, id: 'second', op: 'continue', messages: followup });
  assert.deepEqual(q.received[1].message.content, followup[0].content);
  q.push({ type: 'assistant', message: { id: 'first', content: [{ type: 'text', text: 'answer' }] } });
  await finishAnswer(h, q, 'second');
  assert.equal(h.frames.at(-1).id, 'second');
  await h.bridge.handle({ v: 1, id: 'third', op: 'continue', messages: prompt });
  const client = await mcpClient(q.args.options.mcpServers.bruh);
  sendEvents(q, messageEvents('third', [use('toolu_c', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  assert.equal(h.frames.at(-1).id, 'third');
  const reply = client.call('t_a', 'toolu_c');
  await h.bridge.handle({ v: 1, id: 'fourth', op: 'continue',
    messages: resultMessage([result('toolu_c', 'C')]) });
  assert.equal((await reply).result.content[0].text, 'C');
  await finishAnswer(h, q, 'fourth');
  assert.equal(h.frames.at(-1).id, 'fourth');
  assert.equal(h.queries.length, 1);
  assert.equal(h.bridge.run, run);
  assert.equal(q.received.length, 3);
  assert.ok(!h.frames.some(frame => frame.type === 'error'));
  await h.bridge.close();
  assert.equal(q.closed, true);
  assert.deepEqual(await readdir(h.workdir), []);
});

test('idle continuation rejects missing prompts, assistant messages and stale tool results without input', async t => {
  const h = await harness(t);
  const q = await start(h);
  await finishAnswer(h, q, 'first');
  const invalid = [[], [{ role: 'assistant', content: [{ type: 'text', text: 'bad' }] }],
    resultMessage([result('stale', 'bad')])];
  for (const [index, messages] of invalid.entries()) {
    await assert.rejects(h.bridge.handle({ v: 1, id: `bad${index}`, op: 'continue', messages }));
    assert.equal(h.bridge.run.phase, 'idle');
    assert.equal(h.bridge.run.id, 'start');
    assert.equal(q.received.length, 1);
  }
});

test('idle probes do not refresh the bounded runtime lifetime', async t => {
  const h = await harness(t, { idleMs: 1000 });
  const q = await start(h);
  await finishAnswer(h, q, 'first');
  const run = h.bridge.run;
  const clock = fakeClock(t);
  h.bridge.arm(run);
  const timer = run.timer;
  clock.tick(999);
  await h.bridge.handle({ v: 1, id: 'probe', op: 'probe' });
  assert.equal(run.timer, timer);
  clock.tick(1);
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.equal(h.frames.at(-1).id, 'start');
  assert.match(h.frames.at(-1).message, /expired/);
  assert.equal(q.closed, true);
  assert.deepEqual(await readdir(h.workdir), []);
});

test('health probes reserve the final command slot for continuation at idle and tool boundaries', async t => {
  for (const phase of ['idle', 'parked']) {
    for (const remaining of [1, 2]) {
      const h = await harness(t);
      const q = await start(h);
      if (phase === 'idle') {
        await finishAnswer(h, q, 'first');
      } else {
        sendEvents(q, messageEvents('first', [use('toolu_a', 't_a')], 'tool_use'));
        await waitFor(() => h.frames.at(-1)?.kind === 'tools');
      }
      while (h.bridge.ids.size < 4096 - remaining) h.bridge.ids.add(`used-${h.bridge.ids.size}`);
      if (remaining === 1) {
        await assert.rejects(h.bridge.handle({ v: 1, id: 'probe', op: 'probe' }), /continuation capacity/);
        assert.equal(q.received.length, 1);
        assert.ok(!h.frames.some(frame => frame.type === 'ready'));
        await h.bridge.reject({ id: 'probe' }, new Error('exhausted'));
        assert.equal(q.closed, true);
        assert.deepEqual(await readdir(h.workdir), []);
      } else {
        await h.bridge.handle({ v: 1, id: 'probe', op: 'probe' });
        assert.equal(h.frames.at(-1).type, 'ready');
        const messages = phase === 'idle' ? prompt : resultMessage([result('toolu_a', 'A')]);
        await h.bridge.handle({ v: 1, id: 'last', op: 'continue', messages });
        if (phase === 'parked') {
          const reply = await h.bridge.toolCall(h.bridge.run, 't_a', 'toolu_a');
          assert.equal(reply.content[0].text, 'A');
        }
        assert.equal(h.bridge.run.id, 'last');
        assert.equal(h.bridge.run.phase, 'generating');
        assert.equal(h.bridge.ids.size, 4096);
        await finishAnswer(h, q, 'last');
        await assert.rejects(h.bridge.handle({ v: 1, id: 'exhausted', op: 'probe' }), /request limit/);
      }
    }
  }
});

test('SDK cannot start inference while idle without a new user prompt', async t => {
  const h = await harness(t);
  const q = await start(h);
  await finishAnswer(h, q, 'first');
  sendEvents(q, answer('unrequested'));
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.equal(q.closed, true);
  assert.equal(h.frames.filter(frame => frame.event?.type === 'message_start').length, 1);
  assert.equal(q.received.length, 1);
});

test('results arriving before the SDK handler are queued and images survive', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  await h.bridge.handle({ v: 1, id: 'next', op: 'continue', messages: resultMessage([
    result('toolu_a', [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'AA==' } }]),
  ]) });
  const client = await mcpClient(q.args.options.mcpServers.bruh);
  const reply = await client.call('t_a', 'toolu_a');
  assert.deepEqual(reply.result.content, [{ type: 'image', data: 'AA==', mimeType: 'image/png' }]);
});

test('steering is written before MCP results unblock the SDK', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  const promise = h.bridge.toolCall(h.bridge.run, 't_a', 'toolu_a');
  await h.bridge.handle({ v: 1, id: 'next', op: 'continue', messages: resultMessage([
    result('toolu_a', 'A'), { type: 'text', text: '/not-a-command @not-a-file' },
  ]) });
  await promise;
  assert.equal(q.received.at(-1).message.content[0].text, '/not-a-command @not-a-file');
  assert.equal(q.received.at(-1).client_composed, true);
});

test('unknown/duplicate/incomplete continuation results fail before resuming', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a'), use('toolu_b', 't_b')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  await assert.rejects(h.bridge.handle({ v: 1, id: 'bad1', op: 'continue', messages: resultMessage([result('unknown', 'x')]) }), /Unknown/);
  await assert.rejects(h.bridge.handle({ v: 1, id: 'bad2', op: 'continue', messages: resultMessage([result('toolu_a', 'x'), result('toolu_a', 'y')]) }), /duplicate/);
  await assert.rejects(h.bridge.handle({ v: 1, id: 'bad3', op: 'continue', messages: resultMessage([result('toolu_a', 'x')]) }), /Incomplete/);
  assert.equal(h.bridge.run.phase, 'parked');
});

test('raw failed-tool images fail closed before any continuation callback unblocks', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  let settled = false;
  const pending = h.bridge.toolCall(h.bridge.run, 't_a', 'toolu_a').then(reply => { settled = true; return reply; });
  await assert.rejects(h.bridge.handle({ v: 1, id: 'lossy', op: 'continue', messages: resultMessage([
    result('toolu_a', [{ type: 'text', text: 'failure' },
      { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'AA==' } }], true),
  ]) }), /adjacent user blocks/);
  assert.equal(settled, false);
  assert.equal(h.bridge.run.phase, 'parked');
  await h.bridge.close();
  await pending;
});

test('MCP missing metadata fails the runtime rather than guessing tool call order', async t => {
  const h = await harness(t);
  const q = await start(h);
  const client = await mcpClient(q.args.options.mcpServers.bruh);
  await client.call('t_a');
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.match(h.frames.at(-1).message, /tool-use ID/);
  assert.equal(q.closed, true);
});

test('duplicate SDK tool dispatch fails closed', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  const first = h.bridge.toolCall(h.bridge.run, 't_a', 'toolu_a');
  await h.bridge.toolCall(h.bridge.run, 't_a', 'toolu_a');
  assert.equal((await first).isError, true);
  assert.equal(q.closed, true);
  assert.match(h.frames.at(-1).message, /duplicate/);
});

test('assistant errors retain only the pinned SDK category and close the actor', async t => {
  for (const category of [
    'oauth_org_not_allowed', 'account_on_hold', 'verification_required',
    'billing_error', 'rate_limit', 'overloaded', 'invalid_request', 'model_not_found', 'server_error',
    'unknown', 'max_output_tokens', 'cloud_credential_error',
  ]) {
    const h = await harness(t);
    const q = await start(h);
    q.push({ type: 'assistant', error: category, request_id: 'SECRET REQUEST ID',
      message: { id: 'synthetic-error', content: [{ type: 'text', text: 'SECRET PROMPT TOKEN=private' }] } });
    await waitFor(() => h.frames.at(-1)?.type === 'error');
    assert.deepEqual(h.frames, [{ v: 1, id: 'start', type: 'error',
      message: `Claude Code reported an assistant error (error=${category})` }]);
    assert.equal(q.closed, true);
    assert.equal(h.bridge.run, null);
    assert.deepEqual(await readdir(h.workdir), []);
  }
});

test('expired login gives reauthentication guidance without bridge retries or leaking account paths', async t => {
  for (const configDir of [undefined, '/SECRET/account-config']) {
    const h = await harness(t, { env: { ...(configDir ? { CLAUDE_CONFIG_DIR: configDir } : {}) } });
    const q = await start(h);
    q.push({ type: 'assistant', error: 'authentication_failed',
      message: { content: [{ type: 'text', text: 'SECRET OAuth token has expired' }] } });
    await waitFor(() => h.frames.at(-1)?.type === 'error');
    assert.deepEqual(h.frames, [{ v: 1, id: 'start', type: 'error',
      message: 'Claude Code reported an assistant error (error=authentication_failed).'
        + ' The Claude Code login is missing, invalid or expired. Run `claude auth login`'
        + ' (using this provider\'s CLAUDE_CONFIG_DIR if configured), then retry.' }]);
    assert.equal(h.queries.length, 1, 'authentication failure must not automatically retry');
    assert.equal(q.closed, true);
    assert.equal(h.bridge.run, null);
    assert.deepEqual(await readdir(h.workdir), []);

    await h.bridge.handle({ v: 1, id: 'retry', op: 'start', config, messages: prompt });
    const retry = h.queries[1];
    assert.notEqual(retry, q);
    sendEvents(retry, answer('after_login'));
    retry.push({ type: 'result', subtype: 'success', is_error: false });
    await waitFor(() => h.frames.at(-1)?.kind === 'final');
    assert.equal(h.frames.at(-1).id, 'retry');
    assert.equal(h.queries.length, 2);
  }
});

test('unrecognized assistant error categories cannot inject private diagnostics', async t => {
  for (const error of ['future_error', 'SECRET\nPROMPT TOKEN=private', true, 123,
    { category: 'rate_limit', secret: 'SECRET' }, ['rate_limit']]) {
    const h = await harness(t);
    const q = await start(h);
    q.push({ type: 'assistant', error });
    await waitFor(() => h.frames.at(-1)?.type === 'error');
    assert.deepEqual(h.frames, [{ v: 1, id: 'start', type: 'error',
      message: 'Claude Code reported an assistant error (error=unknown)' }]);
    assert.equal(q.closed, true);
  }
});

test('assistant error wrappers are not discarded as duplicate streamed messages', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, answer('msg_final'));
  q.push({ type: 'assistant', error: 'invalid_request',
    message: { id: 'msg_final', content: [{ type: 'text', text: 'SECRET' }] } });
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.equal(h.frames.at(-1).message,
    'Claude Code reported an assistant error (error=invalid_request)');
  assert.ok(!h.frames.some(frame => frame.type === 'boundary'));
  assert.ok(!JSON.stringify(h.frames).includes('SECRET'));
  assert.equal(q.closed, true);
});

test('final text followed by SDK failure is not a successful boundary and private diagnostics do not leak', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, answer('msg_final'));
  q.push({ type: 'result', subtype: 'error_during_execution', errors: ['SECRET PROMPT TOKEN=private'] });
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.ok(!h.frames.some(frame => frame.type === 'boundary'));
  assert.ok(!JSON.stringify(h.frames).includes('SECRET'));
});

test('SDK retries after visible output fail rather than duplicate output', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, answer('first').slice(0, 3));
  sendEvents(q, answer('retry'));
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.match(h.frames.at(-1).message, /retried/);
  assert.equal(h.frames.filter(frame => frame.event?.type === 'message_start').length, 1);
});

const thinkingOnly = (id, stopReason) => messageEvents(id, [
  { type: 'thinking', thinking: '', signature: 'sig' }, { type: 'text', text: ' \n' },
], stopReason).filter(event => event.delta?.type !== 'text_delta');

test('a response without visible text ends before the native nudge infers again', async t => {
  for (const stopReason of ['end_turn', 'stop_sequence']) {
    const h = await harness(t);
    const q = await start(h);
    const child = q.args.options.spawnClaudeCodeProcess({ command: process.execPath,
      args: ['-e', 'setInterval(() => {}, 10000)'], cwd: q.args.options.cwd,
      env: { PATH: process.env.PATH } });
    sendEvents(q, thinkingOnly('silent', stopReason));
    sendEvents(q, answer('nudged'));
    await waitFor(() => h.frames.at(-1)?.type === 'boundary');
    assert.deepEqual(h.frames.at(-1), { v: 1, id: 'start', type: 'boundary', kind: 'final',
      context_windows: {} });
    assert.equal(child.signalCode, 'SIGKILL');
    assert.equal(q.closed, true);
    assert.ok(!h.frames.some(frame => frame.type === 'error'));
    assert.equal(h.frames.filter(frame => frame.event?.type === 'message_start').length, 1);
    assert.equal(h.bridge.run, null);
  }
});

test('a refusal ends the response before the native classifier notice infers again', async t => {
  const details = { type: 'refusal', category: 'cyber', explanation: 'Cyber safeguards flagged this message.' };
  for (const blocks of [[use('toolu_cut', 't_a')], [{ type: 'text', text: '' }], []]) {
    const h = await harness(t);
    const q = await start(h);
    const child = q.args.options.spawnClaudeCodeProcess({ command: process.execPath,
      args: ['-e', 'setInterval(() => {}, 10000)'], cwd: q.args.options.cwd,
      env: { PATH: process.env.PATH } });
    const events = messageEvents('msg_refused', blocks, 'refusal');
    events.at(-2).delta.stop_details = details;
    sendEvents(q, events);
    sendEvents(q, answer('after_classifier_notice'));
    await waitFor(() => h.frames.at(-1)?.type === 'boundary');
    assert.deepEqual(h.frames.at(-1), { v: 1, id: 'start', type: 'boundary', kind: 'final',
      context_windows: {} });
    assert.deepEqual(h.frames.find(frame => frame.event?.type === 'message_delta').event.delta.stop_details,
      details);
    assert.equal(child.signalCode, 'SIGKILL');
    assert.equal(q.closed, true);
    assert.ok(!h.frames.some(frame => frame.type === 'error'));
    assert.equal(h.frames.filter(frame => frame.event?.type === 'message_start').length, 1);
    assert.equal(h.bridge.run, null);
  }
});

test('a streamed thinking block\'s CLI copy forwards its signature without duplicating the stream', async t => {
  const h = await harness(t);
  const q = await start(h);
  const [begin, open, ...rest] = messageEvents('msg_think', [{ type: 'thinking', thinking: '', signature: '' }], 'end_turn');
  q.push({ type: 'stream_event', event: begin });
  q.push({ type: 'stream_event', event: open });
  q.push({ type: 'stream_event', event: { type: 'content_block_delta', index: 0,
    delta: { type: 'thinking_delta', thinking: 'hm' } } });
  q.push({ type: 'assistant', message: { id: 'msg_think',
    content: [{ type: 'thinking', thinking: 'hm', signature: 'cli-sig' }, { type: 'text', text: 'ignored' }] } });
  for (const event of rest) q.push({ type: 'stream_event', event });
  await waitFor(() => h.frames.some(frame => frame.event?.type === 'message_stop'));
  assert.deepEqual(h.frames.filter(frame => frame.event?.type === 'assistant_thinking').map(frame => frame.event),
    [{ type: 'assistant_thinking', thinking: 'hm', signature: 'cli-sig' }]);
  assert.equal(h.frames.filter(frame => frame.event?.type === 'message_start').length, 1);
  assert.ok(!h.frames.some(frame => frame.type === 'error'));
});

test('a completed refusal wrapper keeps its stop details', async t => {
  const h = await harness(t);
  const q = await start(h);
  const details = { type: 'refusal', category: 'cyber', explanation: 'flagged' };
  q.push({ type: 'assistant', message: { id: 'msg_refused', content: [], stop_reason: 'refusal',
    stop_details: details, usage: { input_tokens: 1, output_tokens: 1 } } });
  await waitFor(() => h.frames.at(-1)?.type === 'boundary');
  assert.equal(h.frames.at(-1).kind, 'final');
  assert.deepEqual(h.frames.find(frame => frame.event?.type === 'message_delta').event.delta.stop_details,
    details);
});

test('a call to an unadvertised tool ends at its boundary before the CLI answers it itself', async t => {
  const h = await harness(t);
  const q = await start(h);
  const child = q.args.options.spawnClaudeCodeProcess({ command: process.execPath,
    args: ['-e', 'setInterval(() => {}, 10000)'], cwd: q.args.options.cwd,
    env: { PATH: process.env.PATH } });
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a'), use('toolu_old', 't_retired')], 'tool_use'));
  sendEvents(q, answer('after_native_missing_tool_error'));
  await waitFor(() => h.frames.at(-1)?.type === 'boundary');
  assert.deepEqual(h.frames.at(-1), { v: 1, id: 'start', type: 'boundary', kind: 'tools', reusable: false });
  assert.deepEqual(h.frames.filter(frame => frame.event?.type === 'content_block_start')
    .map(frame => frame.event.content_block.name), ['t_a', 't_retired']);
  assert.equal(child.signalCode, 'SIGKILL');
  assert.equal(q.closed, true);
  assert.ok(!h.frames.some(frame => frame.type === 'error'));
  assert.equal(h.frames.filter(frame => frame.event?.type === 'message_start').length, 1);
  assert.equal(h.bridge.run, null);
});

test('a call to a native CLI tool returns to bruh like any unadvertised one', async t => {
  const h = await harness(t);
  const q = await start(h);
  const child = q.args.options.spawnClaudeCodeProcess({ command: process.execPath,
    args: ['-e', 'setInterval(() => {}, 10000)'], cwd: q.args.options.cwd,
    env: { PATH: process.env.PATH } });
  const native = { type: 'tool_use', id: 'toolu_write', name: 'Write', input: {} };
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a'), native], 'tool_use'));
  sendEvents(q, answer('after_native_missing_tool_error'));
  await waitFor(() => h.frames.at(-1)?.type === 'boundary');
  assert.deepEqual(h.frames.at(-1), { v: 1, id: 'start', type: 'boundary', kind: 'tools', reusable: false });
  assert.deepEqual(h.frames.filter(frame => frame.event?.type === 'content_block_start')
    .map(frame => frame.event.content_block.name), ['t_a', 'Write']);
  assert.equal(child.signalCode, 'SIGKILL');
  assert.ok(!h.frames.some(frame => frame.type === 'error'));
  assert.equal(h.frames.filter(frame => frame.event?.type === 'message_start').length, 1);
});

test('malformed or tool-free calls to unadvertised tools still fail closed', async t => {
  for (const [cfg, name] of [[config, 'not a wire name'], [{ ...config, tools: [], tool_choice: 'none' }, 't_a'],
    [{ ...config, tools: [], tool_choice: 'none' }, 'Write']]) {
    const h = await harness(t);
    const q = await start(h, cfg);
    sendEvents(q, messageEvents('msg_tools', [use('toolu_a', name)], 'tool_use'));
    await waitFor(() => h.frames.at(-1)?.type === 'error');
    assert.match(h.frames.at(-1).message, /invalid tool call/);
  }
});

test('another attempt after a completed response names the stop that preceded it', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, thinkingOnly('truncated', 'max_tokens'));
  sendEvents(q, answer('recovery'));
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.equal(h.frames.at(-1).message,
    'SDK started another model response after a completed one (stop_reason=max_tokens)');
});

test('slow tool heartbeats are not subagent output', async t => {
  const h = await harness(t);
  const q = await start(h);
  const client = await mcpClient(q.args.options.mcpServers.bruh);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.some(frame => frame.type === 'boundary'));
  const a = client.call('t_a', 'toolu_a');
  q.push({ type: 'tool_progress', tool_use_id: 'toolu_a-heartbeat-0', tool_name: MCP_PREFIX + 't_a',
    parent_tool_use_id: 'toolu_a', elapsed_time_seconds: 30, heartbeat: true });
  await h.bridge.handle({ v: 1, id: 'next', op: 'continue',
    messages: resultMessage([result('toolu_a', 'A')]) });
  assert.equal((await a).result.content[0].text, 'A');
  sendEvents(q, answer('msg_final'));
  q.push({ type: 'result', subtype: 'success', is_error: false });
  await waitFor(() => h.frames.at(-1)?.kind === 'final');
  assert.ok(!h.frames.some(frame => frame.type === 'error'));
});

test('subagent output still fails closed', async t => {
  const h = await harness(t);
  const q = await start(h);
  q.push({ type: 'stream_event', event: { type: 'ping' }, parent_tool_use_id: 'toolu_a' });
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.match(h.frames.at(-1).message, /subagent/);
});

test('native or unknown tool activation in init fails closed', async t => {
  const h = await harness(t);
  const q = await start(h);
  q.push({ type: 'system', subtype: 'init', tools: ['Bash'] });
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.match(h.frames.at(-1).message, /unadvertised/);
});

test('closing a parked actor settles handlers, stops SDK, and removes private artifacts', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  const handler = h.bridge.toolCall(h.bridge.run, 't_a', 'toolu_a');
  await h.bridge.close();
  assert.equal((await handler).isError, true);
  assert.equal(q.closed, true);
  assert.deepEqual(await readdir(h.workdir), []);
});

test('cancellation reaps the owned CLI before SDK graceful close or MCP callback settlement', async t => {
  const h = await harness(t);
  const q = await start(h);
  const child = q.args.options.spawnClaudeCodeProcess({ command: process.execPath,
    args: ['-e', 'setInterval(() => {}, 10000)'], cwd: q.args.options.cwd,
    env: { PATH: process.env.PATH } });
  const close = q.close.bind(q);
  q.close = () => {
    assert.equal(child.signalCode, 'SIGKILL', 'SDK close cannot race a live native CLI');
    close();
  };
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  const pending = h.bridge.toolCall(h.bridge.run, 't_a', 'toolu_a').then(reply => {
    assert.equal(child.signalCode, 'SIGKILL');
    assert.equal(q.closed, true);
    return reply;
  });
  await h.bridge.close();
  assert.equal((await pending).isError, true);
  assert.deepEqual(await readdir(h.workdir), []);
});

test('parked runtimes have a bounded lifetime', async t => {
  const h = await harness(t, { idleMs: 30 });
  await start(h);
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.match(h.frames.at(-1).message, /expired/);
});

test('prompt queue shutdown rejects blocked acknowledgements', async () => {
  const queue = new PromptQueue();
  const pending = queue.push({ content: 'not consumed' });
  queue.close();
  await assert.rejects(pending, /closed/);
});

test('standalone MCP adapter preserves original schemas and refuses absent metadata', async () => {
  let calls = 0;
  const errors = [];
  const server = createToolServer([tool('t_a')], async () => {
    calls++;
    return { content: [{ type: 'text', text: 'unused' }] };
  }, async error => { errors.push(error.message); });
  const client = await mcpClient(server);
  const schema = (await client.request('tools/list', {})).result.tools[0].inputSchema;
  assert.deepEqual(schema, tool('t_a').parameters);
  const missing = await client.call('t_a');
  assert.ok(missing.error);
  assert.equal(calls, 0);
  assert.equal(errors.length, 1);
});

test('complete non-streaming SDK fallback is normalized to the same raw event protocol', async t => {
  const h = await harness(t);
  const q = await start(h);
  q.push({ type: 'assistant', message: { id: 'fallback', type: 'message', role: 'assistant',
    model: 'test-model', content: [{ type: 'thinking', thinking: 'thought', signature: 'sig' },
      { type: 'text', text: 'complete' }], stop_reason: 'end_turn', stop_sequence: null,
    usage: { input_tokens: 8, output_tokens: 3 } } });
  q.push({ type: 'result', subtype: 'success', is_error: false });
  await waitFor(() => h.frames.at(-1)?.kind === 'final');
  assert.equal(h.frames[0].event.type, 'message_start');
  assert.deepEqual(h.frames[0].event.message.content, []);
  assert.ok(h.frames.some(frame => frame.event?.delta?.signature === 'sig'));
  assert.ok(h.frames.some(frame => frame.event?.delta?.text === 'complete'));
});

test('SDK success without a completed model stream is a failure', async t => {
  const h = await harness(t);
  const q = await start(h);
  q.push({ type: 'result', subtype: 'success', is_error: false });
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.ok(!h.frames.some(frame => frame.type === 'boundary'));
});

test('SDK cannot start its next inference before accepting queued tool results', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  await h.bridge.handle({ v: 1, id: 'next', op: 'continue', messages: resultMessage([result('toolu_a', 'A')]) });
  sendEvents(q, answer('premature'));
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.match(h.frames.at(-1).message, /before accepting/);
});

test('closure during actor creation cannot spawn a late SDK query', async t => {
  const h = await harness(t);
  const pending = h.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: prompt });
  await h.bridge.close();
  await assert.rejects(pending, /closed/);
  assert.equal(h.queries.length, 0);
  assert.deepEqual(await readdir(h.workdir), []);
});

test('liveness probe does not deliver input, unblock tools, reassign ownership or refresh expiry', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  const run = h.bridge.run;
  let settled = false;
  const handler = h.bridge.toolCall(run, 't_a', 'toolu_a').then(value => { settled = true; return value; });
  const timer = run.timer;
  const inputCount = q.received.length;
  await h.bridge.handle({ v: 1, id: 'next-probe', op: 'probe' });
  assert.deepEqual(h.frames.at(-1), { v: 1, id: 'next-probe', type: 'ready',
    kind: 'tools', pending: ['toolu_a'] });
  assert.equal(run.id, 'start');
  assert.equal(run.phase, 'parked');
  assert.equal(run.timer, timer);
  assert.equal(q.received.length, inputCount);
  assert.equal(settled, false);
  await h.bridge.handle({ v: 1, id: 'next', op: 'continue', messages: resultMessage([result('toolu_a', 'A')]) });
  assert.equal((await handler).content[0].text, 'A');
});

test('liveness probe refuses absent and actively generating SDK queries', async t => {
  const h = await harness(t);
  await assert.rejects(h.bridge.handle({ v: 1, id: 'empty-probe', op: 'probe' }), /No parked/);
  await start(h);
  await assert.rejects(h.bridge.handle({ v: 1, id: 'busy-probe', op: 'probe' }), /No parked/);
  await h.bridge.close();
  await assert.rejects(h.bridge.handle({ v: 1, id: 'dead-probe', op: 'probe' }), /closed/);
});

test('large accepted text results remain byte-identical in the inert MCP reply', async t => {
  const h = await harness(t);
  const q = await start(h);
  sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a')], 'tool_use'));
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  const handler = h.bridge.toolCall(h.bridge.run, 't_a', 'toolu_a');
  const text = 'line\n'.repeat(40000) + 'UNCHANGED_TAIL';
  await h.bridge.handle({ v: 1, id: 'next', op: 'continue', messages: resultMessage([result('toolu_a', text)]) });
  assert.equal((await handler).content[0].text, text);
});

test('oversized success/error MCP results reject the whole batch before settling any callback', async t => {
  for (const [isError, length] of [[false, 500001], [true, 10001]]) {
    const h = await harness(t);
    const q = await start(h);
    sendEvents(q, messageEvents('msg_tools', [use('toolu_a', 't_a'), use('toolu_b', 't_b')], 'tool_use'));
    await waitFor(() => h.frames.at(-1)?.kind === 'tools');
    let settled = false;
    const handler = h.bridge.toolCall(h.bridge.run, 't_a', 'toolu_a').then(value => { settled = true; return value; });
    await assert.rejects(h.bridge.handle({ v: 1, id: 'too-large', op: 'continue', messages: resultMessage([
      result('toolu_a', 'small first result'), result('toolu_b', 'x'.repeat(length), isError),
    ]) }), /retention limit/);
    assert.equal(h.bridge.run.phase, 'parked');
    assert.equal(h.bridge.run.id, 'start');
    assert.equal(settled, false);
    await h.bridge.close();
    assert.equal((await handler).isError, true);
  }
});

const SESSION = '11111111-1111-4111-8111-111111111111';
const uuid = n => `00000000-0000-4000-8000-${String(n).padStart(12, '0')}`;

// The CLI yields one assistant message per content block, before its stop.
function entryEvents(q, id, blocks, stopReason, uuids) {
  const events = messageEvents(id, blocks, stopReason);
  for (const event of events) {
    q.push({ type: 'stream_event', event, parent_tool_use_id: null });
    if (event.type === 'content_block_stop' && uuids[event.index]) {
      q.push({ type: 'assistant', uuid: uuids[event.index], parent_tool_use_id: null,
        message: { id, content: [blocks[event.index]] } });
    }
  }
}

async function nativeConfig(t, lines) {
  const config = await mkdtemp(join(tmpdir(), 'bruh-native-config-'));
  t.after(() => rm(config, { recursive: true, force: true }));
  const project = join(config, 'projects', '-workspace');
  await mkdir(project, { recursive: true });
  const path = join(project, `${SESSION}.jsonl`);
  await writeFile(path, lines.map(line => JSON.stringify(line)).join('\n') + '\n');
  return { config, path };
}

const transcript = [
  { type: 'user', uuid: uuid(1), parentUuid: null, promptId: 'prompt-1', sessionId: SESSION, cwd: '/workspace',
    message: { role: 'user', content: [{ type: 'text', text: 'hello' }] } },
  { type: 'assistant', uuid: uuid(2), parentUuid: uuid(1), sessionId: SESSION, cwd: '/workspace', version: '2.1.292',
    message: { id: 'msg_tools', content: [use('toolu_a', 't_a')] } },
  { type: 'assistant', uuid: uuid(3), parentUuid: uuid(2), sessionId: SESSION, cwd: '/workspace', version: '2.1.292',
    message: { id: 'msg_tools', content: [use('toolu_b', 't_b')] } },
  { type: 'assistant', uuid: uuid(4), parentUuid: uuid(1), sessionId: SESSION,
    message: { id: 'msg_final', content: [{ type: 'text', text: 'done' }] } },
];

test('native sessions persist in the shared working directory and report exact checkpoints', async t => {
  const h = await harness(t, { cwd: '/shared/workspace' });
  await h.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: prompt, native: { session: SESSION } });
  const q = h.queries[0];
  const options = q.args.options;
  assert.equal(options.cwd, '/shared/workspace');
  assert.ok(options.env.TMPDIR.startsWith(h.workdir + '/'));
  assert.equal(options.persistSession, true);
  assert.equal(options.sessionId, SESSION);
  assert.equal(options.resume, undefined);
  entryEvents(q, 'first', [{ type: 'text', text: '' }], 'end_turn', [uuid(7)]);
  q.push({ type: 'result', subtype: 'success', is_error: false });
  await waitFor(() => h.frames.at(-1)?.kind === 'final');
  assert.deepEqual(h.frames.at(-1).native, { session: SESSION, at: uuid(7), message: 'first' });
  await h.bridge.handle({ v: 1, id: 'second', op: 'continue', messages: prompt });
  const client = await mcpClient(options.mcpServers.bruh);
  // A block whose entry was not observed must not yield a checkpoint.
  entryEvents(q, 'second', [{ type: 'text', text: '' }, use('toolu_a', 't_a')], 'tool_use', [uuid(8)]);
  await waitFor(() => h.frames.at(-1)?.kind === 'tools');
  assert.equal(h.frames.at(-1).native, undefined);
  const reply = client.call('t_a', 'toolu_a');
  await h.bridge.handle({ v: 1, id: 'third', op: 'continue', messages: resultMessage([result('toolu_a', 'A')]) });
  await reply;
  entryEvents(q, 'third', [{ type: 'text', text: '' }, { type: 'text', text: '' }], 'end_turn', [uuid(9), uuid(10)]);
  q.push({ type: 'result', subtype: 'success', is_error: false });
  await waitFor(() => h.frames.at(-1)?.id === 'third' && h.frames.at(-1)?.kind === 'final');
  assert.deepEqual(h.frames.at(-1).native, { session: SESSION, at: uuid(10), message: 'third' });
});

test('reconstruction forks into the requested native session; ephemeral starts report none', async t => {
  const h = await harness(t, { cwd: '/shared/workspace' });
  const history = [{ role: 'user', content: [{ type: 'text', text: 'before' }] },
    { role: 'assistant', content: [{ type: 'text', text: 'answer' }] }, ...prompt];
  await h.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: history, native: { session: SESSION } });
  const options = h.queries[0].args.options;
  assert.ok(options.resume.startsWith(h.workdir + '/'));
  const reconstructed = (await readFile(options.resume, 'utf8')).trim().split('\n').map(JSON.parse);
  assert.ok(reconstructed.every(entry => entry.version === '2.1.321'));
  assert.equal(options.forkSession, true);
  assert.equal(options.sessionId, SESSION);
  assert.equal(options.resumeSessionAt, undefined);
  const e = await harness(t);
  await e.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: history });
  const ephemeral = e.queries[0];
  assert.equal(ephemeral.args.options.persistSession, false);
  assert.equal(ephemeral.args.options.forkSession, undefined);
  entryEvents(ephemeral, 'first', [{ type: 'text', text: '' }], 'end_turn', [uuid(7)]);
  ephemeral.push({ type: 'result', subtype: 'success', is_error: false });
  await waitFor(() => e.frames.at(-1)?.kind === 'final');
  assert.equal(e.frames.at(-1).native, undefined);
});

test('resume continues the native transcript at the checkpoint with only the new prompt', async t => {
  const { config: dir } = await nativeConfig(t, transcript);
  const h = await harness(t, { cwd: '/shared/workspace', env: { HOME: '/native-home', CLAUDE_CONFIG_DIR: dir } });
  const next = [{ role: 'user', content: [{ type: 'text', text: 'next' }] }];
  await h.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: next,
    native: { session: SESSION, at: uuid(4), message: 'msg_final' } });
  const q = h.queries[0];
  assert.equal(q.args.options.resume, SESSION);
  assert.equal(q.args.options.resumeSessionAt, uuid(4));
  assert.equal(q.args.options.persistSession, true);
  assert.equal(q.args.options.sessionId, undefined);
  await waitFor(() => q.received.length === 1);
  assert.deepEqual(q.received[0].message.content, next[0].content);
});

test('a tool-boundary resume appends the result batch as native entries before resuming', async t => {
  const { config: dir, path } = await nativeConfig(t, transcript);
  const h = await harness(t, { env: { HOME: '/native-home', CLAUDE_CONFIG_DIR: dir } });
  const image = { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'AA==' } };
  const results = [result('toolu_b', [{ type: 'text', text: 'B' }], true), result('toolu_a', 'x'.repeat(600000)),
    { type: 'text', text: 'Images returned by tool call toolu_b (error result):' }, image];
  await h.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: [],
    native: { session: SESSION, at: uuid(3), message: 'msg_tools', results } });
  const q = h.queries[0];
  const lines = (await readFile(path, 'utf8')).trim().split('\n').map(line => JSON.parse(line));
  const added = lines.slice(transcript.length);
  assert.equal(added.length, 3);
  assert.deepEqual(added.map(entry => entry.parentUuid), [uuid(3), added[0].uuid, added[1].uuid]);
  assert.deepEqual(added.map(entry => entry.message.content), [[results[0]], [results[1]], results.slice(2)]);
  assert.deepEqual(added.map(entry => entry.sourceToolAssistantUUID), [uuid(3), uuid(2), undefined]);
  assert.ok(added.every(entry => entry.type === 'user' && entry.promptId === 'prompt-1'
    && entry.sessionId === SESSION && entry.cwd === '/workspace' && entry.version === '2.1.292'));
  assert.equal(q.args.options.resume, SESSION);
  assert.equal(q.args.options.resumeSessionAt, added[2].uuid);
  await waitFor(() => q.received.length === 1);
  assert.deepEqual(q.received[0].message.content, [{ type: 'text', text: CONTINUE_PROMPT }]);
});

test('an unadvertised call reports its checkpoint only once the CLI has persisted it', async t => {
  const tools = [use('toolu_a', 't_a'), use('toolu_b', 't_retired')];
  for (const [persistAfter, settleMs, expected] of [
    [30, 500, { session: SESSION, at: uuid(3), message: 'msg_tools' }], [null, 30, undefined]]) {
    const { config: dir, path } = await nativeConfig(t, transcript.slice(0, 2));
    const h = await harness(t, { settleMs, env: { HOME: '/native-home', CLAUDE_CONFIG_DIR: dir } });
    await h.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: prompt, native: { session: SESSION } });
    const q = h.queries[0];
    if (persistAfter !== null) {
      setTimeout(() => writeFile(path, transcript.slice(0, 3).map(line => JSON.stringify(line)).join('\n') + '\n'),
        persistAfter);
    }
    entryEvents(q, 'msg_tools', tools, 'tool_use', [uuid(2), uuid(3)]);
    for (let n = 0; n < 200 && h.frames.at(-1)?.type !== 'boundary'; n++) await sleep(5);
    assert.equal(h.frames.at(-1).kind, 'tools');
    assert.equal(h.frames.at(-1).reusable, false);
    assert.deepEqual(h.frames.at(-1).native, expected);
    assert.equal(q.closed, true);
  }
});

test('a resume drops only the CLI\'s own missing-tool answers to the checkpoint\'s calls', async t => {
  const missing = { type: 'tool_result', tool_use_id: 'toolu_b', is_error: true,
    content: '<tool_use_error>Error: No such tool available: mcp__bruh__t_retired</tool_use_error>' };
  const own = (n, parent, block) => ({ type: 'user', uuid: uuid(n), parentUuid: parent, sessionId: SESSION,
    sourceToolAssistantUUID: uuid(3), message: { role: 'user', content: [block] }, toolUseResult: 'x' });
  const kept = [
    ...transcript.slice(0, 3),
    // Not the checkpoint's call, and not a missing-tool answer: both stay.
    own(5, uuid(1), { ...missing, tool_use_id: 'toolu_elsewhere' }),
    own(6, uuid(3), { type: 'tool_result', tool_use_id: 'toolu_a', is_error: true, content: 'ordinary failure' }),
  ];
  const lines = [...kept, own(7, uuid(3), missing),
    { type: 'attachment', uuid: uuid(8), parentUuid: uuid(7), sessionId: SESSION }];
  const { config: dir, path } = await nativeConfig(t, lines);
  await writeFile(path, (await readFile(path, 'utf8')) + '{"partial');
  const h = await harness(t, { env: { HOME: '/native-home', CLAUDE_CONFIG_DIR: dir } });
  const results = [result('toolu_a', 'A'), result('toolu_b', [{ type: 'text', text: 'unknown tool' }], true)];
  await h.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: [],
    native: { session: SESSION, at: uuid(3), message: 'msg_tools', results } });
  const text = await readFile(path, 'utf8');
  const raw = text.trim().split('\n');
  assert.ok(raw.includes('{"partial'));
  const entries = raw.filter(line => line !== '{"partial').map(line => JSON.parse(line));
  assert.deepEqual(entries.slice(0, kept.length + 1).map(entry => entry.uuid), [...kept, lines.at(-1)].map(entry => entry.uuid));
  assert.ok(!entries.some(entry => entry.uuid === uuid(7)));
  const added = entries.slice(kept.length + 1);
  assert.deepEqual(added.map(entry => entry.message.content[0].tool_use_id), ['toolu_a', 'toolu_b']);
  assert.equal(h.queries[0].args.options.resumeSessionAt, added.at(-1).uuid);
  assert.equal((await stat(path)).mode & 0o777, 0o600);
  assert.deepEqual((await readdir(join(path, '..'))).filter(name => name.endsWith('.tmp')), []);
});

test('unresumable checkpoints are recoverable before inference, never after it', async t => {
  const { config: dir, path } = await nativeConfig(t, transcript);
  const env = { HOME: '/native-home', CLAUDE_CONFIG_DIR: dir };
  const cases = [
    { session: '22222222-2222-4222-8222-222222222222', at: uuid(4), message: 'msg_final' },
    { session: SESSION, at: uuid(9), message: 'msg_final' },
    { session: SESSION, at: uuid(4), message: 'msg_other' },
    { session: SESSION, at: uuid(1), message: 'msg_final' },
    { session: SESSION, at: uuid(3), message: 'msg_tools', results: [result('toolu_a', 'A')] },
    { session: SESSION, at: uuid(3), message: 'msg_tools', results: [result('toolu_a', 'A'), result('toolu_c', 'C')] },
  ];
  for (const native of cases) {
    const h = await harness(t, { env });
    await h.bridge.handle({ v: 1, id: 'start', op: 'start', config, native,
      messages: native.results ? [] : prompt });
    assert.equal(h.queries.length, 0);
    assert.deepEqual(h.frames.at(-1), { v: 1, id: 'start', type: 'error',
      message: h.frames.at(-1).message, recoverable: true });
  }
  assert.equal((await readFile(path, 'utf8')).trim().split('\n').length, transcript.length);
  const h = await harness(t, { env });
  await h.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: prompt,
    native: { session: SESSION, at: uuid(4), message: 'msg_final' } });
  const q = h.queries[0];
  q.push({ type: 'result', subtype: 'error_during_execution', is_error: true });
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.equal(h.frames.at(-1).recoverable, true);
  const later = await harness(t, { env });
  await later.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: prompt,
    native: { session: SESSION, at: uuid(4), message: 'msg_final' } });
  sendEvents(later.queries[0], messageEvents('started', [{ type: 'text', text: '' }], 'end_turn').slice(0, 2));
  later.queries[0].push({ type: 'result', subtype: 'error_during_execution', is_error: true });
  await waitFor(() => later.frames.at(-1)?.type === 'error');
  assert.equal(later.frames.at(-1).recoverable, undefined);
});

test('an assistant error during resume never triggers a full replay', async t => {
  const { config: dir } = await nativeConfig(t, transcript);
  const h = await harness(t, { env: { HOME: '/native-home', CLAUDE_CONFIG_DIR: dir } });
  await h.bridge.handle({ v: 1, id: 'start', op: 'start', config, messages: prompt,
    native: { session: SESSION, at: uuid(4), message: 'msg_final' } });
  h.queries[0].push({ type: 'assistant', error: 'rate_limit' });
  await waitFor(() => h.frames.at(-1)?.type === 'error');
  assert.deepEqual(h.frames.at(-1), { v: 1, id: 'start', type: 'error',
    message: 'Claude Code reported an assistant error (error=rate_limit)' });
});

test('malformed native requests are protocol errors', async t => {
  const h = await harness(t);
  const bad = [
    [{ session: 'not-a-uuid' }, prompt],
    [{ session: SESSION, results: [] }, prompt],
    [{ session: SESSION, at: uuid(4) }, prompt],
    [{ session: SESSION, at: uuid(4), message: 'm' }, []],
    [{ session: SESSION, at: uuid(4), message: 'm' }, [...prompt, ...prompt]],
    [{ session: SESSION, at: uuid(4), message: 'm' }, [{ role: 'assistant', content: [{ type: 'text', text: 'x' }] }]],
    [{ session: SESSION, at: uuid(4), message: 'm', results: [] }, resultMessage([result('toolu_a', 'A')])],
  ];
  for (const [native, messages] of bad) {
    await assert.rejects(h.bridge.handle({ v: 1, id: `bad-${h.bridge.ids.size}`, op: 'start', config, messages, native }));
  }
  assert.equal(h.queries.length, 0);
});
