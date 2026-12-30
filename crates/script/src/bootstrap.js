((catalog, revision, namespaces) => {
  const submit = globalThis.__submit, awaitHandoff = globalThis.__await;
  delete globalThis.__submit; delete globalThis.__await;
  const parse = JSON.parse, stringify = JSON.stringify;
  const proto = Object.getPrototypeOf, keys = Object.keys, own = Object.prototype.hasOwnProperty;
  const pending = new Map();
  const handleSnapshots = new WeakMap();
  const handleOps = new WeakMap();
  const define = (object, key, value) => Object.defineProperty(object, key, { value, enumerable: true, writable: true, configurable: true });
  const hide = (object, key, value) => Object.defineProperty(object, key, { value, enumerable: false, writable: true, configurable: true });
  const ident = s => /^[A-Za-z_$][\w$]*$/.test(s) && !['__proto__', 'constructor', 'prototype'].includes(s);
  const normIdent = s => s.replace(/[^A-Za-z0-9_$]+/g, '_').replace(/^([0-9])/, '_$1');
  const named = name => catalog.some(op => op.name === name && !op.alias);

  // Arguments cross as JSON. Like JSON.stringify, an undefined property is
  // left out and an undefined array element is null, so `{cursor}` with no
  // cursor yet is an ordinary call; anything else that is not data says where.
  const describeValue = v => v === undefined ? 'undefined' : typeof v === 'number' ? String(v) : typeof v === 'function' ? 'a function' : typeof v === 'object' ? 'a cycle' : 'a ' + typeof v;
  function serialize(value, missing = false) {
    const seen = new Set();
    function check(v, at) {
      if (v === null || typeof v === 'string' || typeof v === 'boolean') return stringify(v);
      if (typeof v === 'number' && Number.isFinite(v)) return stringify(v);
      if (typeof v !== 'object' || seen.has(v)) throw new TypeError('Arguments must be finite, acyclic JSON data: ' + describeValue(v) + ' at ' + at);
      if (!Array.isArray(v) && proto(v) !== Object.prototype && proto(v) !== null) throw new TypeError('Unsupported result object');
      if (Object.getOwnPropertySymbols(v).length) throw new TypeError('Symbol keys are not JSON');
      seen.add(v);
      const parts = [];
      const array = Array.isArray(v);
      const fields = array ? Array.from({ length: v.length }, (_, i) => String(i)) : keys(v);
      for (const k of fields) {
        const descriptor = Object.getOwnPropertyDescriptor(v, k);
        if (!descriptor || !own.call(descriptor, 'value')) throw new TypeError('Accessors and sparse arrays are not JSON data');
        const item = descriptor.value;
        if (item === undefined) {
          if (array) parts.push('null');
          continue;
        }
        parts.push((array ? '' : stringify(k) + ':') + check(item, at + (array ? '[' + k + ']' : ident(k) ? '.' + k : '[' + stringify(k) + ']')));
      }
      seen.delete(v);
      return array ? '[' + parts.join(',') + ']' : '{' + parts.join(',') + '}';
    }
    if (missing && value === undefined) return 'null';
    return check(value, 'args');
  }

  // Whatever a script returns or logs becomes JSON without failing: cycles,
  // BigInt, Map, Set, Error, ToolHandle and byte arrays get a defined form;
  // plain functions, symbols and undefined are omitted as JSON.stringify omits them.
  function jsonable(v, stack) {
    if (v === null || typeof v === 'boolean' || typeof v === 'string') return v;
    if (typeof v === 'number') return Number.isFinite(v) ? v : null;
    if (typeof v === 'bigint') return v.toString();
    if (handleSnapshots.has(v)) return jsonable(handleSnapshots.get(v), stack);
    if (typeof v !== 'object') return undefined;
    if (stack.includes(v)) return '[Circular]';
    stack.push(v);
    const item = x => { const j = jsonable(x, stack); return j === undefined ? null : j; };
    try {
      if (v instanceof Error) {
        const error = { name: v.name, message: v.message, stack: v.stack };
        if (v.code !== undefined) error.code = item(v.code);
        if (v.cause !== undefined) error.cause = item(v.cause);
        return error;
      }
      let toJSON;
      try { toJSON = v.toJSON; } catch { toJSON = undefined; }
      if (typeof toJSON === 'function') return jsonable(toJSON.call(v), stack);
      if (v instanceof Map) {
        const entries = Array.from(v);
        if (entries.every(([k]) => typeof k === 'string')) {
          const out = {};
          for (const [k, x] of entries) { const j = jsonable(x, stack); if (j !== undefined) define(out, k, j); }
          return out;
        }
        return entries.map(([k, x]) => [item(k), item(x)]);
      }
      if (v instanceof Set) return Array.from(v, item);
      if (ArrayBuffer.isView(v) || v instanceof ArrayBuffer) {
        const bytes = v instanceof ArrayBuffer ? new Uint8Array(v) : new Uint8Array(v.buffer, v.byteOffset, v.byteLength);
        return bytes.length > 65536 ? { type: 'Buffer', bytes: bytes.length } : { type: 'Buffer', data: Array.from(bytes) };
      }
      if (Array.isArray(v)) return Array.from(v, item);
      const out = {};
      for (const k of keys(v)) {
        let x;
        try { x = v[k]; } catch (error) { x = '[getter threw: ' + String(error) + ']'; }
        const j = jsonable(x, stack);
        if (j !== undefined) define(out, k, j);
      }
      return out;
    } finally { stack.pop(); }
  }

  function marshal(value) {
    const j = jsonable(value, []);
    return j === undefined ? undefined : stringify(j);
  }

  const framesHere = () => {
    const stack = String(new Error().stack);
    const at = stack.indexOf('\n');
    return at < 0 ? '' : stack.slice(at);
  };

  function resolveOp(target) {
    if (typeof target === 'function' && handleOps.has(target)) return handleOps.get(target);
    if (typeof target !== 'string') return null;
    return catalog.find(o => o.name === target || (o.mcp && o.mcp.path === target)) ?? null;
  }

  const supportsBackground = op => op?.input_schema?.['x-bruh-background'] === true;
  const hasMember = (op, member) => !op.mcp && catalog.some(o => o.name === op.name + '.' + member && !o.mcp);
  const canStart = op => named('tasks') && supportsBackground(op) && !hasMember(op, 'start');
  const canService = op => named('tasks') && supportsBackground(op) &&
    op.input_schema.properties.service?.type === 'boolean' && !hasMember(op, 'service');
  const startTool = (op, args) => {
    args = coerce(op, args ?? {});
    if (args === null || typeof args !== 'object' || Array.isArray(args)) {
      return Promise.reject(new TypeError('start: expected tool arguments as an object'));
    }
    return call(op.name, { ...args, background: true });
  };

  function extractTaskId(target) {
    if (typeof target === 'string' && target.length > 0) return target;
    if (target !== null && typeof target === 'object') {
      if (typeof target.id === 'string' && target.id.length > 0) return target.id;
      if (typeof target.future_id === 'string' && target.future_id.length > 0) return target.future_id;
    }
    throw new TypeError('tasks: expected an owner-qualified future_id string or task handle');
  }

  function taskCollectArgs(id, opts) {
    const args = { action: 'collect', id };
    if (opts && typeof opts === 'object') {
      if (opts.now !== undefined) args.now = opts.now;
      const limit = opts.waitMs ?? opts.wait_ms;
      if (limit !== undefined) args.wait_ms = limit;
    }
    return args;
  }

  function attachTaskMethods(obj, id) {
    if (!obj || typeof obj !== 'object' || typeof id !== 'string' || !named('tasks')) return obj;
    const add = (key, value) => { if (!own.call(obj, key)) hide(obj, key, value); };
    add('id', id);
    const status = () => call('tasks', { action: 'status', id });
    // Runtime receipts include a status snapshot. Keep that string on the
    // wire, while status() always asks the owner for the current state.
    if (obj.future_id === id && typeof obj.status === 'string' &&
        typeof obj.reason === 'string' && typeof obj.notification === 'string' && typeof obj.hint === 'string') {
      const snapshot = obj.status;
      hide(obj, 'status', status);
      add('toJSON', () => ({ ...obj, status: snapshot }));
    } else add('status', status);
    const collect = opts => call('tasks', taskCollectArgs(id, opts));
    add('collect', collect);
    add('wait', collect);
    add('result', () => collect());
    add('tail', lines => call('tasks', { action: 'tail', id, lines }));
    add('cancel', () => call('tasks', { action: 'cancel', id }));
    return obj;
  }

  const rawCall = (name, args) => new Promise((resolve, reject) => {
    const stack = framesHere();
    const id = submit(name, serialize(args));
    pending.set(id, { resolve, reject, stack });
  });

  // Names models bring from other harnesses, and the edit distance that
  // suggests the operation they meant.
  const foreignNames = {
    Read: ['read', 'await read.text(path)'], Write: ['write', 'await write(path, content)'],
    Edit: ['edit', 'await edit(path, old, new)'], MultiEdit: ['edit', 'await edit(path, [[old, new], ...])'],
    Bash: ['bash', '(await bash(command)).stdout'], Grep: ['bash', '(await bash(\'rg -n pattern path\')).stdout'],
    Glob: ['bash', "globSync from 'node:fs', or bash rg --files"], Task: ['agents.spawn', 'await agents.spawn({name, task})'],
  };
  const distance = (a, b) => {
    a = a.toLowerCase(); b = b.toLowerCase();
    let row = Array.from({ length: b.length + 1 }, (_, i) => i);
    for (let i = 1; i <= a.length; i++) {
      const next = [i];
      for (let j = 1; j <= b.length; j++) next[j] = Math.min(row[j] + 1, next[j - 1] + 1, row[j - 1] + (a[i - 1] === b[j - 1] ? 0 : 1));
      row = next;
    }
    return row[b.length];
  };
  const closest = (name, candidates, max = 3) => {
    const lower = String(name).toLowerCase();
    return candidates
      .map(c => ({ c, d: c.toLowerCase().includes(lower) || lower.includes(c.toLowerCase().split('.').pop()) ? 1 : distance(name, c) }))
      .filter(x => x.d <= Math.max(2, Math.floor(String(name).length / 3)))
      .sort((a, b) => a.d - b.d)
      .slice(0, max)
      .map(x => x.c);
  };
  // `mcp__bruh__bash`, `mcp__home__list_zones`: a client's prefix around a name we have.
  function resolveAlias(target) {
    if (typeof target !== 'string') return null;
    const m = /^mcp__([^_]+(?:_[^_]+)*?)__(.+)$/.exec(target);
    if (!m) return null;
    return resolveOp(m[2]) ?? resolveOp(m[1] + '.' + m[2]) ?? null;
  }
  function unknownToolHint(name) {
    const ops = catalog.filter(o => !o.alias);
    const foreign = foreignNames[name];
    if (foreign && named(foreign[0].split('.')[0]) || foreign && ops.some(o => o.name === foreign[0])) {
      return "this harness's tool is '" + foreign[0] + "': " + foreign[1] + "; tools.describe('" + foreign[0] + "') shows its arguments";
    }
    const members = ops.filter(o => o.name.startsWith(name + '.')).map(o => o.name);
    if (members.length) return "'" + name + "' is a namespace, not a tool: " + members.join(', ');
    const near = closest(name, ops.map(o => o.name));
    if (near.length) return 'did you mean ' + near.map(n => "'" + n + "'").join(' or ') + '?';
    return "tools.search('" + name + "') finds tools by name";
  }
  // Coerce the shapes models reliably guess into what the schema says, where
  // there is exactly one sensible reading: a bare string for the one string
  // argument (`query` first), `provider: 'type/name'`, a fractional integer,
  // a page size over its maximum, `model` given as {provider, model, effort}.
  const asProvider = v => {
    if (typeof v !== 'string') return v;
    const [type, name] = v.split('/');
    return type ? { type, name: name || 'default' } : v;
  };
  const isProviderSchema = p => p && p.type === 'object' && p.properties && p.properties.type && p.properties.name;
  const integerOnly = p => p && (p.type === 'integer' || (Array.isArray(p.type) && p.type.includes('integer') && !p.type.includes('number')));
  function coerce(op, args) {
    const schema = op && op.input_schema;
    const props = schema && schema.properties && typeof schema.properties === 'object' ? schema.properties : null;
    if (!props) return args;
    if (typeof args === 'string') {
      const strings = keys(props).filter(k => props[k] && props[k].type === 'string');
      const required = Array.isArray(schema.required) ? schema.required : [];
      const target = ['query', 'name', 'skill', 'id', 'path', 'command', 'url'].find(k => strings.includes(k) && (required.length === 0 || required.includes(k)))
        ?? (required.length === 1 && strings.includes(required[0]) ? required[0] : strings.length === 1 ? strings[0] : null);
      return target ? { [target]: args } : args;
    }
    if (args === null || typeof args !== 'object' || Array.isArray(args)) return args;
    let out = args;
    const set = (k, v) => { if (out === args) out = { ...args }; out[k] = v; };
    const m = args.model;
    if (m !== null && typeof m === 'object' && !Array.isArray(m) && props.model && props.model.type === 'string' && typeof m.model === 'string') {
      set('model', m.model);
      if (m.provider !== undefined && args.provider === undefined && props.provider) set('provider', m.provider);
      if (m.effort !== undefined && args.effort === undefined && props.effort) set('effort', m.effort);
    }
    for (const k of keys(out)) {
      const p = props[k], v = out[k];
      if (!p) continue;
      if (typeof v === 'string' && isProviderSchema(p) && /^[\w.-]+(\/[\w.-]+)?$/.test(v)) set(k, asProvider(v));
      else if (typeof v === 'number' && Number.isFinite(v)) {
        let n = integerOnly(p) && !Number.isInteger(v) ? Math.round(v) : v;
        if (/^(limit|max_\w+|page_size|max)$/.test(k)) {
          if (typeof p.maximum === 'number' && n > p.maximum) n = p.maximum;
          if (typeof p.minimum === 'number' && n < p.minimum) n = p.minimum;
        }
        if (n !== v) set(k, n);
      }
    }
    return out;
  }

  const call = (target, args = {}) => {
    const opEntry = resolveOp(target) ?? resolveAlias(target);
    const resolved = opEntry ? opEntry.name : String(target);
    if (opEntry) args = coerce(opEntry, args);
    const prefix = "unknown tool '" + resolved + "';";
    return rawCall(resolved, args).catch(error => {
      if (!opEntry && error && typeof error.message === 'string' && error.message.startsWith(prefix)) {
        const better = new Error(prefix + ' ' + unknownToolHint(resolved));
        const stack = String(error.stack ?? '');
        better.stack = String(better) + (stack.includes('\n') ? stack.slice(stack.indexOf('\n')) : '');
        throw better;
      }
      throw error;
    }).then(value => {
      if (value !== null && typeof value === 'object' && !Array.isArray(value) && typeof value.future_id === 'string') {
        attachTaskMethods(value, value.future_id);
      }
      return value;
    });
  };

  const utf8 = text => {
    let n = 0;
    for (const c of text) {
      const p = c.codePointAt(0);
      n += p < 0x80 ? 1 : p < 0x800 ? 2 : p < 0x10000 ? 3 : 4;
    }
    return n;
  };

  // Values that go to code are not cut at a model-facing cap: a spilled bash
  // stream is read back whole when the file is local.
  const nodeFs = (() => { try { return globalThis.process.getBuiltinModule('node:fs'); } catch { return null; } })();
  const home = (() => { try { return globalThis.process.env.HOME; } catch { return undefined; } })();
  const localPath = p => (typeof p === 'string' && p.startsWith('~/') && home ? home + p.slice(1) : p);
  const SPILLED = /(?:^|\n\n)\[truncated: (\d+) of (\d+) bytes shown; full output saved (?:on the controller )?to ([^\]\n]+)\]$/;
  function unspill(text) {
    if (typeof text !== 'string' || !nodeFs) return text;
    const m = SPILLED.exec(text);
    if (!m) return text;
    let whole;
    try { whole = nodeFs.readFileSync(m[3], 'utf8'); } catch { return text; }
    return utf8(whole) === Number(m[2]) ? whole : text;
  }
  const NUL_HINT = "contains a NUL character. In a JavaScript string '\\0' is NUL; write '\\\\0' for a backslash and a zero";

  const tools = Object.create(null);
  tools.call = call;

  const handleCache = new Map();
  const reservedFnProps = new Set([
    'name', 'length', 'prototype', 'caller', 'arguments',
    'call', 'apply', 'bind', 'toString', 'toJSON',
    'describe', 'schema', 'invoke', 'run', 'path', 'signature', 'summary', 'description', 'actions', 'server', 'toolName',
  ]);

  function decorateHandle(fn, op) {
    const snap = { name: op.name };
    if (op.signature !== undefined) snap.signature = op.signature;
    if (op.summary !== undefined) snap.summary = op.summary;
    if (op.actions) snap.actions = op.actions.slice();
    Object.defineProperty(fn, 'name', { value: op.name, writable: false, enumerable: true, configurable: true });
    hide(fn, 'path', op.mcp ? op.mcp.path : (op.callee ?? op.name));
    if (op.signature !== undefined) hide(fn, 'signature', op.signature);
    if (op.summary !== undefined) hide(fn, 'summary', op.summary);
    if (op.description !== undefined) hide(fn, 'description', op.description);
    if (op.actions) hide(fn, 'actions', Object.freeze(op.actions.slice()));
    if (op.mcp) {
      hide(fn, 'server', op.mcp.server);
      hide(fn, 'toolName', op.mcp.tool);
    }
    hide(fn, 'describe', (options = {}) => tools.describe(op.name, options));
    hide(fn, 'schema', () => tools.describe(op.name, { format: 'schema' }));
    hide(fn, 'invoke', (args = {}) => call(op.name, args ?? {}));
    hide(fn, 'run', (args = {}) => call(op.name, args ?? {}));
    if (canStart(op)) hide(fn, 'start', (args = {}) => startTool(op, args));
    hide(fn, 'toJSON', () => ({ ...snap }));
    handleSnapshots.set(fn, snap);
    handleOps.set(fn, op);
    return fn;
  }

  function makeToolHandle(op, runner) {
    if (!runner && handleCache.has(op.name)) return handleCache.get(op.name);
    const fn = runner ? (...a) => runner(...a) : (args = {}) => call(op.name, args ?? {});
    decorateHandle(fn, op);
    if (!runner) handleCache.set(op.name, fn);
    return fn;
  }

  function attachArrayHelpers(obj, arr) {
    hide(obj, Symbol.iterator, () => arr[Symbol.iterator]());
    hide(obj, 'length', arr.length);
    for (const method of ['map', 'filter', 'find', 'some', 'every', 'forEach', 'slice', 'flatMap']) {
      hide(obj, method, (...a) => arr[method](...a));
    }
    return obj;
  }

  function runSearch(pool, query = '', options = {}, asArray = false) {
    const q = String(query ?? '').toLowerCase().trim();
    let limit = options == null || options.limit === undefined ? 10 : options.limit;
    if (typeof limit !== 'number' || Number.isNaN(limit)) throw new TypeError('tools.search: limit must be a number');
    limit = Math.min(50, Math.max(1, Math.trunc(limit)));
    const terms = q.split(/\s+/).filter(Boolean);
    const score = op => {
      const exactNames = [op.name.toLowerCase()];
      if (op.mcp) {
        exactNames.push(op.mcp.path.toLowerCase(), op.mcp.tool.toLowerCase());
      }
      if (exactNames.includes(q)) return Infinity;
      const nameParts = [
        op.name,
        ...(op.mcp ? [op.mcp.server, op.mcp.tool, op.mcp.path] : []),
        ...(op.actions ?? []).map(action => op.name + '.' + action),
      ].join(' ').toLowerCase();
      const text = [op.description, ...(op.properties ?? [])].join(' ').toLowerCase();
      return terms.reduce((sum, term) => sum + (nameParts.includes(term) ? 2 : text.includes(term) ? 1 : 0), 0);
    };
    const hits = pool
      .filter(op => !op.alias)
      .map((op, index) => ({ op, index, score: terms.length ? score(op) : 1 }))
      .filter(hit => hit.score > 0)
      .sort((a, b) => b.score - a.score || a.index - b.index)
      .map(hit => hit.op);
    const results = [];
    let size = utf8(stringify({ results: [], total: hits.length, truncated: true }));
    for (const op of hits.slice(0, limit)) {
      const handle = makeToolHandle(op);
      const cost = utf8(stringify(handleSnapshots.get(handle))) + 1;
      if (size + cost >= 8 * 1024) break;
      results.push(handle);
      size += cost;
    }
    const truncated = results.length < hits.length;
    if (asArray) {
      hide(results, 'results', results);
      hide(results, 'total', hits.length);
      hide(results, 'truncated', truncated);
      return results;
    }
    const out = { results, total: hits.length, truncated };
    return attachArrayHelpers(out, results);
  }

  tools.search = (query = '', options = {}) => runSearch(catalog, query, options, false);
  tools.get = target => {
    const op = resolveOp(target);
    return op ? makeToolHandle(op) : null;
  };
  // A description is a plain value, and code that treats it as a promise
  // (`tools.describe(x).then(...)`, `await`) gets the same value.
  const thenable = entry => {
    if (entry === null || typeof entry !== 'object') return entry;
    hide(entry, 'then', (resolve, reject) => Promise.resolve({ ...entry }).then(resolve, reject));
    hide(entry, 'catch', reject => Promise.resolve({ ...entry }).catch(reject));
    return entry;
  };
  const describeEntry = (target, options = {}) => {
    const format = options == null || options.format === undefined ? 'ts' : options.format;
    if (format !== 'ts' && format !== 'schema') throw new TypeError("tools.describe: format must be 'ts' or 'schema'");
    const op = resolveOp(target);
    if (!op) {
      if (typeof target === 'string' && target === 'mcp') {
        const mcpOps = catalog.filter(o => !o.alias && Boolean(o.mcp));
        const entry = {
          name: 'mcp',
          description: `MCP servers namespace (${mcpOps.length} tools across ${mcpServers.size} servers). Call mcp.<server>.tools.<tool>(args) or mcp.search(query).`,
          catalog_revision: revision,
        };
        if (format === 'ts') entry.declaration = mcpOps.map(o => o.signature).join('\n');
        else { entry.input_schema = null; entry.output_schema = { servers: Array.from(mcpServers.keys()) }; }
        return entry;
      }
      const harnessNamespaces = new Set(['agents', 'models', 'context', 'sessions', 'schedule', 'secrets', 'review', 'elicitation', 'self', 'panel']);
      if (typeof target === 'string' && harnessNamespaces.has(target)) {
        const prefix = target + '.';
        const members = catalog.filter(o => !o.alias && o.name.startsWith(prefix));
        if (members.length > 0) {
          const entry = {
            name: target,
            description: `${target} namespace (${members.length} operations: ${members.map(m => m.name).join(', ')}).`,
            catalog_revision: revision,
          };
          if (format === 'ts') entry.declaration = members.map(m => m.signature).join('\n');
          else {
            entry.input_schema = Object.fromEntries(members.map(m => [m.name, parse(stringify(m.input_schema))]));
            entry.output_schema = Object.fromEntries(members.map(m => [m.name, parse(stringify(m.output_schema ?? null))]));
          }
          return entry;
        }
      }
      return null;
    }
    const entry = { name: op.name, description: op.description, catalog_revision: revision };
    if (format === 'ts') {
      entry.declaration = op.declaration;
      if (canStart(op)) entry.declaration += '\n// This ToolHandle also supports .start(args): Promise<TaskReceipt>.';
      if (op.name === 'bash' && canService(op)) entry.declaration += '\n// bash.service(command, opts?): Promise<TaskReceipt>.';
    }
    else { entry.input_schema = parse(stringify(op.input_schema)); entry.output_schema = parse(stringify(op.output_schema ?? null)); }
    return entry;
  };

  tools.describe = (target, options = {}) => thenable(describeEntry(target, options));

  const sdk = Object.create(null);
  sdk.tools = tools;
  for (const ns of namespaces) {
    if (ns !== 'tools') sdk[ns] = Object.create(null);
  }

  // A member a namespace does not have fails where it is named, saying what
  // the namespace does have, instead of a later "x is not a function" or
  // "cannot read properties of undefined". Probes JavaScript itself makes
  // (symbols, then, toJSON, constructor, …) still see undefined.
  const passthrough = k => typeof k === 'symbol' || /^(then|catch|finally|toJSON|constructor|inspect|valueOf|toString|toLocaleString|nodeType|length|prototype|name|default|asymmetricMatch|__esModule)$/.test(k) || /^[_$@]/.test(k);
  const hiddenMembers = new Set(['name', 'length', 'prototype', 'caller', 'arguments', 'path', 'signature', 'summary', 'description', 'toJSON', 'invoke', 'run', 'schema', 'actions', 'server', 'toolName', 'call', 'apply', 'bind', 'toString', 'constructor']);
  const memberNames = obj => {
    const names = new Set();
    for (let o = obj; o && o !== Object.prototype && o !== Function.prototype; o = proto(o)) {
      for (const k of Object.getOwnPropertyNames(o)) if (!hiddenMembers.has(k) && !k.startsWith('_')) names.add(k);
    }
    return Array.from(names).sort();
  };
  const likelyMeant = {
    list: 'search', get_text: 'text', get_page_text: 'text', getText: 'text', content: 'text', read_text: 'text', page_text: 'text',
    press_key: 'key', pressKey: 'key', execute_js: 'eval', executeJs: 'eval', run_js: 'eval', execute: 'eval', evaluate: 'eval',
    wait: 'waitFor', wait_for: 'waitFor', pages: 'tabs', open: 'navigate', raw: 'text', exec: 'text', stdout: 'text',
  };
  function missingMember(label, key, target, kind) {
    const names = memberNames(target);
    const meant = likelyMeant[key] && names.includes(likelyMeant[key]) ? [likelyMeant[key]] : closest(key, names, 2);
    const qualify = n => (kind === 'server' ? 'mcp.' + n : kind === 'tool' ? label + '.' + n : label + '.' + n);
    if (kind === 'server') {
      const servers = Array.from(mcpServers.keys()).sort();
      return "no MCP server '" + key + "' in this session" + (servers.length ? '; servers: ' + servers.join(', ') : ' (none is connected)') + '. mcp.search(query) finds MCP tools.';
    }
    const what = kind === 'tool' ? label + " has no tool '" + key + "'" : label + " has no '" + key + "'";
    const shell = label === 'bash' ? ' bash(cmd) itself resolves {exitCode, stdout, stderr} and does not throw on a nonzero exit.' : '';
    return what + (meant.length ? '; did you mean ' + meant.map(qualify).join(' or ') + '?' : '.') + ' Available: ' + names.map(qualify).join(', ') + '.' + shell;
  }
  function guard(target, label, kind = 'member') {
    const guarded = new Proxy(target, {
      get(t, k, receiver) {
        if (passthrough(k) || k in t) return Reflect.get(t, k, receiver);
        throw new TypeError(missingMember(label, String(k), t, kind));
      },
    });
    if (handleOps.has(target)) handleOps.set(guarded, handleOps.get(target));
    if (handleSnapshots.has(target)) handleSnapshots.set(guarded, handleSnapshots.get(target));
    return guarded;
  }

  // Script-native MCP hierarchy: mcp[server].tools[tool](args) + handle search.
  const mcp = sdk.mcp ?? Object.create(null);
  sdk.mcp = mcp;
  const mcpServers = new Map();
  const mcpReserved = new Set(['servers', 'list', 'search', 'get', 'describe', '__proto__', 'constructor', 'prototype']);

  function ensureMcpServer(serverName) {
    if (mcpServers.has(serverName)) return mcpServers.get(serverName);
    const serverTools = Object.create(null);
    const serverOps = [];
    const srv = Object.create(null);
    define(srv, 'name', serverName);
    define(srv, 'tools', guard(serverTools, 'mcp.' + serverName + '.tools', 'tool'));
    hide(srv, '_ops', serverOps);
    hide(srv, 'list', () => serverOps.map(op => makeToolHandle(op)));
    hide(srv, 'describe', () => ({
      server: serverName,
      toolCount: serverOps.length,
      tools: serverOps.map(op => ({
        tool: op.mcp.tool,
        path: op.mcp.path,
        signature: op.signature,
        summary: op.summary,
      })),
    }));
    hide(srv, 'search', (query = '', options = {}) => runSearch(serverOps, query, options, true));
    hide(srv, 'toJSON', () => srv.describe());
    mcpServers.set(serverName, srv);
    if (!mcpReserved.has(serverName)) {
      define(mcp, serverName, srv);
    }
    const alias = normIdent(serverName);
    if (alias !== serverName && ident(alias) && !mcpReserved.has(alias) && !(alias in mcp)) {
      hide(mcp, alias, srv);
    }
    return srv;
  }

  for (const op of catalog) {
    if (!op.alias && op.mcp) {
      const srv = ensureMcpServer(op.mcp.server);
      srv._ops.push(op);
      const handle = makeToolHandle(op);
      if (!['__proto__', 'constructor', 'prototype'].includes(op.mcp.tool)) {
        define(srv.tools, op.mcp.tool, handle);
      }
      const toolAlias = normIdent(op.mcp.tool);
      if (toolAlias !== op.mcp.tool && ident(toolAlias) && !(toolAlias in srv.tools)) {
        hide(srv.tools, toolAlias, handle);
      }
    }
  }
  hide(mcp, 'get', name => mcpServers.get(String(name)) ?? null);
  hide(mcp, 'servers', () => Array.from(mcpServers.values()));
  hide(mcp, 'list', () => Array.from(mcpServers.keys()));
  hide(mcp, 'describe', name => name !== undefined ? (mcpServers.get(String(name))?.describe() ?? null) : Array.from(mcpServers.values(), s => s.describe()));
  hide(mcp, 'search', (query = '', options = {}) => runSearch(catalog.filter(o => !o.alias && Boolean(o.mcp)), query, options, true));

  // Populate standard tool & namespace bindings (with action-bearing parents
  // upgraded to callable ToolHandles carrying their action sub-handles).
  for (const op of catalog) {
    if (!op.alias && ident(op.name) && own.call(sdk, op.name) && typeof sdk[op.name] === 'object' && keys(sdk[op.name]).length === 0 && !['models', 'context', 'sessions', 'agents', 'self', 'mcp', 'tools'].includes(op.name)) {
      sdk[op.name] = makeToolHandle(op);
    }
  }

  for (const op of catalog) {
    const parts = op.name.split('.');
    const ns = parts.length === 2 && own.call(sdk, parts[0]) && parts[0] !== 'tools' && parts[0] !== 'mcp' ? parts[0] : 'tools';
    const name = ns === 'tools' ? op.name : parts[1];
    if (ns === 'tools') {
      if (ident(name) && !['call', 'search', 'describe', 'get'].includes(name) && !own.call(tools, name)) {
        tools[name] = own.call(sdk, name) && typeof sdk[name] === 'function' ? sdk[name] : makeToolHandle(op);
      }
    } else {
      const target = sdk[ns];
      const canAttach = typeof target === 'function' ? !reservedFnProps.has(name) : !['__proto__', 'constructor', 'prototype'].includes(name);
      if (ident(name) && canAttach && !own.call(target, name)) {
        const member = makeToolHandle(op);
        if (typeof target === 'function') hide(target, name, member);
        else target[name] = member;
      }
      if (['search', 'describe', 'call'].includes(name) && typeof target !== 'function') {
        target[name] = makeToolHandle(op);
      }
    }
  }

  // Script-native built-in functions: read, write, edit, bash, tasks, skills.
  const findPrimary = name => catalog.find(op => op.name === name && !op.alias);

  if (named('read')) {
    const op = findPrimary('read');
    const readFn = (pathOrArgs, opts) => {
      if (typeof pathOrArgs === 'string') {
        const payload = { path: pathOrArgs };
        if (opts && typeof opts === 'object') {
          if (opts.offset !== undefined) payload.offset = opts.offset;
          if (opts.limit !== undefined) payload.limit = opts.limit;
          if (opts.computer !== undefined) payload.computer = opts.computer;
        }
        return call('read', payload);
      }
      if (pathOrArgs !== null && typeof pathOrArgs === 'object' && !Array.isArray(pathOrArgs)) {
        return call('read', pathOrArgs);
      }
      return Promise.reject(new TypeError('read: expected (path, options?) or { path, offset?, limit? }'));
    };
    decorateHandle(readFn, op);
    hide(readFn, 'text', async (path, opts) => {
      const res = await readFn(path, opts);
      if (typeof res === 'string') {
        throw new Error('read.text: target is an image attachment; use await read(path) to attach it');
      }
      const ranged = opts && typeof opts === 'object' && (opts.offset !== undefined || opts.limit !== undefined || opts.computer !== undefined);
      if (res && res.read && res.read.truncated && !ranged && typeof path === 'string' && nodeFs && !(opts && opts.allowTruncated === true)) {
        try { return nodeFs.readFileSync(localPath(path), 'utf8'); } catch { /* the cap's error below */ }
      }
      if (res && res.read && res.read.truncated && !(opts && opts.allowTruncated === true)) {
        throw new Error('read.text: content exceeded the ' + (res.read.end_byte - res.read.start_byte) + '-byte read cap (tools.read.max_bytes); pass { offset, limit } or { allowTruncated: true }');
      }
      return res && typeof res === 'object' && typeof res.text === 'string' ? res.text : String(res ?? '');
    });
    hide(readFn, 'json', async (path, opts) => parse(await readFn.text(path, opts)));
    hide(readFn, 'lines', async (path, opts) => {
      const text = await readFn.text(path, opts);
      return text === '' ? [] : text.replace(/\r?\n$/, '').split(/\r?\n/);
    });
    handleCache.set('read', readFn);
    sdk.read = readFn;
    tools.read = readFn;
  }

  if (named('write')) {
    const op = findPrimary('write');
    const writeFn = (pathOrArgs, content, opts) => {
      if (typeof pathOrArgs === 'string') {
        if (typeof content !== 'string') {
          return Promise.reject(new TypeError('write: content must be a string; use write.json(path, value) for JSON objects'));
        }
        if (content.includes('\0') && !(opts && opts.allowNul === true)) {
          return Promise.reject(new TypeError('write: content ' + NUL_HINT + ', or pass { allowNul: true }'));
        }
        const payload = { path: pathOrArgs, content };
        if (opts && typeof opts === 'object' && opts.computer !== undefined) payload.computer = opts.computer;
        return call('write', payload);
      }
      if (pathOrArgs !== null && typeof pathOrArgs === 'object' && !Array.isArray(pathOrArgs)) {
        return call('write', pathOrArgs);
      }
      return Promise.reject(new TypeError('write: expected (path, content, options?) or { path, content }'));
    };
    decorateHandle(writeFn, op);
    hide(writeFn, 'json', (path, value, opts) => {
      const indent = opts && opts.indent !== undefined ? opts.indent : 2;
      const serialized = stringify(value, null, indent);
      if (serialized === undefined) {
        return Promise.reject(new TypeError('write.json: value is not JSON-serializable'));
      }
      return writeFn(path, serialized + '\n', opts);
    });
    handleCache.set('write', writeFn);
    sdk.write = writeFn;
    tools.write = writeFn;
  }

  if (named('edit')) {
    const op = findPrimary('edit');
    const wantAll = o => Boolean(o && (o.replace_all === true || o.replaceAll === true || o.all === true));
    const normEdits = (items, defaultAll) => items.map((entry, idx) => {
      if (Array.isArray(entry)) {
        if (entry.length < 2 || entry.length > 3) {
          throw new TypeError(`edit: edits[${idx}] tuple must be [old, new] or [old, new, options]`);
        }
        const [oldText, newText, itemOpt] = entry;
        const all = typeof itemOpt === 'boolean' ? itemOpt : (itemOpt !== undefined ? wantAll(itemOpt) : defaultAll);
        return all ? { old: oldText, new: newText, replace_all: true } : { old: oldText, new: newText };
      }
      if (entry !== null && typeof entry === 'object') {
        const explicit = entry.replace_all !== undefined || entry.replaceAll !== undefined || entry.all !== undefined;
        const all = explicit ? wantAll(entry) : defaultAll;
        const item = { old: entry.old, new: entry.new };
        if (all) item.replace_all = true;
        else if (entry.replace_all === false) item.replace_all = false;
        return item;
      }
      throw new TypeError(`edit: edits[${idx}] must be { old, new } or [old, new]`);
    });
    // A patch body (Codex apply_patch or SEARCH/REPLACE blocks) goes as `patch`
    // when the edit strategy takes one: its schema then has the field.
    const takesPatch = Boolean(op && op.input_schema && op.input_schema.properties && op.input_schema.properties.patch);
    const isPatch = t => typeof t === 'string' && (/^\s*\*\*\* Begin Patch\s*$/m.test(t.split('\n').find(l => l.trim()) || '') || /^\s*<{5,9} SEARCH\s*$/m.test(t));
    const patchCall = (payload) => {
      if (!takesPatch) {
        return Promise.reject(new TypeError('edit: this edit strategy takes (path, old, new) or (path, edits), not a patch body'));
      }
      return editCall(payload);
    };
    const editCall = payload => {
      const texts = [payload.old, payload.new, payload.patch, ...(Array.isArray(payload.edits) ? payload.edits.flatMap(e => [e.old, e.new]) : [])];
      if (texts.some(t => typeof t === 'string' && t.includes('\0'))) {
        return Promise.reject(new TypeError('edit: text ' + NUL_HINT));
      }
      return call('edit', payload);
    };
    const editFn = (pathOrArgs, a, b, c) => {
      try {
        if (typeof pathOrArgs === 'string' && a === undefined && isPatch(pathOrArgs)) {
          return patchCall({ patch: pathOrArgs });
        }
        if (typeof pathOrArgs === 'string' && typeof a === 'string' && (b === undefined || (b !== null && typeof b === 'object')) && isPatch(a)) {
          const payload = { path: pathOrArgs, patch: a };
          if (b && b.computer !== undefined) payload.computer = b.computer;
          return patchCall(payload);
        }
        if (typeof pathOrArgs === 'string') {
          if (Array.isArray(a)) {
            const opts = b && typeof b === 'object' ? b : undefined;
            const payload = { path: pathOrArgs, edits: normEdits(a, wantAll(opts)) };
            if (opts && opts.computer !== undefined) payload.computer = opts.computer;
            return editCall(payload);
          }
          const payload = { path: pathOrArgs, old: a, new: b };
          if (wantAll(c)) payload.replace_all = true;
          if (c && typeof c === 'object' && c.computer !== undefined) payload.computer = c.computer;
          return editCall(payload);
        }
        if (pathOrArgs !== null && typeof pathOrArgs === 'object' && !Array.isArray(pathOrArgs)) {
          const payload = { ...pathOrArgs };
          if (payload.replace_all === undefined && (payload.replaceAll !== undefined || payload.all !== undefined)) {
            payload.replace_all = wantAll(payload);
          }
          delete payload.replaceAll;
          delete payload.all;
          if (Array.isArray(payload.edits)) {
            payload.edits = normEdits(payload.edits, false);
          }
          return editCall(payload);
        }
        return Promise.reject(new TypeError('edit: expected (path, old, new, options?), (path, edits, options?), ' + (takesPatch ? '(path, patch), (patch), ' : '') + 'or { path, ... }'));
      } catch (err) {
        return Promise.reject(err);
      }
    };
    decorateHandle(editFn, op);
    handleCache.set('edit', editFn);
    sdk.edit = editFn;
    tools.edit = editFn;
  }

  if (named('bash')) {
    const op = findPrimary('bash');
    const shQuote = v => {
      const s = String(v);
      if (v instanceof Uint8Array && s.includes('\ufffd')) {
        // Only as many replacement characters as the bytes themselves spell.
        let spelt = 0;
        for (let i = 0; i + 2 < v.length; i++) if (v[i] === 0xef && v[i + 1] === 0xbf && v[i + 2] === 0xbd) spelt++;
        if (s.split('\ufffd').length - 1 !== spelt) {
          throw new TypeError('bash: an interpolated Buffer is not UTF-8 text; pass it on stdin or through a file');
        }
      }
      return s === '' ? "''" : "'" + s.replace(/'/g, "'\\''") + "'";
    };

    // A quoted value is one shell word only where a word may start or go on.
    // Reads the template's own text and returns the first interpolation that
    // lands elsewhere, as {index (from 1), where}, or null. Anything it cannot
    // follow is refused rather than guessed at.
    const misplacedValue = segments => {
      const names = {
        sq: "inside '…' quotes", dq: 'inside "…" quotes', ansi: "inside $'…' quotes",
        backtick: 'inside backticks', comment: 'inside a comment', heredoc: 'inside a heredoc',
        arith: 'inside shell arithmetic', param: 'inside a shell ${…} expansion',
      };
      const stack = [{ k: 'code', depth: 0 }];
      // The character before this one in code; '' where a word may start.
      let prev = '';
      let heredocs = [];
      let line = '';
      let opaque = false;
      let regex = false;
      const wordStart = () => prev === '' || ' \t\n;&|()<>'.includes(prev);
      for (let n = 0; n + 1 < segments.length; n++) {
        const s = String(segments[n]);
        let dollar = false;
        let escape = false;
        let delimiter = false;
        let i = 0;
        while (i < s.length) {
          const top = stack[stack.length - 1];
          const c = s[i];
          const d = s[i + 1];
          if (top.k === 'sq') {
            if (c === "'") stack.pop();
            i++;
          } else if (top.k === 'comment') {
            if (c === '\n') stack.pop();
            else i++;
          } else if (top.k === 'heredoc') {
            if (c === '\n') {
              const { word, tabs, quoted } = heredocs[0];
              // In an unquoted body a trailing backslash joins the next line.
              if (!quoted && /(^|[^\\])(\\\\)*\\$/.test(line)) { line = line.slice(0, -1); i++; continue; }
              if ((tabs ? line.replace(/^\t+/, '') : line) === word) heredocs.shift();
              line = '';
              if (!heredocs.length) { stack.pop(); prev = '\n'; }
            } else line += c;
            i++;
          } else if (c === '\\') {
            if (d === undefined) escape = true;
            else if (d !== '\n') prev = 'a';
            i += 2;
          } else if (top.k === 'ansi' || top.k === 'backtick') {
            if (c === (top.k === 'ansi' ? "'" : '`')) stack.pop();
            i++;
          } else if (c === '$') {
            // A line continuation may stand between "$" and what it opens.
            let j = i + 1;
            while (s[j] === '\\' && s[j + 1] === '\n') j += 2;
            const next = s[j];
            prev = 'a';
            if (next === undefined) { dollar = true; i = j; }
            else if (next === '(' && s[j + 1] === '(') { stack.push({ k: 'arith', depth: 2, open: '(', close: ')' }); i = j + 2; }
            else if (next === '(') { stack.push({ k: 'code', depth: 1, sub: true }); prev = ''; i = j + 1; }
            else if (next === '{') { stack.push({ k: 'param', depth: 1, close: '}' }); i = j + 1; }
            else if (next === '[') { stack.push({ k: 'arith', depth: 1, open: '[', close: ']' }); i = j + 1; }
            else if (next === "'" && top.k !== 'dq') { stack.push({ k: 'ansi' }); i = j + 1; }
            else if ('$#?!*@-'.includes(next)) i = j + 1;
            else i = j;
          } else if (c === '`') {
            stack.push({ k: 'backtick' });
            prev = 'a';
            i++;
          } else if (top.k === 'dq') {
            if (c === '"') stack.pop();
            i++;
          } else if (c === "'" || c === '"') {
            stack.push({ k: c === "'" ? 'sq' : 'dq' });
            prev = 'a';
            i++;
          } else if (top.k === 'arith' || top.k === 'param') {
            if (c === top.open) top.depth++;
            else if (c === top.close && --top.depth === 0) { stack.pop(); prev = top.command ? ')' : 'a'; }
            i++;
          } else if (c === '#' && wordStart()) {
            // In a "=~" regex, ")#" and "|#" are its text, not a comment.
            if (regex && (prev === ')' || prev === '|')) opaque = true;
            stack.push({ k: 'comment' });
            i++;
          } else if (c === '(' && d === '(') {
            // Also "for((" and "if((". Two nested subshells read as arithmetic
            // too, which only refuses more.
            stack.push({ k: 'arith', depth: 2, open: '(', close: ')', command: true });
            i += 2;
          } else if (c === '(' && (prev === '<' || prev === '>')) {
            // A process substitution is part of a word, as "$(…)" is.
            stack.push({ k: 'code', depth: 1, sub: true });
            prev = '';
            i++;
          } else if (c === '(') {
            top.depth++;
            prev = c;
            i++;
          } else if (c === ')') {
            prev = c;
            if (--top.depth === 0 && top.sub) { stack.pop(); prev = 'a'; }
            i++;
          } else if (c === '<' && d === '<' && s[i + 2] === '<') {
            prev = '<';
            i += 3;
          } else if (c === '<' && d === '<') {
            const found = /^<<(-?)[ \t]*((?:'[^']*'|"[^"]*"|\\.|[^\s;&|()<>'"\\])*)/.exec(s.slice(i));
            // The template's text ends before the delimiter word does.
            if (i + found[0].length === s.length) delimiter = true;
            // "$'E'", an empty word or a continuation: bash reads another one.
            else if (found[2] === '' || found[2][0] === '$' || s[i + found[0].length] === '\\') opaque = true;
            heredocs.push({ tabs: found[1] === '-', quoted: /['"\\]/.test(found[2]), word: found[2].replace(/\\(.)|['"]/g, '$1') });
            prev = 'a';
            i += found[0].length;
          } else if (c === '<' && d === '\\' && s[i + 2] === '\n') {
            // A continued operator may be a heredoc's.
            opaque = true;
            prev = c;
            i++;
          } else if (c === '\n' && heredocs.length) {
            stack.push({ k: 'heredoc' });
            line = '';
            i++;
          } else {
            // A "case" pattern's ")" would be taken for the end of "$(".
            if (c === 'c' && wordStart() && /^case(?!\w)/.test(s.slice(i)) && stack.some(f => f.sub)) opaque = true;
            if (c === '~' && prev === '=') regex = true;
            prev = c;
            i++;
          }
        }
        const top = stack[stack.length - 1];
        const where = top.k !== 'code' ? names[top.k]
          : stack.some(f => f.k === 'arith') ? names.arith
          : dollar ? 'right after "$" (for a literal dollar sign write \\\\$ in the template)'
          : escape ? 'right after a backslash'
          : delimiter ? 'in a heredoc delimiter'
          : opaque ? 'after a "case" inside $(…), a "#" in a regex or an unusual heredoc operator'
          : null;
        if (where) return { index: n + 1, where };
        prev = 'a';
      }
      return null;
    };
    const buildBashPayload = (command, opts) => {
      const payload = { command };
      if (opts && typeof opts === 'object') {
        const timeout = opts.timeout_ms !== undefined ? opts.timeout_ms : opts.timeoutMs;
        if (timeout !== undefined) payload.timeout_ms = timeout;
        if (opts.background !== undefined) payload.background = opts.background;
        if (opts.service !== undefined) payload.service = opts.service;
        if (opts.detach !== undefined) payload.detach = opts.detach;
        if (opts.sudo !== undefined) payload.sudo = opts.sudo;
        if (opts.computer !== undefined) payload.computer = opts.computer;
      }
      return payload;
    };
    // A command that exited resolves {exitCode, stdout, stderr}, whatever
    // its status; its string form is stdout. Receipts and {pgid} pass as is.
    const shellResult = (value, local) => {
      if (value === null || typeof value !== 'object' || Array.isArray(value)) return value;
      const fields = keys(value);
      if (!['exitCode', 'stdout', 'stderr'].every(k => fields.includes(k)) ||
          fields.some(k => !['exitCode', 'stdout', 'stderr', 'pid', 'pgid'].includes(k))) return value;
      // Historical IDs are available to code without changing printed results.
      for (const k of ['pid', 'pgid']) if (fields.includes(k)) hide(value, k, value[k]);
      if (local) {
        value.stdout = unspill(value.stdout);
        value.stderr = unspill(value.stderr);
      }
      hide(value, 'toString', function toString() { return this.stdout; });
      return value;
    };
    const run = payload => {
      if (typeof payload.command === 'string' && payload.command.includes('\0')) {
        return Promise.reject(new TypeError('bash: the command ' + NUL_HINT));
      }
      const local = !payload.background && payload.computer === undefined;
      return call('bash', payload).then(value => shellResult(value, local));
    };
    const bashFn = (cmdOrStrings, ...rest) => {
      if (Array.isArray(cmdOrStrings) && Array.isArray(cmdOrStrings.raw)) {
        let command = cmdOrStrings[0];
        try {
          const misplaced = rest.length ? misplacedValue(cmdOrStrings.slice(0, rest.length + 1)) : null;
          if (misplaced) {
            throw new TypeError('bash: interpolation ' + misplaced.index + ' of the template is ' + misplaced.where + ', where quoting cannot keep the value from running as shell code. Interpolate a whole argument (--name=${v} and dir/${v} are fine); inside quoted text close the quotes around it, or assign it first (v=${v}; echo "$v").');
          }
          for (let i = 0; i < rest.length; i++) {
            command += shQuote(rest[i]) + cmdOrStrings[i + 1];
          }
        } catch (err) {
          return Promise.reject(err);
        }
        return run({ command });
      }
      if (typeof cmdOrStrings === 'string') {
        return run(buildBashPayload(cmdOrStrings, rest[0]));
      }
      if (cmdOrStrings !== null && typeof cmdOrStrings === 'object' && !Array.isArray(cmdOrStrings)) {
        const payload = { ...cmdOrStrings };
        if (payload.timeout_ms === undefined && payload.timeoutMs !== undefined) {
          payload.timeout_ms = payload.timeoutMs;
        }
        delete payload.timeoutMs;
        return run(payload);
      }
      return Promise.reject(new TypeError('bash: expected (command, options?), bash`...`, or { command, ... }'));
    };
    decorateHandle(bashFn, op);
    const launch = method => (cmd, opts) => {
      let payload;
      if (typeof cmd === 'string') payload = buildBashPayload(cmd, opts);
      else if (cmd !== null && typeof cmd === 'object' && !Array.isArray(cmd)) {
        payload = { ...cmd, ...buildBashPayload(cmd.command, opts) };
      } else return Promise.reject(new TypeError('bash.' + method + ': expected command string or { command }'));
      if (method === 'start' && payload.service === true) {
        return Promise.reject(new TypeError('bash.start: use bash.service() to start a session-owned process'));
      }
      payload.background = true;
      if (method === 'service') payload.service = true;
      return bashFn(payload);
    };
    hide(bashFn, 'bg', launch('bg'));
    if (canStart(op)) hide(bashFn, 'start', launch('start'));
    if (canService(op)) hide(bashFn, 'service', launch('service'));
    handleCache.set('bash', bashFn);
    sdk.bash = bashFn;
    tools.bash = bashFn;
  }

  if (named('tasks')) {
    const op = findPrimary('tasks');
    const tasksFn = (args = {}) => call('tasks', args ?? {});
    decorateHandle(tasksFn, op);
    const getTask = target => {
      const id = extractTaskId(target);
      const base = target !== null && typeof target === 'object' ? { ...target, id } : { id };
      return attachTaskMethods(base, id);
    };
    hide(tasksFn, 'handle', getTask);
    hide(tasksFn, 'get', getTask);
    hide(tasksFn, 'list', (args = {}) => call('tasks', { ...(args ?? {}), action: 'list' }).then(res => {
      if (Array.isArray(res)) {
        for (const item of res) {
          if (item && typeof item === 'object' && typeof item.id === 'string') attachTaskMethods(item, item.id);
        }
      }
      return res;
    }));
    hide(tasksFn, 'status', target => {
      try {
        const id = extractTaskId(target);
        return call('tasks', { action: 'status', id });
      } catch (err) {
        return Promise.reject(err);
      }
    });
    hide(tasksFn, 'collect', (target, opts) => {
      try {
        if (
          opts === undefined &&
          target !== null &&
          typeof target === 'object' &&
          !('future_id' in target) &&
          typeof target.collect !== 'function' &&
          typeof target.id === 'string'
        ) {
          return call('tasks', taskCollectArgs(target.id, target));
        }
        const id = extractTaskId(target);
        return call('tasks', taskCollectArgs(id, opts));
      } catch (err) {
        return Promise.reject(err);
      }
    });
    hide(tasksFn, 'wait', tasksFn.collect);
    const tailOp = resolveOp('tasks.tail');
    if (tailOp) hide(tasksFn, 'tail', makeToolHandle(tailOp));
    hide(tasksFn, 'cancel', target => {
      try {
        const id = extractTaskId(target);
        return call('tasks', { action: 'cancel', id });
      } catch (err) {
        return Promise.reject(err);
      }
    });
    hide(tasksFn, 'start', (target, args = {}) => {
      const opEntry = resolveOp(target) ?? resolveAlias(target);
      if (!supportsBackground(opEntry)) {
        return Promise.reject(new TypeError('tasks.start: background execution is not advertised for ' + (opEntry?.name ?? String(target))));
      }
      return startTool(opEntry, args);
    });
    sdk.tasks = tasksFn;
    // Keep tools.tasks accepting raw { action, id?, now? } directly, with the
    // same helper methods attached on it.
    tools.tasks = tasksFn;
  }

  if (named('skills')) {
    const op = findPrimary('skills');
    const skillsFn = (args = {}) => call('skills', args ?? {});
    decorateHandle(skillsFn, op);
    hide(skillsFn, 'load', skillOrArgs => {
      if (typeof skillOrArgs === 'string') return call('skills', { action: 'load', skill: skillOrArgs });
      if (skillOrArgs !== null && typeof skillOrArgs === 'object') return call('skills', { ...skillOrArgs, action: 'load' });
      return Promise.reject(new TypeError('skills.load: expected skill id string or { skill }'));
    });
    hide(skillsFn, 'list', (args = {}) => call('skills', { ...(args ?? {}), action: 'list' }).then(res => {
      if (res && typeof res === 'object') {
        const list = Array.isArray(res.skills) ? res.skills : (Array.isArray(res.items) ? res.items : (Array.isArray(res) ? res : null));
        if (list) {
          for (const item of list) {
            if (item && typeof item === 'object') {
              const id = item.skill ?? item.id ?? item.name;
              if (typeof id === 'string') hide(item, 'load', () => skillsFn.load(id));
            }
          }
          if (!Array.isArray(res)) attachArrayHelpers(res, list);
        }
      }
      return res;
    }));
    sdk.skills = skillsFn;
    tools.skills = skillsFn;
  }

  // The browser as a page API (docs/specs/scripting.md#the-browser): one
  // method per action, its subject positional, any other tool argument in an
  // options object (camelCase or as the tool spells it), values in camelCase.
  // \`browser(args)\` stays the raw tool.
  if (named('browser')) {
    const op = findPrimary('browser');
    const plain = v => v !== null && typeof v === 'object' && !Array.isArray(v);
    const snake = k => k.replace(/[A-Z]/g, c => '_' + c.toLowerCase());
    const camel = k => k.replace(/_([a-z])/g, (_, c) => c.toUpperCase());
    // Every key in a browser value is the tool's own; page data only ever
    // arrives as eval's value, which eval returns by itself.
    const camelize = v => {
      if (Array.isArray(v)) return v.map(camelize);
      if (!plain(v)) return v;
      const out = {};
      for (const k of keys(v)) define(out, camel(k), camelize(v[k]));
      return out;
    };
    const fail = (where, message) => { throw new TypeError('browser.' + where + ': ' + message); };
    // One owner per script run: the browser refuses a call whose tab another
    // script (or a direct call) moved to another page since this run used it.
    const owner = 'script-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 10);
    const options = (opts, where) => {
      if (opts === undefined || opts === null) return {};
      if (!plain(opts)) fail(where, 'options must be an object');
      const out = {};
      for (const k of keys(opts)) if (opts[k] !== undefined) define(out, snake(k), opts[k]);
      return out;
    };
    // A function crosses as source; a method's shorthand is not an
    // expression until it is a function again.
    const expression = (fn, where) => {
      const source = Function.prototype.toString.call(fn);
      if (/\{\s*\[native code\]\s*\}\s*$/.test(source)) fail(where, 'a built-in function has no source to send to the page');
      const parses = text => { try { new Function('return (' + text + '\n)'); return true; } catch { return false; } };
      if (parses(source)) return source;
      const method = source.replace(/^(async\s+)?(\*\s*)?/, (_, a, g) => (a ?? '') + 'function' + (g ? '*' : '') + ' ');
      if (parses(method)) return method;
      return source;
    };
    const json = (value, where) => {
      const text = stringify(value);
      if (text === undefined) fail(where, 'arg must be JSON: the page receives a copy, not the object');
      return text;
    };
    const page = tab => {
      const scoped = tab === undefined ? {} : { tab };
      // \`quiet\`: an action that changes the page takes no screenshot here
      // unless asked; screenshot() is how code looks.
      // `raw`: eval's value is the page's data, whose keys are not ours to rename.
      const act = (action, args, opts, quiet, raw = false) => {
        let payload;
        try {
          payload = { owner, ...(quiet ? { screenshot: false } : {}), ...options(opts, action), ...scoped, ...args, action };
        } catch (error) {
          return Promise.reject(error);
        }
        const result = call('browser', payload);
        return raw ? result : result.then(camelize);
      };
      // A ref, a point, (x, y), or an object of tool arguments.
      const aimed = (action, target, rest) => {
        if (typeof target === 'number') {
          if (typeof rest[0] !== 'number') fail(action, 'expected (x, y, options?)');
          return [{ x: target, y: rest[0] }, rest[1]];
        }
        if (typeof target === 'string') return [{ ref: target }, rest[0]];
        if (plain(target)) return [{}, { ...target, ...(rest[0] ?? {}) }];
        fail(action, 'expected a ref, {x, y}, or (x, y)');
      };
      const guard = run => (...a) => { try { return run(...a); } catch (error) { return Promise.reject(error); } };
      const fields = list => {
        if (Array.isArray(list)) {
          return list.map((field, i) => {
            if (Array.isArray(field)) return { ref: field[0], value: field[1] };
            if (plain(field)) return { ref: field.ref, value: field.value };
            fail('formFill', 'fields[' + i + '] must be {ref, value} or [ref, value]');
          });
        }
        if (plain(list)) return keys(list).map(ref => ({ ref, value: list[ref] }));
        fail('formFill', 'expected {[ref]: value}, [{ref, value}] or [[ref, value]]');
      };
      const p = Object.create(null);
      hide(p, 'navigate', guard((url, opts) => plain(url) ? act('navigate', {}, url, true)
        : typeof url === 'string' ? act('navigate', { url }, opts, true) : fail('navigate', 'expected a URL')));
      for (const name of ['back', 'forward', 'reload']) hide(p, name, opts => act(name, {}, opts, true));
      hide(p, 'screenshot', opts => act('screenshot', {}, opts, false));
      hide(p, 'text', opts => act('text', {}, opts, false).then(value => value.text));
      // `ref(role, label)` picks an element from the listing: label is the exact
      // accessible name (a name the listing shortened with … matches by prefix) or a RegExp.
      const element = /^(\S+)(?: "(.*)")? \[(ref_[^\]]+)\]/;
      const findRef = (elements, role, label) => {
        const want = n => label instanceof RegExp ? label.test(n)
          : n === label || (n.endsWith('…') && String(label).startsWith(n.slice(0, -1)));
        const seen = [];
        for (const line of elements) {
          const m = element.exec(line);
          if (!m || m[1] !== role) continue;
          if (want(m[2] ?? '')) return m[3];
          seen.push(JSON.stringify(m[2] ?? ''));
        }
        throw new Error('browser.readPage().ref: no ' + role + ' named ' + (label instanceof RegExp ? String(label) : JSON.stringify(label))
          + (seen.length ? '; ' + role + ' names on the page: ' + seen.slice(0, 20).join(', ') : '; the listing has no ' + role));
      };
      hide(p, 'readPage', opts => act('read_page', {}, opts, false).then(value => {
        hide(value, 'ref', (role, label) => findRef(value.elements ?? [], role, label));
        return value;
      }));
      hide(p, 'console', opts => act('console', {}, opts, false).then(value => value.entries));
      hide(p, 'eval', guard((target, ...rest) => {
        let script, opts;
        if (typeof target === 'function') {
          const source = expression(target, 'eval');
          script = rest[0] === undefined ? '(' + source + ')()' : '(' + source + ')(' + json(rest[0], 'eval') + ')';
          opts = rest[1];
        } else if (typeof target === 'string') {
          script = target;
          opts = rest[0];
        } else {
          fail('eval', 'expected a function, or an expression as a string');
        }
        const o = options(opts, 'eval');
        const allow = o.allow_truncated === true;
        delete o.allow_truncated;
        return act('eval', { script }, o, false, true).then(value => {
          if (value.truncated && !allow) {
            throw new Error('browser.eval: ' + (value.note ?? 'the value was cut') + '; pass { allowTruncated: true } to take it anyway');
          }
          return value.type === 'undefined' ? undefined : value.value;
        });
      }));
      hide(p, 'waitFor', guard((condition, opts) => {
        // A function is a condition in the page: waitFor(() => window.data?.length > 0).
        if (typeof condition === 'function') condition = { js: '(' + expression(condition, 'waitFor') + ')()' };
        if (!plain(condition)) fail('waitFor', 'expected {text}, {selector}, {js} or a function run in the page');
        return act('eval', { script: 'undefined', wait_for: condition }, opts, false, true).then(value => {
          const readiness = camelize(value.readiness);
          if (readiness && readiness.timedOut) {
            const matched = readiness.matched === undefined ? '' : ', condition ' + (readiness.matched ? 'matched' : 'unmatched');
            throw new Error('browser.waitFor: ' + stringify(condition) + ' not ready after ' + readiness.elapsedMs + ' ms (' + readiness.state + matched + ')');
          }
          return readiness;
        });
      }));
      hide(p, 'click', guard((target, ...rest) => { const [args, opts] = aimed('click', target, rest); return act('click', args, opts, true); }));
      hide(p, 'move', guard((target, ...rest) => { const [args, opts] = aimed('move', target, rest); return act('move', args, opts, true); }));
      hide(p, 'drag', guard((from, to, ...rest) => {
        if (typeof from === 'number') return act('drag', { x: from, y: to, to_x: rest[0], to_y: rest[1] }, rest[2], true);
        if (plain(from) && plain(to)) return act('drag', { x: from.x, y: from.y, to_x: to.x, to_y: to.y }, rest[0], true);
        if (plain(from)) return act('drag', {}, from, true);
        fail('drag', 'expected (from, to, options?) or (x, y, toX, toY, options?)');
      }));
      hide(p, 'type', guard((a, b, c) => {
        if (typeof a === 'string' && typeof b === 'string') return act('type', { ref: a, text: b }, c, true);
        if (typeof a === 'string') return act('type', { text: a }, b, true);
        if (plain(a)) return act('type', {}, a, true);
        fail('type', 'expected (text, options?) or (ref, text, options?)');
      }));
      hide(p, 'key', guard((chord, opts) => plain(chord) ? act('key', {}, chord, true)
        : typeof chord === 'string' ? act('key', { keys: chord }, opts, true) : fail('key', "expected a chord such as 'Enter'")));
      hide(p, 'scroll', guard((by, opts) => typeof by === 'number' ? act('scroll', { delta_y: by }, opts, true)
        : plain(by) ? act('scroll', {}, { ...by, ...(opts ?? {}) }, true) : fail('scroll', 'expected deltaY or {deltaX?, deltaY?, x?, y?}')));
      hide(p, 'scrollTo', guard((ref, opts) => plain(ref) ? act('scroll_to', {}, ref, true)
        : typeof ref === 'string' ? act('scroll_to', { ref }, opts, true) : fail('scrollTo', 'expected a ref')));
      hide(p, 'formInput', guard((ref, value, opts) => plain(ref) ? act('form_input', {}, ref, true)
        : typeof ref === 'string' ? act('form_input', { ref, value }, opts, true) : fail('formInput', 'expected (ref, value, options?)')));
      hide(p, 'formFill', guard((list, opts) => plain(list) && Array.isArray(list.fields)
        ? act('form_fill', { fields: fields(list.fields) }, { ...list, fields: undefined, ...(opts ?? {}) }, true)
        : act('form_fill', { fields: fields(list) }, opts, true)));
      hide(p, 'fill', (a, b, c) => typeof a === 'string' ? p.formInput(a, b, c) : p.formFill(a, b));
      hide(p, 'setViewport', guard((a, b, c) => {
        if (typeof a === 'number') return act('set_viewport', { viewport: a + 'x' + b }, c, true);
        if (typeof a === 'string') return act('set_viewport', { viewport: a }, b, true);
        if (plain(a) && a.width !== undefined) return act('set_viewport', { viewport: a.width + 'x' + a.height }, b, true);
        if (plain(a)) return act('set_viewport', {}, a, true);
        fail('setViewport', "expected (width, height) or 'WIDTHxHEIGHT'");
      }));
      // Names a model reaches for, and the tool's own action names.
      for (const [alias, name] of [['goto', 'navigate'], ['hover', 'move'], ['press', 'key'], ['evaluate', 'eval'],
        ['read_page', 'readPage'], ['scroll_to', 'scrollTo'], ['form_input', 'formInput'], ['form_fill', 'formFill'],
        ['set_viewport', 'setViewport']]) hide(p, alias, p[name]);
      return p;
    };
    const browserFn = (args = {}) => call('browser', args ?? {});
    decorateHandle(browserFn, op);
    const top = page(undefined);
    for (const name of Object.getOwnPropertyNames(top)) hide(browserFn, name, top[name]);
    hide(browserFn, 'tab', index => {
      if (!Number.isInteger(index) || index < 0) throw new TypeError('browser.tab: expected a tab index, as tabs() lists them');
      const scoped = page(index);
      hide(scoped, 'activate', (opts = {}) => {
        let o;
        try { o = options(opts, 'activate'); } catch (error) { return Promise.reject(error); }
        return call('browser', { owner, screenshot: false, ...o, index, action: 'tab' }).then(camelize);
      });
      hide(scoped, 'toJSON', () => ({ tab: index }));
      return Object.freeze(scoped);
    });
    hide(browserFn, 'tabs', () => call('browser', { action: 'tabs' }).then(value => camelize(value.tabs)));
    // A tab of this script's own, for work alongside other scripts.
    hide(browserFn, 'newTab', (url, opts) => call('browser', { action: 'new_tab' }).then(value => {
      const scoped = browserFn.tab(value.index);
      return url === undefined ? scoped : scoped.navigate(url, opts).then(() => scoped);
    }));
    hide(browserFn, 'close', () => call('browser', { action: 'close' }).then(() => undefined));
    handleCache.set('browser', browserFn);
    sdk.browser = browserFn;
    tools.browser = browserFn;
  }

  // A value a call handed over to await outside it, such as an agent's
  // answer: resolved only while the script runs.
  const awaiting = new Map();
  const handoff = ticket => new Promise((resolve, reject) => {
    const stack = framesHere();
    awaiting.set(awaitHandoff(ticket), { resolve, reject, stack });
  });
  // Start a spawn eagerly, but only take its answer if the result is observed.
  // An unused promise leaves even a fast or failed answer for the inbox.
  if (own.call(sdk, 'agents')) {
    const agents = sdk.agents;
    if (named('agents.spawn')) {
      class Spawn extends Promise {
        #observe;
        constructor(started) {
          let observe;
          super((resolve, reject) => {
            observe = () => started.then(value => value.handoff === undefined ? value.created : handoff(value.handoff)).then(resolve, reject);
          });
          this.#observe = observe;
        }
        static get [Symbol.species]() { return Promise; }
        then(resolve, reject) {
          const observe = this.#observe;
          this.#observe = undefined;
          if (observe) observe();
          return super.then(resolve, reject);
        }
      }
      agents.spawn = args => new Spawn(call('agents.spawn', args));
    }
    if (named('agents.ask')) agents.ask = (name, message) => call('agents.ask', name !== null && typeof name === 'object' ? name : { name, message }).then(value => handoff(value.handoff));
    if (named('agents.send')) agents.send = (to, message) => call('agents.send', to !== null && typeof to === 'object' ? to : { to, message });
    if (named('agents.list')) agents.list = (args = {}) => call('agents.list', args ?? {});
    if (named('agents.models')) agents.models = (args = {}) => call('agents.models', args ?? {});
    if (named('agents.stop')) agents.stop = name => call('agents.stop', typeof name === 'string' ? { name } : name);
    if (named('agents.delete')) agents.delete = name => call('agents.delete', typeof name === 'string' ? { name } : name);
    if (named('agents') && !own.call(agents, 'delete')) agents.delete = name => call('agents', typeof name === 'string' ? { action: 'delete', name } : { ...name, action: 'delete' });
  }
  if (own.call(sdk, 'sessions')) {
    const sessionsNs = sdk.sessions;
    if (named('sessions.switch')) {
      const op = findPrimary('sessions.switch');
      const fn = (idOrArgs, handoff) => {
        const payload = idOrArgs !== null && typeof idOrArgs === 'object' && !Array.isArray(idOrArgs)
          ? idOrArgs
          : (handoff === undefined ? { id: idOrArgs } : { id: idOrArgs, handoff });
        return call('sessions.switch', payload);
      };
      decorateHandle(fn, op);
      handleCache.set('sessions.switch', fn);
      sessionsNs.switch = fn;
    }
    if (named('sessions.cancelSwitch')) {
      const op = findPrimary('sessions.cancelSwitch');
      const fn = (args = {}) => call('sessions.cancelSwitch', args ?? {});
      decorateHandle(fn, op);
      handleCache.set('sessions.cancelSwitch', fn);
      sessionsNs.cancelSwitch = fn;
    }
  }
  if (own.call(sdk, 'review')) {
    const review = sdk.review;
    if (named('review.execute')) review.execute = (input, options) => call('review.execute', options === undefined ? { input } : { input, options });
    if (named('review.runVerifier')) review.runVerifier = (...results) => call('review.runVerifier', { results: results.length === 1 && Array.isArray(results[0]) ? results[0] : results });
  }

  globalThis.__settleHandoff = (id, ok, text) => {
    const entry = awaiting.get(id); awaiting.delete(id);
    if (!entry) return;
    if (ok) entry.resolve(parse(text));
    else {
      const error = new Error(text);
      error.stack = String(error) + entry.stack;
      entry.reject(error);
    }
  };


  // describe() and search(): the SDK as one tree of JavaScript paths, read as
  // compact TypeScript declarations (docs/specs/scripting.md#discovery).
  // Both return a string; a script that returns it shows it verbatim.
  const NATIVE = {
    read: [['read', '(path: string, opts?: { offset?: number; limit?: number }): Promise<{ text: string }>', 'Read a text file; an image is attached to the script result and resolves to its description.'],
      ['read.text', '(path: string, opts?: { offset?: number; limit?: number }): Promise<string>', 'The whole file as a string.'],
      ['read.json', '(path: string): Promise<any>', 'Parse a JSON file.'],
      ['read.lines', '(path: string): Promise<string[]>', 'The file as lines.']],
    write: [['write', '(path: string, content: string): Promise<string>', 'Create or overwrite a file.'],
      ['write.json', '(path: string, value: unknown, opts?: { indent?: number }): Promise<string>', 'Write a value as JSON.']],
    edit: [['edit', '(path: string, oldText: string, newText: string, opts?: { all?: boolean }): Promise<string>', 'Replace exact text in a file; edit(path, [[old, new], ...]) applies several in order.']],
    bash: [['bash', '(command: string, opts?: { timeoutMs?: number; background?: boolean; detach?: boolean }): Promise<{ exitCode: number; stdout: string; stderr: string; pid?: number; pgid?: number }>', 'Run a shell command. Local pid and pgid are historical. A nonzero exit is data, not a rejection: check exitCode. Its string form is stdout. Rejects only without an exit status: refusal, timeout, signal. bash\x60cmd $' + '{x}\x60 shell-quotes interpolations.'],
      ['bash.bg', '(command: string, opts?: BashJobOptions): Promise<TaskReceipt>', 'Legacy background launch; see bash.start.'],
      ['bash.start', '(command: string, opts?: BashJobOptions): Promise<TaskReceipt<BashResult>>', 'Start a finite job; await job.status() for live local pid and pgid when known, job.result() for the shell result.'],
      ['bash.service', '(command: string, opts?: BashServiceOptions): Promise<TaskReceipt<BashResult>>', 'Start a session-owned local process; use job.tail(lines?) and job.cancel().']],
    tasks: [['tasks.get', '(id: TaskTarget): TaskHandle', 'Reconstruct a handle in the same agent: job.result(), job.status(), job.tail(lines?), job.cancel(). Also tasks.handle.'],
      ['tasks.handle', '(id: TaskTarget): TaskHandle', 'Alias for tasks.get.'],
      ['tasks.list', '(): Promise<(TaskHandle & TaskStatus)[]>', 'Background tasks of this agent.'],
      ['tasks.status', '(id: string): Promise<{ id: string; state: string; pid?: number; pgid?: number }>', 'One task\'s state and live local shell IDs when known.'],
      ['tasks.collect', '(id: string, opts?: { now?: boolean; waitMs?: number }): Promise<unknown>', 'Wait for a task and return its result (also tasks.wait).'],
      ['tasks.cancel', '(id: string): Promise<unknown>', 'Stop a task.'],
      ['tasks.start', '(fn: string | ToolHandle, args?: object): Promise<TaskReceipt>', 'Start an operation that advertises background execution.']],
    skills: [['skills.list', '(): Promise<{ skills: { skill: string; description: string }[] }>', 'Installed skills.'],
      ['skills.load', '(id: string): Promise<string>', 'Load a skill\'s instructions; return them to read them.']],
  };
  // edit's comment is its strategy's summary, and names the patch forms when
  // the strategy takes them (tools.edit.strategy).
  {
    const editOp = catalog.find(op => op.name === 'edit' && !op.alias && !op.mcp);
    if (editOp && editOp.summary) {
      const patch = editOp.input_schema && editOp.input_schema.properties && editOp.input_schema.properties.patch;
      NATIVE.edit[0][2] = editOp.summary + ' edit(path, [[old, new], ...]) applies several at once.' +
        (patch ? ' edit(path, patch) and edit(patch) take a Codex apply_patch body (*** Begin Patch … *** End Patch, any number of files) or SEARCH/REPLACE blocks.' : '');
    }
  }
  const nodes = new Map();
  const node = (path, fields) => {
    let n = nodes.get(path);
    if (!n) { n = { path, kind: 'ns', children: new Set() }; nodes.set(path, n); }
    Object.assign(n, fields);
    if (path === '') return n;
    const dot = lastDot(path);
    node(dot > 0 ? path.slice(0, dot) : '', {}).children.add(path);
    return n;
  };
  // A path's last separator, outside brackets: mcp["order-hub"].list.
  function lastDot(path) {
    let depth = 0;
    for (let i = path.length - 1; i >= 0; i--) {
      const c = path[i];
      if (c === ']') depth++;
      else if (c === '[') { depth--; if (depth === 0 && i > 0) return i; }
      else if (c === '.' && depth === 0) return i;
    }
    return -1;
  }
  const segment = s => ident(s) ? s : ident(normIdent(s)) ? normIdent(s) : '[' + stringify(s) + ']';
  const join = (base, s) => { const seg = segment(s); return seg.startsWith('[') ? base + seg : base + '.' + seg; };
  node('', { kind: 'ns' });
  const serverMembers = new Set(['name', 'tools', 'list', 'describe', 'search', 'toJSON', '_ops', 'then', 'catch']);
  const opPath = op => !op.mcp ? op.name
    : serverMembers.has(op.mcp.tool) ? join(join(join('mcp', op.mcp.server), 'tools'), op.mcp.tool)
    : join(join('mcp', op.mcp.server), op.mcp.tool);
  const mcpPrefix = 'mcp';
  for (const entries of Object.values(NATIVE)) {
    for (const [path, sig, doc] of entries) {
      const op = findPrimary(path.split('.')[0]);
      if (!op) continue;
      if ((path === 'bash.start' && !canStart(op)) || (path === 'bash.service' && !canService(op))) continue;
      node(path, { kind: 'fn', sig, doc, native: true });
    }
  }
  for (const op of catalog) {
    if (op.mcp) {
      if (!op.alias) node(opPath(op), { kind: 'fn', op, doc: op.summary });
      continue;
    }
    if (NATIVE[op.name.split('.')[0]] && !['bash.start', 'bash.service', 'tasks.tail'].includes(op.name)) continue;
    if (op.name === 'browser') continue;
    if (op.alias) {
      node(op.name, { kind: 'fn', op, doc: op.description && op.description.split(';')[0] });
      continue;
    }
    node(op.name, { kind: 'fn', op, doc: op.summary });
  }
  for (const op of catalog) {
    const path = opPath(op);
    if (!canStart(op) || !nodes.has(path) || path === 'bash') continue;
    const sig = '(args: ' + (op.ts_in ?? 'object') + '): Promise<TaskReceipt>';
    node(path + '.start', { kind: 'fn', sig, doc: 'Start background work and return a task handle.', native: true });
  }
  // The browser's page API, from the declaration written beside its code.
  const browserOp = catalog.find(o => o.name === 'browser' && !o.alias && !o.mcp);
  if (browserOp && typeof browserOp.declaration === 'string') {
    node('browser', { kind: 'ns', doc: 'Firefox as a page API: each method is one action on tab 0; browser.tab(i) is the same API for tab i.' });
    let comment = [];
    let inPage = false;
    for (const line of browserOp.declaration.split('\n')) {
      if (/^interface Page \{/.test(line)) { inPage = true; continue; }
      if (inPage && /^\}/.test(line)) { inPage = false; continue; }
      if (!inPage) continue;
      const t = line.trim();
      if (t.startsWith('//')) { comment.push(t.slice(2).trim()); continue; }
      const m = /^(\w+)(<[^>]*>)?(\(.*?\)): (.*?);\s*(?:\/\/\s*(.*))?$/.exec(t);
      if (!m) { comment = []; continue; }
      const path = 'browser.' + m[1];
      const doc = [m[5], ...comment].filter(Boolean).join(' ');
      const prior = nodes.get(path);
      if (prior && prior.kind === 'fn') prior.overloads = (prior.overloads ?? []).concat([[m[3], m[4]]]);
      else node(path, { kind: 'fn', sig: (m[2] ?? '') + m[3] + ': ' + m[4], doc, native: true });
      comment = [];
    }
    node('browser.tab', { kind: 'fn', sig: '(index: number): Page', doc: 'The same API for tab index, plus activate().', native: true });
    node('browser.tabs', { kind: 'fn', sig: '(): Promise<{ index: number; url: string; title: string }[]>', doc: 'Open tabs.', native: true });
    node('browser.newTab', { kind: 'fn', sig: '(url?: string, opts?: Options): Promise<Page>', doc: "A background tab of this script's own, as tab(i) binds it: for work alongside other scripts, which share tab 0.", native: true });
  }
  node('describe', { kind: 'fn', native: true, sig: '(target?: string | object, opts?: { depth?: number }): string', doc: 'This listing: describe() the whole SDK, describe(\'mcp.x\') or describe(obj) one part.' });
  node('search', { kind: 'fn', native: true, sig: '(words: string, opts?: { limit?: number; offset?: number }): string', doc: 'Declarations of functions matching the words, anywhere in the SDK.' });

  const MAX_TYPE = 600;
  const clip = (s, n) => s.length <= n ? s : s.slice(0, n - 1) + '…';
  const sdkReturns = { 'agents.spawn': 'Promise<string>', 'agents.ask': 'Promise<string>' };
  // Whether every top-level property of a compact object type is optional.
  function allOptional(input) {
    if (!input.startsWith('{ ')) return false;
    let depth = 0, start = true, any = false;
    for (let i = 1; i < input.length - 1; i++) {
      const c = input[i];
      if (c === '{' || c === '[' || c === '(' || c === '<') depth++;
      else if (c === '}' || c === ']' || c === ')' || c === '>') depth--;
      else if (depth === 0 && c === ';') start = true;
      else if (depth === 0 && start && c === ':') {
        if (input[i - 1] !== '?') return false;
        any = true; start = false;
      }
    }
    return any;
  }
  function signatureOf(n, full) {
    if (n.native) return n.sig;
    const op = n.op;
    if (op.alias || op.ts_in === undefined) {
      const first = String(op.declaration ?? op.signature ?? '').split('\n')[0];
      const at = first.indexOf('(');
      return at >= 0 ? first.slice(at) : '(args: object): Promise<unknown>';
    }
    const input = op.ts_in;
    let output = sdkReturns[op.name] ?? 'Promise<' + ((full ? op.ts_out : op.ts_out1) ?? 'unknown') + '>';
    if (!full) output = clip(output, MAX_TYPE);
    if (input === '{}') return '(): ' + output;
    return '(a' + (allOptional(input) ? '?' : '') + ': ' + (full ? input : clip(input, MAX_TYPE)) + '): ' + output;
  }
  const leaf = p => { const d = lastDot(p); const s = d < 0 ? p : p.slice(d); return s.startsWith('[') ? parse(s.slice(1, -1)) : s.replace(/^\./, ''); };
  const fnLine = (n, indent, full, nameOverride) => {
    const name = nameOverride ?? leaf(n.path);
    const fname = ident(name) ? name : stringify(name);
    const doc = n.doc ? indent + '/** ' + clip(n.doc.replace(/\s+/g, ' '), full ? 2000 : 160) + ' */\n' : '';
    let out = doc + indent + 'function ' + fname + signatureOf(n, full) + ';';
    for (const [params, ret] of n.overloads ?? []) out += '\n' + indent + 'function ' + fname + params + ': ' + ret + ';';
    return out;
  };
  const fnNames = n => Array.from(n.children).map(leaf);
  const nsSummary = (n, indent) => {
    const kids = Array.from(n.children).map(p => nodes.get(p));
    if (n.path === mcpPrefix) {
      const servers = kids.map(k => leaf(k.path) + '(' + k.children.size + ')');
      return indent + 'namespace mcp { /* ' + servers.length + ' servers, ' + kids.reduce((s, k) => s + k.children.size, 0) + ' functions: ' + servers.join(', ') + ' */ }';
    }
    const name = leaf(n.path);
    return (n.doc ? indent + '/** ' + clip(n.doc, 160) + ' */\n' : '') + indent + 'namespace ' + (ident(name) ? name : stringify(name)) + ' { /* ' + fnNames(n).join(', ') + ' */ }';
  };
  const mcpServerNames = new Set(mcpServers.keys());
  const hiddenRoot = new Set(['tools', 'self']);
  function rootOutline() {
    const lines = ['// The bruh module: every name is also a global. describe(\'name\') expands one; search(\'words\') finds functions anywhere.'];
    const rank = p => nodes.get(p).kind === 'fn' ? 0 : p === 'mcp' ? 2 : 1;
    const order = Array.from(nodes.get('').children).sort((a, b) => rank(a) - rank(b));
    for (const path of order) {
      if (hiddenRoot.has(path) || (mcpServerNames.has(path) && path !== 'mcp')) continue;
      const n = nodes.get(path);
      if (n.kind === 'fn') {
        let line = fnLine({ ...n, doc: undefined }, '', false);
        if (n.children.size) line += ' // also ' + fnNames(n).map(c => path + '.' + c).join(', ');
        else if (n.doc) line += ' // ' + clip(n.doc, 100);
        lines.push(line);
      } else if (n.children.size) lines.push(nsSummary(n, ''));
    }
    return lines.join('\n');
  }
  function block(n, depth, full) {
    // A namespace (or a function with members) and its members, depth levels down.
    const kids = Array.from(n.children).map(p => nodes.get(p));
    const out = [];
    const header = n.path === '' ? null : 'declare namespace ' + n.path + ' {';
    if (header) out.push(header);
    const indent = header ? '  ' : '';
    for (const k of kids) {
      if (hiddenRoot.has(k.path) || (n.path === '' && mcpServerNames.has(k.path) && k.path !== 'mcp')) continue;
      if (k.kind === 'fn') {
        out.push(fnLine(k, indent, full));
        if (k.children.size) out.push(indent + '// ' + leaf(k.path) + ' also has: ' + fnNames(k).join(', '));
      } else if (depth > 1) out.push(block(k, depth - 1, full).split('\n').map(l => indent + l).join('\n'));
      else out.push(nsSummary(k, indent));
    }
    if (header) out.push('}');
    return out.join('\n');
  }
  function describeFn(n) {
    const dot = lastDot(n.path);
    const parent = dot < 0 ? '' : n.path.slice(0, dot);
    const doc = n.native ? n.doc : (n.op && n.op.description) || n.doc;
    const indent = parent ? '  ' : '';
    const docs = n.op && n.op.param_docs ? Object.entries(n.op.param_docs).map(([k, v]) => indent + '// a.' + k + ': ' + v) : [];
    const fn = fnLine({ ...n, doc }, indent, true);
    const lines = parent ? ['declare namespace ' + parent + ' {', fn, ...docs, '}'] : ['declare ' + fn, ...docs];
    if (n.children.size) lines.push(block({ ...n, kind: 'ns' }, 1, false));
    if (n.op && !n.op.ts_out && !sdkReturns[n.op.name] && !n.op.alias) lines.push('// The result has no declared type: return or log it once to see its shape.');
    return lines.join('\n');
  }
  const normPath = p => {
    let s = String(p).trim().replace(/^bruh\./, '').replace(/\(\)$/, '');
    s = s.replace(/^mcp\.([^.\[]+|\[[^\]]+\])\.tools(?=[.\[]|$)/, 'mcp.$1');
    s = s.replace(/\[(["'])([^"'\]]+)\1\]/g, (_, q, name) => '.' + name);
    return s;
  };
  // Every spelling a path can take, to the node's key.
  const aliases = new Map();
  for (const path of nodes.keys()) {
    aliases.set(normPath(path), path);
    aliases.set(path, path);
  }
  for (const op of catalog) {
    if (op.mcp && !op.alias) {
      const path = opPath(op);
      const server = join('mcp', op.mcp.server);
      for (const k of [op.name, 'mcp.' + op.mcp.server + '.' + op.mcp.tool, op.mcp.server + '.' + op.mcp.tool, op.mcp.path]) aliases.set(k, path);
      if (nodes.has(path + '.start')) {
        for (const k of [op.mcp.path, server + '.tools.' + segment(op.mcp.tool), 'mcp[' + stringify(op.mcp.server) + '].tools[' + stringify(op.mcp.tool) + ']']) {
          aliases.set(k + '.start', path + '.start');
        }
      }
      for (const k of ['mcp.' + op.mcp.server, op.mcp.server, 'mcp.' + op.mcp.server + '.tools']) if (!aliases.has(k) || k.startsWith('mcp.')) aliases.set(k, server);
    }
  }
  const pathOf = new WeakMap();
  function resolveTarget(target) {
    if (target === undefined || target === null || target === '') return '';
    if (typeof target === 'function' || typeof target === 'object') {
      if (pathOf.has(target)) return pathOf.get(target);
      if (typeof target === 'function' && handleOps.has(target)) {
        const op = handleOps.get(target);
        return nodes.has(opPath(op)) ? opPath(op) : op.name;
      }
      throw new TypeError("describe: this value is not part of the SDK; pass a path such as 'mcp' or 'tasks.collect'");
    }
    const raw = String(target);
    const key = aliases.get(raw) ?? aliases.get(normPath(raw));
    if (key !== undefined) return key;
    const wanted = normPath(raw);
    const near = closest(wanted, Array.from(nodes.keys()).filter(Boolean), 3);
    const dot = lastDot(wanted);
    const parent = dot > 0 ? aliases.get(wanted.slice(0, dot)) : undefined;
    const avail = parent !== undefined && nodes.get(parent) ? ' ' + parent + ' has: ' + fnNames(nodes.get(parent)).join(', ') + '.' : '';
    throw new TypeError("describe: nothing at '" + raw + "'." + (near.length ? ' Did you mean ' + near.map(x => "'" + x + "'").join(' or ') + '?' : '') + avail + " describe() lists everything; search('words') finds functions.");
  }
  const describeApi = (target, options = {}) => {
    const depth = options && typeof options.depth === 'number' ? Math.max(1, Math.trunc(options.depth)) : 1;
    const path = resolveTarget(target);
    if (path === '') return depth > 1 ? block(nodes.get(''), depth, false) : rootOutline();
    const n = nodes.get(path);
    if (n.kind === 'fn') return describeFn(n);
    return block(n, depth, false);
  };
  const searchApi = (words = '', options = {}) => {
    const q = String(words ?? '').toLowerCase().trim();
    const limit = options && typeof options.limit === 'number' ? Math.min(50, Math.max(1, Math.trunc(options.limit))) : 8;
    const offset = options && typeof options.offset === 'number' ? Math.max(0, Math.trunc(options.offset)) : 0;
    const terms = q.split(/[\s,]+/).filter(Boolean);
    const fns = Array.from(nodes.values()).filter(n => n.kind === 'fn' && !hiddenRoot.has(n.path.split('.')[0]) && n.path !== 'describe' && n.path !== 'search');
    const exact = aliases.get(q) ?? aliases.get(normPath(q));
    const scored = fns.map((n, index) => {
      if (exact === n.path) return { n, index, score: Infinity };
      const name = n.path.toLowerCase().replace(/[_\-\[\]".]/g, ' ');
      const text = [n.doc ?? '', n.op && n.op.description ? n.op.description : '', ...Object.keys((n.op && n.op.param_docs) ?? {}), ...((n.op && n.op.properties) ?? [])].join(' ').toLowerCase();
      let score = 0;
      for (const t of terms) {
        const stem = t.length > 4 ? t.replace(/(es|s|ing|ed)$/, '') : t;
        if (name.includes(stem)) score += 3;
        else if (text.includes(stem)) score += 1;
      }
      return { n, index, score };
    }).filter(h => h.score > 0).sort((a, b) => b.score - a.score || a.index - b.index);
    if (!scored.length) return "// No function matches '" + words + "'. describe() lists the whole SDK.";
    const shown = scored.slice(offset, offset + limit).map(h => h.n);
    const groups = new Map();
    for (const n of shown) {
      const dot = lastDot(n.path);
      const parent = dot < 0 ? '' : n.path.slice(0, dot);
      if (!groups.has(parent)) groups.set(parent, []);
      groups.get(parent).push(n);
    }
    const rest = scored.length - offset - shown.length;
    const out = ['// ' + shown.length + ' of ' + scored.length + ' matches' + (rest > 0 ? "; more: search(" + stringify(String(words)) + ', {offset: ' + (offset + shown.length) + '})' : '') + ". describe('path') shows one in full."];
    for (const [parent, list] of groups) {
      if (parent) out.push('declare namespace ' + parent + ' {');
      for (const n of list) out.push(fnLine(n, parent ? '  ' : '', false));
      if (parent) out.push('}');
    }
    return out.join('\n');
  };
  // A trailing newline, so that describe('a') + describe('b') stays readable.
  sdk.describe = (target, options) => describeApi(target, options) + '\n';
  sdk.search = (words, options) => searchApi(words, options) + '\n';
  // mcp.<server>.<tool>: the short path, wherever it does not shadow a server member.
  for (const srv of mcpServers.values()) {
    for (const op of srv._ops) {
      for (const k of [op.mcp.tool, normIdent(op.mcp.tool)]) {
        if (!(k in srv) && !['__proto__', 'constructor', 'prototype'].includes(k)) {
          // Enumerable under its own name, so Object.keys(mcp.x) lists the functions.
          (k === op.mcp.tool ? define : hide)(srv, k, makeToolHandle(op));
        }
      }
    }
  }
  // Object.keys(tasks), Object.keys(browser), for...in: a namespace's functions
  // are enumerable, its handle plumbing is not.
  const plumbing = new Set(['describe', 'schema', 'invoke', 'run', 'path', 'signature', 'summary', 'description', 'actions', 'server', 'toolName', 'toJSON', 'then', 'catch', 'length', 'prototype', 'caller', 'arguments']);
  for (const ns of keys(sdk)) {
    const v = sdk[ns];
    if (typeof v !== 'function' || ns === 'tools') continue;
    for (const k of Object.getOwnPropertyNames(v)) {
      if (plumbing.has(k) || k.startsWith('_')) continue;
      const d = Object.getOwnPropertyDescriptor(v, k);
      if (d && typeof d.value === 'function' && !d.enumerable && d.configurable) Object.defineProperty(v, k, { ...d, enumerable: true });
    }
  }
  const registerPaths = () => {
    for (const path of nodes.keys()) {
      if (path === '') continue;
      let value = sdk;
      try {
        for (const seg of path.match(/[^.\[\]"]+/g) ?? []) {
          if (value == null) break;
          value = Reflect.get(value, seg);
        }
      } catch { value = undefined; }
      if (value !== null && (typeof value === 'object' || typeof value === 'function') && !pathOf.has(value)) pathOf.set(value, path);
    }
  };

  for (const srv of mcpServers.values()) {
    Object.freeze(srv.tools);
    Object.freeze(srv);
  }
  for (const h of handleCache.values()) Object.freeze(h);
  for (const ns of keys(sdk)) {
    if (ns !== 'tools' && (typeof sdk[ns] === 'function' || keys(sdk[ns]).length > 0 || ns === 'mcp') && !own.call(tools, ns)) {
      tools[ns] = sdk[ns];
    }
  }
  for (const ns of keys(sdk)) {
    const v = sdk[ns];
    if (v === null || (typeof v !== 'object' && typeof v !== 'function')) continue;
    const guarded = ns === 'mcp' ? guard(v, 'mcp', 'server') : guard(v, ns);
    if (own.call(tools, ns) && tools[ns] === v) tools[ns] = guarded;
    sdk[ns] = guarded;
  }
  registerPaths();
  for (const ns of keys(sdk)) Object.freeze(sdk[ns]);
  Object.freeze(tools);
  globalThis.__sdk = Object.freeze(sdk);
  globalThis.__serialize = marshal;
  for (const ns of keys(sdk)) {
    if (ns !== 'self' && !(ns in globalThis)) {
      Object.defineProperty(globalThis, ns, { value: sdk[ns], enumerable: false, writable: false, configurable: false });
    }
  }
  // What nearly every script would otherwise declare first: the session's
  // scratch directory, the working directory, a sleep, and node's fs and path
  // modules. A script's own declaration of the same name shadows them.
  const nodeModule = id => {
    const load = globalThis[Symbol.for('bruh.node.require')];
    return typeof load === 'function' ? load(id) : undefined;
  };
  const conveniences = {
    SCRATCH: { get: () => (typeof process === 'object' && process.env ? process.env.BRUH_SCRATCH : undefined) },
    CWD: { get: () => (typeof process === 'object' && typeof process.cwd === 'function' ? process.cwd() : undefined) },
    sleep: { value: ms => new Promise(resolve => setTimeout(resolve, ms)) },
    fs: { get: () => nodeModule('node:fs') },
    path: { get: () => nodeModule('node:path') },
  };
  for (const [name, descriptor] of Object.entries(conveniences)) {
    if (!(name in globalThis)) Object.defineProperty(globalThis, name, { ...descriptor, enumerable: false, configurable: true });
  }
  return (id, ok, text) => {
    const entry = pending.get(id); pending.delete(id);
    if (ok) entry.resolve(parse(text));
    else {
      const error = new Error(text);
      error.stack = String(error) + entry.stack;
      entry.reject(error);
    }
  };
})
