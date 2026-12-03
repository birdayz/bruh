// src/node_util.cc. What V8 answers from the engine's own records — a
// promise's state, a proxy's target, a collection's entries, a value's class —
// comes from QuickJS-ng through `natives.util` (realm/util.rs) and never
// calls into the value. Stack frames come from QuickJS-ng's own call sites.
define('util', (env, loaders) => {
  const {
    ArrayBufferIsView, ArrayFrom, ArrayIsArray, ArrayPrototypePush, ArrayPrototypeSort, Error, MapPrototypeGet, MapPrototypeKeys, MapPrototypeSet, MathMin, MathTrunc, NumberMAX_SAFE_INTEGER,
    ObjectDefineProperty, ObjectGetOwnPropertyDescriptor, ObjectGetPrototypeOf, ObjectValues, RangeError,
    ReflectOwnKeys, RegExpPrototypeExec, SafeMap, SafeSet, SetPrototypeHas, StringPrototypeCodePointAt,
    StringPrototypeIncludes, StringPrototypeIndexOf, StringPrototypeReplaceAll, StringPrototypeSlice, StringPrototypeStartsWith, StringPrototypeToWellFormed, SymbolToStringTag, TypeError,
  } = env.primordials;
  const native = env.natives.util;
  const { classId, classes: C } = native;
  const constants = {
    // v8::Promise::PromiseState
    kPending: 0, kFulfilled: 1, kRejected: 2,
    // Environment::ExitInfoField
    kExiting: 0, kExitCode: 1, kHasExitCode: 2,
    // v8::PropertyFilter
    ALL_PROPERTIES: 0, ONLY_WRITABLE: 1, ONLY_ENUMERABLE: 2, ONLY_CONFIGURABLE: 4, SKIP_STRINGS: 8, SKIP_SYMBOLS: 16,
    // BaseObject::TransferMode
    kDisallowCloneAndTransfer: 0, kTransferable: 1, kCloneable: 2,
  };
  const { ONLY_WRITABLE, ONLY_ENUMERABLE, ONLY_CONFIGURABLE, SKIP_STRINGS, SKIP_SYMBOLS } = constants;

  // A failed CHECK aborts Node; here it throws, naming the check.
  const check = (ok, what) => { if (!ok) throw new Error(`CHECK failed: ${what}`); };
  const isObject = (value) => value !== null && (typeof value === 'object' || typeof value === 'function');
  const isUint32 = (value) => typeof value === 'number' && value >>> 0 === value && !(value === 0 && 1 / value < 0);

  // V8 keeps private symbols out of every key list. These are ordinary
  // symbols in QuickJS, so key lists filter them out by hand.
  const privateSymbols = new SafeSet(ObjectValues(env.privateSymbols));

  // An array index in V8's sense (an element, not a named property).
  const isIndex = (key) => {
    if (typeof key !== 'string' || key.length === 0 || key.length > 10) return false;
    if (key.length > 1 && key[0] === '0') return false;
    for (let i = 0; i < key.length; i++) {
      const c = key.charCodeAt(i);
      if (c < 48 || c > 57) return false;
    }
    return +key < 4294967295;
  };

  // A JSFunction: callable, and neither a bound function nor a proxy.
  const isFunction = (value) => {
    if (typeof value !== 'function') return false;
    const id = classId(value);
    return id !== C.BOUND_FUNCTION && id !== C.PROXY;
  };

  // SharedFunctionInfo::DebugName. QuickJS does not expose a function's own
  // name, so this reads its `name` data property, which is that name unless
  // redefined.
  const debugName = (fn) => {
    const d = ObjectGetOwnPropertyDescriptor(fn, 'name');
    return d !== undefined && typeof d.value === 'string' ? d.value : '';
  };

  // A property's value if it is an own data property, as V8's
  // JSReceiver::GetDataProperty reads it: no getter runs.
  const dataProperty = (object, key) => {
    let d;
    try { d = ObjectGetOwnPropertyDescriptor(object, key); } catch { return undefined; }
    return d === undefined ? undefined : d.value;
  };

  // JSReceiver::class_name.
  const classNames = {
    __proto__: null,
    [C.ARGUMENTS]: 'Arguments', [C.MAPPED_ARGUMENTS]: 'Arguments', [C.ARRAY]: 'Array',
    [C.ARRAY_BUFFER]: 'ArrayBuffer', [C.SHARED_ARRAY_BUFFER]: 'SharedArrayBuffer', [C.ARRAY_ITERATOR]: 'ArrayIterator',
    [C.DATE]: 'Date', [C.ERROR]: 'Error', [C.DOM_EXCEPTION]: 'Error', [C.GENERATOR]: 'Generator', [C.ASYNC_GENERATOR]: 'Generator',
    [C.MAP]: 'Map', [C.MAP_ITERATOR]: 'MapIterator', [C.REGEXP]: 'RegExp', [C.SET]: 'Set',
    [C.SET_ITERATOR]: 'SetIterator', [C.INT8_ARRAY]: 'Int8Array', [C.UINT8_ARRAY]: 'Uint8Array',
    [C.UINT8C_ARRAY]: 'Uint8ClampedArray', [C.INT16_ARRAY]: 'Int16Array', [C.UINT16_ARRAY]: 'Uint16Array',
    [C.INT32_ARRAY]: 'Int32Array', [C.UINT32_ARRAY]: 'Uint32Array', [C.FLOAT16_ARRAY]: 'Float16Array',
    [C.FLOAT32_ARRAY]: 'Float32Array', [C.FLOAT64_ARRAY]: 'Float64Array', [C.BIG_INT64_ARRAY]: 'BigInt64Array',
    [C.BIG_UINT64_ARRAY]: 'BigUint64Array', [C.BOOLEAN]: 'Boolean', [C.STRING]: 'String', [C.NUMBER]: 'Number',
    [C.BIG_INT]: 'BigInt', [C.SYMBOL]: 'Symbol', [C.WEAKMAP]: 'WeakMap', [C.WEAKSET]: 'WeakSet',
  };
  const className = (object) => (typeof object === 'function' ? 'Function' : classNames[classId(object)] ?? 'Object');
  const savedConstructorNames = new WeakMap();
  for (const holder of [Object, Reflect]) {
    const orig = holder.setPrototypeOf;
    if (typeof orig === 'function') {
      ObjectDefineProperty(holder, 'setPrototypeOf', {
        value(target, proto) {
          if (proto === null && isObject(target) && !savedConstructorNames.has(target)) {
            const name = binding.getConstructorName(target);
            if (name !== 'Object') savedConstructorNames.set(target, name);
          }
          return orig(target, proto);
        },
        writable: true,
        enumerable: false,
        configurable: true,
      });
    }
  }

  // The JavaScript frames on the stack above `above`, as V8's
  // StackTrace::CurrentStackTrace lists them: native frames are not part of
  // it. QuickJS-ng's own call sites (realm/stack.js), at most 64 frames.
  let lastScriptId = 0;
  const scriptIds = new SafeMap();
  function frames(limit, above) {
    const out = [];
    const sites = env.natives.stack.rawCallSites(above);
    for (let i = 0; i < sites.length && out.length < limit; i++) {
      const site = sites[i];
      if (site.isNative()) continue;
      const scriptName = site.getFileName();
      if (typeof scriptName !== 'string') continue;
      let functionName = site.getFunctionName();
      // QuickJS names top-level script code `<eval>`; V8 leaves it unnamed.
      if (typeof functionName !== 'string' || functionName === '<eval>') functionName = '';
      // V8 numbers scripts; QuickJS has none, so each script name gets one.
      let scriptId = MapPrototypeGet(scriptIds, scriptName);
      if (scriptId === undefined) MapPrototypeSet(scriptIds, scriptName, scriptId = `${++lastScriptId}`);
      ArrayPrototypePush(out, {
        functionName, scriptId, scriptName, lineNumber: site.getLineNumber(), columnNumber: site.getColumnNumber(),
      });
    }
    return out;
  }

  // Dotenv::ParseContent (src/node_dotenv.cc), on the UTF-8 content as
  // code points; its std::map orders keys by UTF-8 bytes, that is by code
  // point.
  const spaces = ' \t\n';
  function trimSpaces(s) {
    let start = 0;
    let end = s.length;
    while (start < end && StringPrototypeIncludes(spaces, s[start])) start++;
    while (end > start && StringPrototypeIncludes(spaces, s[end - 1])) end--;
    return StringPrototypeSlice(s, start, end);
  }
  function parseContent(input) {
    const store = new SafeMap();
    let content = trimSpaces(StringPrototypeReplaceAll(input, '\r', ''));
    const set = (key, value) => MapPrototypeSet(store, key, value);
    while (content.length > 0) {
      if (content[0] === '\n' || content[0] === '#') {
        const newline = StringPrototypeIndexOf(content, '\n');
        content = newline !== -1 ? StringPrototypeSlice(content, newline + 1) : '';
        continue;
      }
      const equal = StringPrototypeIndexOf(content, '=');
      const newline = StringPrototypeIndexOf(content, '\n');
      const at = equal === -1 ? newline : newline === -1 ? equal : MathMin(equal, newline);
      if (at === -1 || content[at] === '\n') {
        if (at !== -1) {
          content = trimSpaces(StringPrototypeSlice(content, at + 1));
          continue;
        }
        break;
      }
      let key = trimSpaces(StringPrototypeSlice(content, 0, at));
      content = StringPrototypeSlice(content, at + 1);
      if (content.length === 0 || content[0] === '\n') {
        set(key, '');
        continue;
      }
      content = trimSpaces(content);
      if (key.length === 0) continue;
      if (StringPrototypeStartsWith(key, 'export ')) key = trimSpaces(StringPrototypeSlice(key, 7));
      if (content.length === 0) {
        set(key, '');
        break;
      }
      if (content[0] === '"') {
        const closing = StringPrototypeIndexOf(content, '"', 1);
        if (closing !== -1) {
          set(key, StringPrototypeReplaceAll(StringPrototypeSlice(content, 1, closing), '\\n', '\n'));
          const next = StringPrototypeIndexOf(content, '\n', closing + 1);
          content = next !== -1 ? StringPrototypeSlice(content, next + 1) : '';
          continue;
        }
      }
      if (content[0] === '\'' || content[0] === '"' || content[0] === '`') {
        const closing = StringPrototypeIndexOf(content, content[0], 1);
        if (closing === -1) {
          const next = StringPrototypeIndexOf(content, '\n');
          if (next !== -1) {
            set(key, StringPrototypeSlice(content, 0, next));
            content = StringPrototypeSlice(content, next + 1);
          } else {
            set(key, content);
            break;
          }
        } else {
          set(key, StringPrototypeSlice(content, 1, closing));
          const next = StringPrototypeIndexOf(content, '\n', closing + 1);
          content = next !== -1 ? StringPrototypeSlice(content, next + 1) : '';
          continue;
        }
      } else {
        const next = StringPrototypeIndexOf(content, '\n');
        let value = next !== -1 ? StringPrototypeSlice(content, 0, next) : content;
        const hash = StringPrototypeIndexOf(value, '#');
        if (hash !== -1) value = StringPrototypeSlice(value, 0, hash);
        set(key, trimSpaces(value));
        content = next !== -1 ? StringPrototypeSlice(content, next + 1) : '';
      }
      content = trimSpaces(content);
    }
    return store;
  }
  // Well-formed strings compare by code point as UTF-8 compares by byte.
  const byCodePoint = (a, b) => {
    let i = 0;
    let j = 0;
    while (i < a.length && j < b.length) {
      const x = StringPrototypeCodePointAt(a, i);
      const y = StringPrototypeCodePointAt(b, j);
      if (x !== y) return x - y;
      i += x > 0xffff ? 2 : 1;
      j += y > 0xffff ? 2 : 1;
    }
    return (a.length - i) - (b.length - j);
  };

  const binding = {
    privateSymbols: env.privateSymbols,
    constants,
    // Environment::should_abort_on_uncaught_toggle, an AliasedUint32Array.
    shouldAbortOnUncaughtToggle: new Uint32Array(1),

    isInsideNodeModules(framesLimit) {
      const limit = typeof framesLimit === 'number' && (framesLimit | 0) === framesLimit ? framesLimit : 10;
      for (const { scriptName } of frames(limit, binding.isInsideNodeModules)) {
        if (scriptName.length === 0 || StringPrototypeStartsWith(scriptName, 'node:')) continue;
        return RegExpPrototypeExec(/[/\\]node_modules[/\\]/, scriptName) !== null;
      }
      return false;
    },

    // Object::SetLazyDataProperty: a data property whose value is computed
    // on first access. JavaScript can only express it as an accessor that
    // replaces itself with the data property once read or written.
    defineLazyProperties(target, id, keys, enumerable) {
      check(arguments.length >= 3, 'args.Length() >= 3');
      check(isObject(target), 'args[0]->IsObject()');
      check(typeof id === 'string', 'args[1]->IsString()');
      check(ArrayIsArray(keys), 'args[2]->IsArray()');
      check(arguments.length === 3 || typeof enumerable === 'boolean', 'args[3]->IsBoolean()');
      const enumerate = arguments.length === 3 || enumerable === true;
      for (let i = 0; i < keys.length; i++) {
        const key = keys[i];
        check(typeof key === 'string', 'key->IsString()');
        const settle = (holder, value) => ObjectDefineProperty(holder, key, {
          __proto__: null, value, writable: true, enumerable: enumerate, configurable: true,
        });
        ObjectDefineProperty(target, key, {
          __proto__: null,
          enumerable: enumerate,
          configurable: true,
          get() {
            if (!isObject(this)) throw new TypeError('Invalid invocation');
            const value = loaders.require(id)[key];
            settle(this, value);
            return value;
          },
          set(value) { settle(this, value); },
        });
      }
    },

    getPromiseDetails(promise) {
      return native.promiseDetails(promise);
    },

    getProxyDetails(proxy, showProxy) {
      const details = native.proxyDetails(proxy);
      if (details === undefined) return undefined;
      return arguments.length === 1 || showProxy === true ? details : details[0];
    },

    getCallerLocation() {
      // Frame 0 is the function calling this one; frame 1 its caller.
      const trace = frames(2, binding.getCallerLocation);
      if (trace.length !== 2) return undefined;
      const { lineNumber, columnNumber, scriptName } = trace[1];
      return [lineNumber, columnNumber, scriptName];
    },

    previewEntries(object, isIterator) {
      if (!isObject(object)) return undefined;
      const preview = native.previewEntries(object);
      if (preview === undefined) return undefined;
      return arguments.length === 1 ? preview[0] : preview;
    },

    // Object::GetPropertyNames(kOwnOnly, filter, kSkipIndices).
    getOwnNonIndexProperties(object, filter) {
      check(isObject(object), 'args[0]->IsObject()');
      check(isUint32(filter), 'args[1]->IsUint32()');
      const keys = native.ownNonIndexKeys(object) ?? ReflectOwnKeys(object);
      const out = [];
      for (let i = 0; i < keys.length; i++) {
        const key = keys[i];
        if (typeof key === 'symbol') {
          if (filter & SKIP_SYMBOLS || SetPrototypeHas(privateSymbols, key)) continue;
        } else if (filter & SKIP_STRINGS || isIndex(key)) {
          continue;
        }
        if (filter & (ONLY_WRITABLE | ONLY_ENUMERABLE | ONLY_CONFIGURABLE)) {
          const d = ObjectGetOwnPropertyDescriptor(object, key);
          if (d === undefined) continue;
          if (filter & ONLY_WRITABLE && d.writable === false) continue;
          if (filter & ONLY_ENUMERABLE && !d.enumerable) continue;
          if (filter & ONLY_CONFIGURABLE && !d.configurable) continue;
        }
        ArrayPrototypePush(out, key);
      }
      return out;
    },

    // JSReceiver::GetConstructorName. V8 first asks the map for the
    // function that constructed the object, which QuickJS does not record;
    // the prototype chain answers the same for every object whose chain
    // still holds its constructor.
    getConstructorName(object) {
      check(isObject(object), 'args[0]->IsObject()');
      for (let current = object; current !== null; current = ObjectGetPrototypeOf(current)) {
        // V8's GetDataProperty sees nothing through a proxy, and a proxy
        // ends the prototype walk.
        if (classId(current) === C.PROXY) break;
        const tag = dataProperty(current, SymbolToStringTag);
        if (typeof tag === 'string') return tag;
        if (current !== object) {
          const constructor = dataProperty(current, 'constructor');
          if (isFunction(constructor)) {
            const name = debugName(constructor);
            if (name.length !== 0 && name !== 'Object') return name;
          }
        }
      }
      return savedConstructorNames.get(object) ?? className(object);
    },

    // There are no v8::External values in QuickJS (see isExternal).
    getExternalValue(value) {
      check(false, 'args[0]->IsExternal()');
    },

    getCallSites(frameCount) {
      check(arguments.length === 1, 'args.Length() == 1');
      check(isUint32(frameCount) && frameCount >= 1 && frameCount <= 200, 'frames >= 1 && frames <= 200');
      // +1 for the node:util frame, which is dropped.
      const trace = frames(frameCount + 1, binding.getCallSites);
      const out = [];
      for (let i = 1; i < trace.length; i++) {
        const { functionName, scriptId, scriptName, lineNumber, columnNumber } = trace[i];
        ArrayPrototypePush(out, {
          __proto__: null, functionName, scriptId, scriptName, lineNumber, columnNumber, column: columnNumber,
        });
      }
      return out;
    },

    sleep(msec) {
      check(isUint32(msec), 'args[0]->IsUint32()');
      // uv_sleep blocks the thread. Here it blocks in 1 ms slices so the
      // loop's backward jumps keep polling the script's wall-time interrupt
      // (QuickJS polls every 10000 of them: at most ~10 s late).
      const { now } = env.natives;
      const end = now() + msec;
      while (now() < end) native.sleep(1);
    },

    parseEnv(content) {
      check(arguments.length === 1, 'args.Length() == 1');
      check(typeof content === 'string', 'args[0]->IsString()');
      const store = parseContent(StringPrototypeToWellFormed(content));
      const keys = ArrayPrototypeSort(ArrayFrom(MapPrototypeKeys(store)), byCodePoint);
      const result = { __proto__: null };
      for (let i = 0; i < keys.length; i++) result[keys[i]] = MapPrototypeGet(store, keys[i]);
      return result;
    },

    // ArrayBufferView::HasBuffer: QuickJS allocates every view's buffer
    // when it makes the view.
    arrayBufferViewHasBuffer(view) {
      check(ArrayBufferIsView(view), 'args[0]->IsArrayBufferView()');
      return true;
    },

    constructSharedArrayBuffer(length) {
      // Value::IntegerValue: ToNumber, then truncation, NaN as 0.
      const n = MathTrunc(+length) || 0;
      if (n < 0 || n > NumberMAX_SAFE_INTEGER) throw new RangeError('Invalid array buffer length');
      try {
        return new native.SharedArrayBuffer(n);
      } catch {
        throw new RangeError('Array buffer allocation failed');
      }
    },

    markPromiseAsHandled(promise) {
      check(classId(promise) === C.PROMISE, 'args[0]->IsPromise()');
      native.markPromiseAsHandled(promise);
    },

    // uv_guess_handle(fd) as an index into internal/util's handle types. A
    // script's stdio is its logs, never the host's descriptors, so every
    // descriptor reads as a pipe without asking the host.
    guessHandleType(fd) {
      check(+fd >= 0, 'fd >= 0');
      return 4;
    },

    getSharedArrayBufferGrowable: ObjectGetOwnPropertyDescriptor(native.SharedArrayBuffer.prototype, 'growable').get,
  };
  return binding;
});
