// Test-only: enough of Node's test/common and assert to run Node's
// test-buffer-*, test-string-decoder* and test-whatwg-encoding-* files in a
// bare realm, before the realm has a global `process` or the modules
// `assert` needs. `run(source)` runs a test file's source and returns
// 'ok', 'skip: ...' or throws.
(() => {
  'use strict';
  const realRequire = globalThis.require;
  const { Buffer } = realRequire('buffer');
  const util = realRequire('util');
  const inspect = (v) => { try { return util.inspect(v); } catch { try { return String(v); } catch { return '[value]'; } } };

  class AssertionError extends Error {
    constructor(message) { super(message); this.name = 'AssertionError'; this.code = 'ERR_ASSERTION'; }
  }
  const typedTag = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), Symbol.toStringTag).get;

  function deepEqual(a, b, strict, seen = new Map()) {
    if (strict ? Object.is(a, b) : (a == b || (a !== a && b !== b))) return true;
    if (typeof a !== 'object' || typeof b !== 'object' || a === null || b === null) return false;
    if (strict && Object.getPrototypeOf(a) !== Object.getPrototypeOf(b)) return false;
    if (Object.prototype.toString.call(a) !== Object.prototype.toString.call(b)) return false;
    if (seen.get(a) === b) return true;
    seen.set(a, b);
    if (ArrayBuffer.isView(a)) {
      if (typedTag.call(a) !== typedTag.call(b)) return false;
      if (a.byteLength !== b.byteLength) return false;
      if (typedTag.call(a) === undefined || typedTag.call(a) === 'Uint8Array' || typedTag.call(a) === 'Int8Array' ||
          typedTag.call(a) === 'Uint8ClampedArray') {
        const x = new Uint8Array(a.buffer, a.byteOffset, a.byteLength);
        const y = new Uint8Array(b.buffer, b.byteOffset, b.byteLength);
        for (let i = 0; i < x.length; i++) if (x[i] !== y[i]) return false;
      } else {
        for (let i = 0; i < a.length; i++) if (!(strict ? Object.is(a[i], b[i]) : a[i] == b[i])) return false;
      }
    } else if (a instanceof ArrayBuffer || (typeof SharedArrayBuffer === 'function' && a instanceof SharedArrayBuffer)) {
      if (a.byteLength !== b.byteLength) return false;
      const x = new Uint8Array(a), y = new Uint8Array(b);
      for (let i = 0; i < x.length; i++) if (x[i] !== y[i]) return false;
      return true;
    } else if (a instanceof Date) {
      if (a.getTime() !== b.getTime()) return false;
    } else if (a instanceof RegExp) {
      if (String(a) !== String(b)) return false;
    } else if (a instanceof Error) {
      if (a.message !== b.message || a.name !== b.name) return false;
    } else if (a instanceof Map) {
      if (a.size !== b.size) return false;
      for (const [k, v] of a) if (!b.has(k) || !deepEqual(v, b.get(k), strict, seen)) return false;
    } else if (a instanceof Set) {
      if (a.size !== b.size) return false;
      for (const v of a) if (!b.has(v)) return false;
    } else if (a instanceof Number || a instanceof String || a instanceof Boolean) {
      if (!Object.is(a.valueOf(), b.valueOf())) return false;
    }
    const keys = (o) => Reflect.ownKeys(o).filter((k) => Object.prototype.propertyIsEnumerable.call(o, k) &&
      !(ArrayBuffer.isView(o) && typeof k === 'string' && /^\d+$/.test(k)));
    const ka = keys(a), kb = keys(b);
    if (ka.length !== kb.length) return false;
    if (Array.isArray(a) && a.length !== b.length) return false;
    for (const k of ka) {
      if (!Object.prototype.propertyIsEnumerable.call(b, k)) return false;
      if (!deepEqual(a[k], b[k], strict, seen)) return false;
    }
    return true;
  }

  const fail = (message, fallback) => {
    if (message instanceof Error) throw message;
    throw new AssertionError(message ?? fallback);
  };

  function matches(error, expected, message) {
    if (expected === undefined) return;
    if (typeof expected === 'function') {
      if (expected.prototype !== undefined && error instanceof expected) return;
      if (Error.isPrototypeOf(expected) || expected === Error) fail(message, `expected ${expected.name}, got ${inspect(error)}`);
      if (expected.call({}, error) === true) return;
      fail(message, `validation function failed for ${inspect(error)}`);
    }
    if (expected instanceof RegExp) {
      if (expected.test(String(error))) return;
      fail(message, `${String(error)} does not match ${expected}`);
    }
    if (typeof expected === 'object' && expected !== null) {
      for (const key of Reflect.ownKeys(expected)) {
        const want = expected[key];
        const got = error[key];
        if (want instanceof RegExp && typeof got === 'string') {
          if (!want.test(got)) fail(message, `${String(key)}: ${inspect(got)} does not match ${want}`);
        } else if (!deepEqual(got, want, true)) {
          fail(message, `${String(key)}: expected ${inspect(want)}, got ${inspect(got)} (${error && error.stack})`);
        }
      }
      return;
    }
  }

  const assert = (value, message) => { if (!value) fail(message, `${inspect(value)} == true`); };
  Object.assign(assert, {
    AssertionError,
    ok: assert,
    fail: (message) => fail(message, 'Failed'),
    strictEqual: (a, b, m) => { if (!Object.is(a, b)) fail(m, `${inspect(a)} !== ${inspect(b)}`); },
    notStrictEqual: (a, b, m) => { if (Object.is(a, b)) fail(m, `${inspect(a)} === ${inspect(b)}`); },
    equal: (a, b, m) => { if (!(a == b || (a !== a && b !== b))) fail(m, `${inspect(a)} != ${inspect(b)}`); },
    notEqual: (a, b, m) => { if (a == b) fail(m, `${inspect(a)} == ${inspect(b)}`); },
    deepStrictEqual: (a, b, m) => { if (!deepEqual(a, b, true)) fail(m, `not deepStrictEqual: ${inspect(a)} vs ${inspect(b)}`); },
    notDeepStrictEqual: (a, b, m) => { if (deepEqual(a, b, true)) fail(m, `deepStrictEqual: ${inspect(a)}`); },
    deepEqual: (a, b, m) => { if (!deepEqual(a, b, false)) fail(m, `not deepEqual: ${inspect(a)} vs ${inspect(b)}`); },
    notDeepEqual: (a, b, m) => { if (deepEqual(a, b, false)) fail(m, `deepEqual: ${inspect(a)}`); },
    match: (s, re, m) => { if (!re.test(s)) fail(m, `${inspect(s)} does not match ${re}`); },
    doesNotMatch: (s, re, m) => { if (re.test(s)) fail(m, `${inspect(s)} matches ${re}`); },
    throws(fn, expected, message) {
      if (typeof expected === 'string') { message = expected; expected = undefined; }
      try { fn(); } catch (error) { matches(error, expected, message); return; }
      fail(message, `Missing expected exception${expected && expected.name ? ` (${expected.name})` : ''}.`);
    },
    doesNotThrow(fn) { fn(); },
    async rejects(promise, expected, message) {
      try { await (typeof promise === 'function' ? promise() : promise); } catch (error) { matches(error, expected, message); return; }
      fail(message, 'Missing expected rejection.');
    },
    async doesNotReject(promise) { await (typeof promise === 'function' ? promise() : promise); },
    ifError(value) { if (value !== null && value !== undefined) throw value; },
  });
  assert.strict = assert;

  const checks = [];
  const exitHandlers = [];
  class Skip extends Error {}
  function mustCallInner(fn, criteria, field) {
    if (typeof fn === 'number') { criteria = fn; fn = () => {}; } else if (fn === undefined) fn = () => {};
    const context = { [field]: criteria, actual: 0, name: fn.name || '<anonymous>' };
    checks.push(context);
    const wrapped = function() { context.actual++; return fn.apply(this, arguments); };
    Object.defineProperties(wrapped, { name: { value: fn.name, configurable: true }, length: { value: fn.length, configurable: true } });
    return wrapped;
  }
  const common = {
    mustCall: (fn, exact = 1) => mustCallInner(fn, exact, 'exact'),
    mustCallAtLeast: (fn, minimum = 1) => mustCallInner(fn, minimum, 'minimum'),
    mustSucceed: (fn, exact) => common.mustCall(function(err, ...args) { assert.ifError(err); if (fn) return fn.apply(this, args); }, exact),
    mustNotCall: (msg) => function mustNotCall() { throw new AssertionError(msg || 'function should not have been called'); },
    skip(msg) { throw new Skip(msg); },
    skipIf(condition, msg) { if (condition) throw new Skip(msg); },
    printSkipMessage() {},
    skipIf32Bits() {},
    expectWarning() {},
    expectsError(validator, exact) {
      return common.mustCall((...args) => {
        const error = args.pop();
        assert.throws(() => { throw error; }, validator);
        return true;
      }, exact);
    },
    invalidArgTypeHelper(input) {
      if (input == null) return ` Received ${input}`;
      if (typeof input === 'function') return ` Received function ${input.name}`;
      if (typeof input === 'object') {
        const name = input.constructor?.name;
        if (typeof name === 'string' && name !== '') return ` Received an instance of ${name}`;
        return ` Received ${util.inspect(input, { depth: -1 })}`;
      }
      let inspected = util.inspect(input, { colors: false });
      if (inspected.length > 28) inspected = `${inspected.slice(inspected, 0, 25)}...`;
      return ` Received type ${typeof input} (${inspected})`;
    },
    getArrayBufferViews(buf) {
      const { buffer, byteOffset, byteLength } = buf;
      const out = [];
      for (const type of [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array,
        ...(typeof Float16Array === 'function' ? [Float16Array] : []), Float32Array, Float64Array, BigInt64Array,
        BigUint64Array, DataView]) {
        const { BYTES_PER_ELEMENT = 1 } = type;
        if (byteLength % BYTES_PER_ELEMENT === 0) out.push(new type(buffer, byteOffset, byteLength / BYTES_PER_ELEMENT));
      }
      return out;
    },
    isDebug: false,
    hasIntl: false,
    hasCrypto: false,
    enoughTestMem: false,
    isWindows: false,
    isLinux: true,
    isMacOS: false,
    isAIX: false,
    isIBMi: false,
    is64Bit: true,
    platformTimeout: (ms) => ms,
  };
  const process = {
    env: {}, argv: ['node', 'test'], execArgv: [], platform: 'linux', arch: 'x64', versions: { node: '26.0.0' },
    features: { debug: false }, emitWarning() {}, nextTick: (fn, ...args) => queueMicrotask(() => fn(...args)),
    on(event, fn) { if (event === 'exit') exitHandlers.push(fn); return process; },
    once(event, fn) { return process.on(event, fn); },
    noDeprecation: false,
    exitCode: undefined,
  };

  function require(id) {
    if (id === '../common' || id === '../../common') return common;
    if (id === 'assert' || id === 'node:assert' || id === 'assert/strict' || id === 'node:assert/strict') return assert;
    return realRequire(id);
  }

  function run(source) {
    const body = source.replace(/^#!.*/, '');
    const fn = (0, eval)(`(function (require, module, exports, __filename, __dirname) {${body}\n})`);
    try {
      fn(require, { exports: {} }, {}, '/test.js', '/');
    } catch (error) {
      if (error instanceof Skip) return `skip: ${error.message}`;
      throw error;
    }
    return 'ok';
  }

  function finish() {
    for (const handler of exitHandlers) handler(0);
    const failed = checks.filter((c) => ('exact' in c ? c.actual !== c.exact : c.actual < c.minimum));
    if (failed.length) throw new AssertionError(`mustCall: ${failed.map((c) => `${c.name} ${c.actual}/${c.exact ?? c.minimum}`).join(', ')}`);
    return 'ok';
  }

  // internal/bootstrap/node.js is not run yet: the library's own process has
  // no emitWarning.
  if (globalThis.process && !globalThis.process.emitWarning) globalThis.process.emitWarning = () => {};
  globalThis.Buffer = Buffer;
  globalThis.process = process;
  globalThis.TextEncoder ??= util.TextEncoder;
  globalThis.TextDecoder ??= util.TextDecoder;
  const { atob, btoa } = realRequire('buffer');
  globalThis.atob ??= atob;
  globalThis.btoa ??= btoa;
  return { run, finish };
})()
