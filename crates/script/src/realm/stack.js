// V8's stack trace API (https://v8.dev/docs/stack-trace-api) on QuickJS-ng,
// as Node's library expects it: `error.stack` is an own accessor that formats
// lazily on first read ("Name: message\n    at ..."), Error.stackTraceLimit is
// a data property read at capture, Error.prepareStackTrace(error, callSites)
// and the embedder's callback (internalBinding('errors')
// .setPrepareStackTraceCallback) receive CallSite objects, and
// Error.captureStackTrace(object, constructorOpt) skips frames up to
// constructorOpt. Ports src/execution/messages.cc, src/execution/isolate.cc
// (CaptureAndSetErrorStack) and src/objects/call-site-info.cc.
//
// QuickJS-ng builds a backtrace when an error is constructed and, when its
// prepareStackTrace hook is a function, hands it call sites from the
// engine's frames. That hook is this file's `capture`, installed once; the
// user-visible Error.prepareStackTrace and Error.stackTraceLimit are plain
// properties as in V8. The patched engine (third_party/rquickjs-sys) gives
// each call site its receiver (getThis), marks async frames ("at async f",
// "at async Promise.all (index n)") and captures as many frames as
// Error.stackTraceLimit asks for. Columns are QuickJS's, which point at a
// different token than V8's.
//
// Evaluated once per realm before Node's per-context scripts, so the
// primordials capture the V8-shaped Error. `isProxy` is native. Returns
// what bindings use.
((isProxy) => {
  'use strict';
  const FILE = 'node:internal/bruh/stack';
  const NativeError = Error;
  const global = globalThis;
  const { apply, defineProperty, deleteProperty, getOwnPropertyDescriptor, getPrototypeOf, isExtensible, ownKeys } = Reflect;
  const uncurry = (fn) => Function.prototype.call.bind(fn);
  const WeakMapGet = uncurry(WeakMap.prototype.get);
  const WeakMapSet = uncurry(WeakMap.prototype.set);
  const MapGet = uncurry(Map.prototype.get);
  const MapSet = uncurry(Map.prototype.set);
  const MapHas = uncurry(Map.prototype.has);
  const SetHas = uncurry(Set.prototype.has);
  const ArrayPush = uncurry(Array.prototype.push);
  const StringSlice = uncurry(String.prototype.slice);
  const StringEndsWith = uncurry(String.prototype.endsWith);
  const StringStartsWith = uncurry(String.prototype.startsWith);
  const RegExpTest = uncurry(RegExp.prototype.test);
  const FunctionToString = uncurry(Function.prototype.toString);
  const SymbolDescription = uncurry(getOwnPropertyDescriptor(Symbol.prototype, 'description').get);
  const BigIntToString = uncurry(BigInt.prototype.toString);
  const ErrorIsError = NativeError.isError;
  const MathTrunc = Math.trunc;
  const SymbolToStringTag = Symbol.toStringTag;
  const isObject = (value) => value !== null && (typeof value === 'object' || typeof value === 'function');

  // QuickJS-ng's own accessors and capture, before they are replaced.
  const setEnginePrepare = getOwnPropertyDescriptor(NativeError, 'prepareStackTrace').set;
  const setEngineLimit = getOwnPropertyDescriptor(NativeError, 'stackTraceLimit').set;
  const engineCapture = NativeError.captureStackTrace;
  // QuickJS-ng's call sites, read through its own CallSite methods.
  let siteFunction, siteFunctionName, siteFileName, siteLine, siteColumn, siteIsNative, siteIsConstructor;
  let siteThis, siteIsAsync, sitePromiseIndex, siteIsStrict;
  {
    apply(setEnginePrepare, NativeError, [(_, sites) => sites]);
    const holder = {};
    engineCapture(holder);
    const proto = getPrototypeOf(holder.stack[0] ?? {});
    const method = (name) => uncurry(proto[name]);
    siteFunction = method('getFunction');
    siteFunctionName = method('getFunctionName');
    siteFileName = method('getFileName');
    siteLine = method('getLineNumber');
    siteColumn = method('getColumnNumber');
    siteIsNative = method('isNative');
    siteIsConstructor = method('isConstructor');
    siteThis = method('getThis');
    siteIsAsync = method('isAsync');
    sitePromiseIndex = method('getPromiseIndex');
    siteIsStrict = method('isStrict');
  }

  const nativeErrorPrototypes = new Set();
  for (const name of ['Error', 'EvalError', 'RangeError', 'ReferenceError', 'SyntaxError', 'TypeError', 'URIError', 'AggregateError', 'SuppressedError', 'InternalError']) {
    if (typeof global[name] === 'function') nativeErrorPrototypes.add(global[name].prototype);
  }

  // Native functions V8 shows a frame for: the standard built-ins. call,
  // apply and Reflect.apply leave no frame in V8; a native function that is
  // no standard built-in is the embedder's (a binding), whose frames V8 does
  // not show either. Type names come from the receiver, as for any frame.
  const HIDDEN = { __proto__: null };
  let owners;
  function builtinOwner(fn) {
    if (owners === undefined) {
      owners = new Map();
      const set = (f, owner) => { if (typeof f === 'function' && !MapHas(owners, f)) MapSet(owners, f, owner); };
      for (const f of [Function.prototype.call, Function.prototype.apply, Reflect.apply, Reflect.construct]) set(f, HIDDEN);
      const members = (holder, typeName) => {
        const owner = { __proto__: null, typeName };
        for (const key of ownKeys(holder)) {
          const d = getOwnPropertyDescriptor(holder, key);
          set(d.value, owner); set(d.get, owner); set(d.set, owner);
        }
      };
      const top = { __proto__: null, typeName: null };
      for (const name of ['eval', 'parseInt', 'parseFloat', 'isNaN', 'isFinite', 'decodeURI', 'decodeURIComponent', 'encodeURI', 'encodeURIComponent', 'escape', 'unescape']) {
        set(global[name], top);
      }
      const constructors = [
        'Object', 'Function', 'Array', 'Number', 'Boolean', 'String', 'Symbol', 'BigInt', 'Date', 'RegExp', 'Promise',
        'Map', 'Set', 'WeakMap', 'WeakSet', 'WeakRef', 'FinalizationRegistry', 'ArrayBuffer', 'SharedArrayBuffer', 'DataView',
        'Proxy', 'Iterator', 'DisposableStack', 'AsyncDisposableStack',
        'Error', 'EvalError', 'RangeError', 'ReferenceError', 'SyntaxError', 'TypeError', 'URIError', 'AggregateError', 'SuppressedError',
        'Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array', 'Int32Array', 'Uint32Array',
        'Float16Array', 'Float32Array', 'Float64Array', 'BigInt64Array', 'BigUint64Array',
      ];
      for (const name of constructors) {
        const C = global[name];
        if (typeof C !== 'function') continue;
        set(C, top);
        if (isObject(C.prototype)) members(C.prototype, name);
        members(C, name);
      }
      const TypedArray = getPrototypeOf(Uint8Array);
      members(TypedArray.prototype, 'TypedArray');
      members(TypedArray, 'TypedArray');
      for (const name of ['Math', 'JSON', 'Reflect', 'Atomics']) if (isObject(global[name])) members(global[name], name);
      const generator = getPrototypeOf(function* () {});
      members(generator.prototype, 'Generator');
      members(getPrototypeOf(async function* () {}).prototype, 'AsyncGenerator');
      members(getPrototypeOf([][Symbol.iterator]()), 'Array Iterator');
    }
    return MapGet(owners, fn);
  }

  // One frame of a trace, from QuickJS-ng's call site `site`, or null when
  // V8 shows no frame for it. Type and method names are found from the
  // receiver when first asked for (see typeName, methodName).
  const UNKNOWN = { __proto__: null };
  function frameOf(sites, index) {
    const site = sites[index];
    const fn = siteFunction(site);
    const name = siteFunctionName(site);
    const isConstructor = siteIsConstructor(site);
    const isAsync = siteIsAsync(site);
    const promiseIndex = sitePromiseIndex(site);
    const frame = {
      __proto__: null, fn, receiver: siteThis(site), fileName: null, line: null, column: null, functionName: name,
      typeName: UNKNOWN, methodName: UNKNOWN, isConstructor, isEval: false, evalOrigin: undefined,
      isAsync, promiseIndex, isNative: false, strict: siteIsStrict(site),
    };
    if (promiseIndex !== null) return frame;
    if (siteIsNative(site)) {
      const owner = builtinOwner(fn);
      if (owner === undefined || owner === HIDDEN) return null;
      frame.isNative = true;
      return frame;
    }
    const fileName = siteFileName(site);
    if (fileName === FILE) return null;
    // QuickJS-ng names eval code and new Function bodies `<input>`, and
    // top-level code `<eval>`.
    const isEval = fileName === '<input>';
    if (name === '<eval>') {
      frame.functionName = isEval ? 'eval' : null;
      if (isEval) frame.receiver = undefined;
    }
    frame.fileName = isEval ? undefined : fileName;
    frame.line = siteLine(site);
    frame.column = siteColumn(site);
    frame.isEval = isEval;
    if (isEval) frame.evalOrigin = evalOrigin(sites, index);
    return frame;
  }

  // CallSiteInfo::IsToplevel and IsMethodCall.
  const isToplevel = (frame) => frame.receiver === undefined || frame.receiver === null || frame.receiver === global;
  const isMethodCall = (frame) => !isToplevel(frame) && !frame.isConstructor;

  // A property's value, getter or setter is `fn` (CheckMethodName), read
  // without running JavaScript.
  function holdsMethod(object, key, fn) {
    const d = getOwnPropertyDescriptor(object, key);
    return d !== undefined && (d.value === fn || d.get === fn || d.set === fn);
  }
  const ownDataProperty = (object, key) => {
    const d = getOwnPropertyDescriptor(object, key);
    return d === undefined ? undefined : d.value;
  };
  const functionDebugName = (fn) => {
    const name = ownDataProperty(fn, 'name');
    return typeof name === 'string' ? name : '';
  };

  // JSReceiver::GetConstructorName: the constructor that made it (the
  // nearest `constructor` on its prototype chain, as V8's map records it),
  // else its Symbol.toStringTag, else its class name. Data properties only;
  // a proxy ends the walk.
  function constructorName(object) {
    for (let current = getPrototypeOf(object); current !== null && !isProxy(current); current = getPrototypeOf(current)) {
      const ctor = ownDataProperty(current, 'constructor');
      if (typeof ctor === 'function') {
        const name = functionDebugName(ctor);
        if (name.length !== 0 && name !== 'Object') return name;
        break;
      }
    }
    for (let current = object; current !== null && !isProxy(current); current = getPrototypeOf(current)) {
      const tag = ownDataProperty(current, SymbolToStringTag);
      if (tag !== undefined) {
        if (typeof tag === 'string') return tag;
        break;
      }
    }
    return typeof object === 'function' ? 'Function' : 'Object';
  }

  // CallSiteInfo::GetTypeName.
  function typeName(frame) {
    if (frame.typeName !== UNKNOWN) return frame.typeName;
    let name = null;
    if (isMethodCall(frame)) {
      const receiver = Object(frame.receiver);
      if (isProxy(receiver)) {
        name = 'Proxy';
      } else {
        if (typeof receiver === 'function') name = functionDebugName(receiver);
        if (!name) name = constructorName(receiver);
      }
    }
    return frame.typeName = name;
  }

  // CallSiteInfo::GetMethodName: the key under which the receiver or its
  // prototype chain holds the function, its own name first, else the one
  // enumerable key that does.
  function methodName(frame) {
    if (frame.methodName !== UNKNOWN) return frame.methodName;
    let result = null;
    const { receiver, fn } = frame;
    if (receiver !== undefined && receiver !== null && typeof fn === 'function') {
      const object = Object(receiver);
      let name = functionDebugName(fn);
      if (StringStartsWith(name, 'get ') || StringStartsWith(name, 'set ')) name = StringSlice(name, 4);
      if (name.length !== 0) {
        for (let current = object; current !== null && !isProxy(current); current = getPrototypeOf(current)) {
          if (getOwnPropertyDescriptor(current, name) === undefined) continue;
          if (holdsMethod(current, name, fn)) result = name;
          break;
        }
      }
      if (result === null) {
        search: for (let current = object; current !== null && !isProxy(current); current = getPrototypeOf(current)) {
          const keys = ownKeys(current);
          for (let i = 0; i < keys.length; i++) {
            const key = keys[i];
            if (typeof key !== 'string') continue;
            const d = getOwnPropertyDescriptor(current, key);
            if (!d.enumerable || !(d.value === fn || d.get === fn || d.set === fn)) continue;
            if (result !== null) { result = null; break search; }
            result = key;
          }
        }
      }
    }
    return frame.methodName = result;
  }

  // CallSiteInfo::GetEvalOrigin: "eval at <caller> (<caller's position>)",
  // the caller being the first frame below that is not eval code.
  function evalOrigin(sites, index) {
    for (let i = index + 1; i < sites.length; i++) {
      const site = sites[i];
      if (siteIsNative(site)) continue;
      const fileName = siteFileName(site);
      if (fileName === '<input>' || fileName === FILE) continue;
      let name = siteFunctionName(site);
      if (name === '<eval>' || name === null || name === '') name = '<anonymous>';
      return `eval at ${name} (${fileName}:${siteLine(site)}:${siteColumn(site)})`;
    }
    return 'eval at <anonymous>';
  }

  // Error.stackTraceLimit as Isolate::GetStackTraceLimit reads it: a data
  // property holding a number, else no stack at all (-1).
  function traceLimit() {
    const d = getOwnPropertyDescriptor(NativeError, 'stackTraceLimit');
    if (d === undefined || typeof d.value !== 'number') return -1;
    const limit = d.value;
    return limit > 0 ? (limit < 2147483647 ? MathTrunc(limit) : 2147483647) : 0;
  }

  // The frames for an error being constructed skip up to and including its
  // new.target's constructor (FrameSkipMode SKIP_UNTIL_SEEN), so a subclass
  // constructor is no frame of its own errors. new.target is the constructor
  // whose prototype the new error has.
  function constructedFrom(error, sites) {
    const proto = getPrototypeOf(error);
    if (SetHas(nativeErrorPrototypes, proto)) return 0;
    for (let i = 0; i < sites.length; i++) {
      if (!siteIsConstructor(sites[i])) continue;
      const fn = siteFunction(sites[i]);
      const d = typeof fn === 'function' ? getOwnPropertyDescriptor(fn, 'prototype') : undefined;
      if (d !== undefined && d.value === proto) return i + 1;
    }
    return sites.length;
  }

  function framesOf(sites, from, limit) {
    const frames = [];
    for (let i = from; i < sites.length && frames.length < limit; i++) {
      const frame = frameOf(sites, i);
      if (frame !== null) ArrayPush(frames, frame);
    }
    return frames;
  }

  // Per holder of a stack: `frames` until first read, then `value`.
  const states = new WeakMap();
  const CONSTRUCT = 0, CAPTURE = 1, RAW = 2;
  let mode = CONSTRUCT;
  let captureTarget;
  let captured;
  let raw;

  // QuickJS-ng's prepareStackTrace hook: called while it builds a backtrace,
  // for a new error, for Error.captureStackTrace, and again for an exception
  // unwinding through a frame (ignored: V8 captures at construction only).
  // A defined result also keeps QuickJS from rebuilding at every frame.
  function capture(error, sites) {
    if (mode === RAW) {
      raw = sites;
      return true;
    }
    if (mode === CONSTRUCT && (!ErrorIsError(error) || WeakMapGet(states, error) !== undefined)) return true;
    const limit = traceLimit();
    if (mode === CAPTURE) {
      if (limit < 0) captured = null;
      // constructorOpt not on the stack: QuickJS starts at the top, V8 shows nothing.
      else if (sites.length > 0 && siteFunction(sites[0]) === captureStackTrace && captureTarget !== captureStackTrace) captured = [];
      else captured = framesOf(sites, 0, limit);
      return true;
    }
    // No number limit: the accessor is there, its value undefined.
    WeakMapSet(states, error, limit < 0
      ? { __proto__: null, frames: [], formatted: true, value: undefined }
      : { __proto__: null, frames: framesOf(sites, constructedFrom(error, sites), limit), formatted: false, value: undefined });
    // V8 defines `stack` first: the constructor's own properties follow it.
    const keys = ownKeys(error);
    const descriptors = [];
    for (let i = 0; i < keys.length; i++) {
      ArrayPush(descriptors, getOwnPropertyDescriptor(error, keys[i]));
      deleteProperty(error, keys[i]);
    }
    defineProperty(error, 'stack', { __proto__: null, get: stackGetter, set: stackSetter, enumerable: false, configurable: true });
    for (let i = 0; i < keys.length; i++) defineProperty(error, keys[i], descriptors[i]);
    return true;
  }

  // The holder of the stack `object` reads: it or a prototype.
  function stateOf(object) {
    for (let holder = object; isObject(holder); holder = getPrototypeOf(holder)) {
      const state = WeakMapGet(states, holder);
      if (state !== undefined) return { holder, state };
    }
    return undefined;
  }

  // Accessors::ErrorStackGetter / ErrorStackSetter. Anonymous, as V8's.
  const [stackGetter, stackSetter] = [
    function () {
      const found = stateOf(this);
      return found === undefined ? undefined : formatted(found.holder, found.state);
    },
    function (value) {
      const found = stateOf(this);
      if (found === undefined) return;
      found.state.formatted = true;
      found.state.value = value;
    },
  ];

  let callback;
  let formatting = false;

  // ErrorUtils::FormatStackTrace: the embedder's callback, else
  // Error.prepareStackTrace, else the default format; inside either, every
  // stack formats by default.
  function formatted(holder, state) {
    if (state.formatted) return state.value;
    const sites = callSites(state.frames);
    let value;
    if (formatting) {
      value = defaultFormat(holder, sites);
    } else {
      formatting = true;
      try {
        if (callback !== undefined) {
          value = apply(callback, undefined, [global, holder, sites]);
        } else {
          const prepare = NativeError.prepareStackTrace;
          value = typeof prepare === 'function' ? apply(prepare, NativeError, [holder, sites]) : defaultFormat(holder, sites);
        }
      } finally {
        formatting = false;
      }
    }
    state.formatted = true;
    state.value = value;
    return value;
  }

  // ErrorUtils::ToString.
  function errorToString(error) {
    if (!isObject(error)) throw new TypeError('Method Error.prototype.toString called on incompatible receiver ' + noSideEffectsToString(error));
    const name = error.name === undefined ? 'Error' : `${error.name}`;
    const message = error.message === undefined ? '' : `${error.message}`;
    if (name.length === 0) return message;
    if (message.length === 0) return name;
    return `${name}: ${message}`;
  }

  function defaultFormat(error, sites) {
    let text;
    try {
      text = errorToString(error);
    } catch (thrown) {
      try { text = `<error: ${errorToString(thrown)}>`; } catch { text = '<error>'; }
    }
    for (let i = 0; i < sites.length; i++) {
      let line;
      try { line = serialize(data(sites[i])); } catch { line = '<error>'; }
      text += `\n    at ${line}`;
    }
    return text;
  }

  const identifier = /^[\p{ID_Start}$_][\p{ID_Continue}$\u200c\u200d]*$/u;
  const nonEmpty = (value) => typeof value === 'string' && value.length !== 0;

  // AppendFileLocation.
  function location(frame) {
    let text = '';
    if (typeof frame.fileName !== 'string' && frame.isEval) text += `${frame.evalOrigin}, `;
    text += nonEmpty(frame.fileName) ? frame.fileName : '<anonymous>';
    if (frame.line !== null && frame.line !== undefined) {
      text += `:${frame.line}`;
      if (frame.column !== null && frame.column !== undefined) text += `:${frame.column}`;
    }
    return text;
  }

  // StringEndsWithMethodName.
  const endsWithMethod = (subject, pattern) =>
    subject === pattern || StringEndsWith(subject, `.${pattern}`) || StringEndsWith(subject, ` ${pattern}`);

  // SerializeJSStackFrame, with AppendMethodCall.
  function serialize(frame) {
    const { functionName } = frame;
    let text = '';
    if (frame.isAsync) {
      text = 'async ';
      if (frame.promiseIndex !== null) {
        text += nonEmpty(functionName) ? `Promise.${functionName}` : '<anonymous>';
        return `${text} (index ${frame.promiseIndex})`;
      }
    }
    if (isMethodCall(frame)) {
      const type = typeName(frame);
      const method = methodName(frame);
      if (nonEmpty(functionName)) {
        text += nonEmpty(type) && RegExpTest(identifier, functionName) && functionName !== type ? `${type}.` : '';
        text += functionName;
        if (nonEmpty(method) && !endsWithMethod(functionName, method)) text += ` [as ${method}]`;
      } else {
        text += nonEmpty(type) ? `${type}.` : '';
        text += nonEmpty(method) ? method : '<anonymous>';
      }
    } else if (frame.isConstructor) {
      text += `new ${nonEmpty(functionName) ? functionName : '<anonymous>'}`;
    } else if (nonEmpty(functionName)) {
      text += functionName;
    } else {
      return text + location(frame);
    }
    return `${text} (${location(frame)})`;
  }

  const frameData = new WeakMap();
  const data = (site) => {
    const frame = isObject(site) ? WeakMapGet(frameData, site) : undefined;
    if (frame === undefined) throw new TypeError('CallSite method called on an incompatible receiver');
    return frame;
  };
  // V8's CallSite (src/builtins/builtins-callsite.cc).
  class CallSite {
    constructor() { throw new TypeError('Illegal constructor'); }
    getColumnNumber() { return data(this).column; }
    getEnclosingColumnNumber() { return data(this).isEval || data(this).fileName === null ? null : 1; }
    getEnclosingLineNumber() { return data(this).isEval || data(this).fileName === null ? null : 1; }
    getEvalOrigin() { return data(this).evalOrigin; }
    getFileName() { return data(this).fileName; }
    // V8 exposes the function and receiver of sloppy-mode frames only.
    getFunction() { const frame = data(this); return frame.strict ? undefined : frame.fn; }
    getFunctionName() { return data(this).functionName; }
    getLineNumber() { return data(this).line; }
    getMethodName() { return methodName(data(this)); }
    getPosition() { const frame = data(this); return frame.promiseIndex ?? 0; }
    getPromiseIndex() { return data(this).promiseIndex; }
    getScriptHash() { data(this); return ''; }
    getScriptNameOrSourceURL() { return data(this).fileName; }
    getThis() { const frame = data(this); return frame.strict ? undefined : frame.receiver; }
    getTypeName() { return typeName(data(this)); }
    isAsync() { return data(this).isAsync; }
    isConstructor() { return data(this).isConstructor; }
    isEval() { return data(this).isEval; }
    isNative() { data(this); return false; }
    isPromiseAll() { const frame = data(this); return frame.promiseIndex !== null && frame.functionName === 'all'; }
    isToplevel() { return isToplevel(data(this)); }
    toString() { return serialize(data(this)); }
  }
  const CallSitePrototype = CallSite.prototype;
  function callSites(frames) {
    const sites = [];
    for (let i = 0; i < frames.length; i++) {
      const site = { __proto__: CallSitePrototype };
      WeakMapSet(frameData, site, frames[i]);
      ArrayPush(sites, site);
    }
    return sites;
  }

  // Error.captureStackTrace(object[, constructorOpt]).
  function captureStackTrace(error, constructorOpt) {
    if (!isObject(error)) throw new TypeError('invalid_argument');
    const own = getOwnPropertyDescriptor(error, 'stack');
    if (own !== undefined && !own.configurable) throw new TypeError('Cannot redefine property: stack');
    if (own === undefined && !isExtensible(error)) throw new TypeError('Cannot define property stack, object is not extensible');
    mode = CAPTURE;
    captureTarget = typeof constructorOpt === 'function' ? constructorOpt : captureStackTrace;
    captured = null;
    try {
      // Called directly: a Reflect.apply frame would be the top frame.
      engineCapture(error, captureTarget);
    } finally {
      mode = CONSTRUCT;
      captureTarget = undefined;
    }
    const frames = captured;
    captured = null;
    WeakMapSet(states, error, frames === null
      ? { __proto__: null, frames: [], formatted: true, value: undefined }
      : { __proto__: null, frames, formatted: false, value: undefined });
    defineProperty(error, 'stack', { __proto__: null, get: stackGetter, set: stackSetter, enumerable: false, configurable: true });
  }

  // Object::NoSideEffectsToString.
  const dataProperty = (object, key) => {
    for (let o = object; isObject(o); o = getPrototypeOf(o)) {
      const d = getOwnPropertyDescriptor(o, key);
      if (d !== undefined) return 'value' in d ? d.value : undefined;
    }
    return undefined;
  };
  const objectToString = Object.prototype.toString;
  const errorProtoToString = NativeError.prototype.toString;
  function noSideEffectsToString(value) {
    switch (typeof value) {
      case 'string': return value;
      case 'number': case 'boolean': case 'undefined': return `${value}`;
      case 'bigint': return BigIntToString(value);
      case 'symbol': {
        const description = SymbolDescription(value);
        if (description === undefined) return 'Symbol()';
        return description.length > 128
          ? `Symbol(${StringSlice(description, 0, 56)}...<omitted>...${StringSlice(description, -56)})`
          : `Symbol(${description})`;
      }
      case 'function': {
        let text;
        try { text = FunctionToString(value); } catch { text = 'function () { [native code] }'; }
        return text.length > 128 ? `${StringSlice(text, 0, 111)}...<omitted>...${StringSlice(text, -2)}` : text;
      }
    }
    if (value === null) return 'null';
    const toString = dataProperty(value, 'toString');
    if (ErrorIsError(value) || toString === errorProtoToString) {
      const name = dataProperty(value, 'name');
      const message = dataProperty(value, 'message');
      const n = typeof name === 'string' ? name : '';
      const m = typeof message === 'string' ? message : '';
      if (n.length === 0) return m;
      if (m.length === 0) return n;
      return `${n}: ${m}`;
    }
    if (toString === objectToString) {
      const ctor = dataProperty(value, 'constructor');
      if (typeof ctor === 'function') {
        const name = dataProperty(ctor, 'name');
        if (typeof name === 'string' && name.length !== 0) return `#<${name}>`;
      }
    }
    const tag = dataProperty(value, SymbolToStringTag);
    return `[object ${typeof tag === 'string' ? tag : 'Object'}]`;
  }

  // Install: the hook in the engine, V8's shape on Error.
  apply(setEnginePrepare, NativeError, [capture]);
  // The engine captures what the Error.stackTraceLimit data property asks
  // for, at least this many.
  apply(setEngineLimit, NativeError, [0]);
  deleteProperty(NativeError, 'prepareStackTrace');
  defineProperty(NativeError, 'stackTraceLimit', { __proto__: null, value: 10, writable: true, enumerable: true, configurable: true });
  defineProperty(NativeError, 'captureStackTrace', { __proto__: null, value: captureStackTrace, writable: true, enumerable: false, configurable: true });
  deleteProperty(NativeError.prototype, 'stack');

  return {
    __proto__: null,
    setPrepareStackTraceCallback(fn) { callback = fn; },
    noSideEffectsToString,
    // QuickJS-ng's own call sites above `above` (util.getCallSites).
    rawCallSites(above) {
      mode = RAW;
      raw = undefined;
      try {
        // util.getCallSites asks for up to 200 frames, whatever the limit.
        apply(setEngineLimit, NativeError, [256]);
        engineCapture({}, above);
      } finally {
        apply(setEngineLimit, NativeError, [0]);
        mode = CONSTRUCT;
      }
      const sites = [];
      const all = raw ?? [];
      raw = undefined;
      for (let i = 0; i < all.length; i++) if (siteIsNative(all[i]) || siteFileName(all[i]) !== FILE) ArrayPush(sites, all[i]);
      return sites;
    },
    // The captured top frame of `error`, read or not: what V8's message for
    // an exception locates.
    topFrame(error) {
      const found = stateOf(error);
      const frame = found?.state.frames?.[0];
      if (frame === undefined) return undefined;
      let source;
      if (frame.fileName == null && typeof frame.fn === 'function') {
        try { source = FunctionToString(frame.fn); } catch {}
      }
      return { fileName: frame.fileName, line: frame.line, column: frame.column, source };
    },
  };
})
