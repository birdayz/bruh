// src/node_messaging.cc in one thread: MessageChannel, MessagePort,
// BroadcastChannel ports and structuredClone, with V8's ValueSerializer
// semantics (deps/v8/src/objects/value-serializer.cc) for what a message
// may hold. A message is serialized when posted, into records independent
// of the values it came from, and deserialized into fresh values when
// received, as Node's Message does. A port is a handle on the loop
// (bindings/loop.js): referenced while it listens, its deliveries run in
// the poll phase and its 'close' in the close phase. DOMException and
// emitMessage are the per-context exports Node's C++ reads.
define('messaging', (env) => {
  const {
    ArrayBufferPrototypeGetByteLength, ArrayBufferPrototypeGetDetached, ArrayBufferPrototypeGetMaxByteLength,
    ArrayBufferPrototypeGetResizable, ArrayBufferPrototypeSlice, ArrayBufferPrototypeTransfer, ArrayIsArray,
    ArrayPrototypeFindIndex, ArrayPrototypeForEach, ArrayPrototypeIncludes, ArrayPrototypeIndexOf, ArrayPrototypeMap,
    ArrayPrototypePush, ArrayPrototypeShift, ArrayPrototypeSome, DataViewPrototypeGetBuffer,
    DataViewPrototypeGetByteLength, DataViewPrototypeGetByteOffset, MapPrototypeSet, SetPrototypeAdd,
    TypedArrayPrototypeGetBuffer, TypedArrayPrototypeGetByteOffset, TypedArrayPrototypeGetLength,
    BigIntPrototypeValueOf, BooleanPrototypeValueOf, DatePrototypeGetTime, Error, FunctionPrototypeCall,
    FunctionPrototypeToString, MapPrototypeForEach, NumberPrototypeValueOf, ObjectCreate,
    ObjectDefineProperty, ObjectGetOwnPropertyDescriptor, ObjectGetPrototypeOf, ObjectKeys,
    ObjectPrototypeHasOwnProperty, RegExpPrototypeGetFlags, RegExpPrototypeGetSource, SafeMap, SafeSet,
    SafeWeakMap, SetPrototypeForEach, StringPrototypeValueOf, SymbolIterator, SymbolPrototypeToString,
    TypeError,
  } = env.primordials;
  const { perContextExports, perIsolateSymbols, privateSymbols, loop } = env;
  const {
    oninit, handle_onclose, no_message_symbol, messaging_clone_symbol, messaging_transfer_symbol,
    messaging_deserialize_symbol, messaging_transfer_list_symbol,
  } = perIsolateSymbols;
  const { transfer_mode_private_symbol, untransferable_object_private_symbol } = privateSymbols;
  const { classId, classes: C } = env.natives.util;
  const DOMException = perContextExports.DOMException;
  const emitMessage = perContextExports.emitMessage;
  const kTransferable = 1, kCloneable = 2;

  const dataCloneError = (message) => new DOMException(message, 'DataCloneError');
  const codeError = (Ctor, code, message) => {
    const error = new Ctor(message);
    error.code = code;
    return error;
  };
  const check = (ok, what) => {
    if (!ok) throw new Error(`Assertion failed: ${what}`);
  };
  const isObject = (value) => value !== null && (typeof value === 'object' || typeof value === 'function');

  // QuickJS class ids by kind.
  const typedArrays = new SafeMap([
    [C.UINT8C_ARRAY, Uint8ClampedArray], [C.INT8_ARRAY, Int8Array], [C.UINT8_ARRAY, Uint8Array],
    [C.INT16_ARRAY, Int16Array], [C.UINT16_ARRAY, Uint16Array], [C.INT32_ARRAY, Int32Array],
    [C.UINT32_ARRAY, Uint32Array], [C.BIG_INT64_ARRAY, BigInt64Array], [C.BIG_UINT64_ARRAY, BigUint64Array],
    [C.FLOAT32_ARRAY, Float32Array], [C.FLOAT64_ARRAY, Float64Array],
  ]);
  if (typeof Float16Array === 'function') typedArrays.set(C.FLOAT16_ARRAY, Float16Array);
  const errorPrototypes = new SafeMap([
    ['EvalError', EvalError.prototype], ['RangeError', RangeError.prototype], ['ReferenceError', ReferenceError.prototype],
    ['SyntaxError', SyntaxError.prototype], ['TypeError', TypeError.prototype], ['URIError', URIError.prototype],
  ]);
  const viewBuffer = TypedArrayPrototypeGetBuffer;
  const viewOffset = TypedArrayPrototypeGetByteOffset;
  const viewLength = TypedArrayPrototypeGetLength;
  const dataViewBuffer = DataViewPrototypeGetBuffer;
  const dataViewOffset = DataViewPrototypeGetByteOffset;
  const dataViewLength = DataViewPrototypeGetByteLength;
  const isDetached = ArrayBufferPrototypeGetDetached;
  const isResizable = ArrayBufferPrototypeGetResizable;
  const maxByteLength = ArrayBufferPrototypeGetMaxByteLength;

  // JSReceiver::GetConstructorName, for "#<Name> could not be cloned.".
  const constructorName = (value) => {
    if (classId(value) === C.PROXY) return 'Object';
    for (let o = value; o !== null; o = ObjectGetPrototypeOf(o)) {
      const d = ObjectGetOwnPropertyDescriptor(o, 'constructor');
      if (d && typeof d.value === 'function' && typeof d.value.name === 'string' && d.value.name) return d.value.name;
    }
    return 'Object';
  };
  const notCloneable = (value) => {
    let shown;
    if (typeof value === 'symbol') shown = SymbolPrototypeToString(value);
    else if (typeof value === 'function') shown = FunctionPrototypeToString(value);
    else shown = `#<${constructorName(value)}>`;
    return dataCloneError(`${shown} could not be cloned.`);
  };

  // ---- ports ----------------------------------------------------------
  // MessagePortData: the queue and the sibling group, which move with the
  // port when it is transferred. A group is entangled ports, or a named
  // BroadcastChannel group.
  const groups = new SafeMap();
  class SiblingGroup {
    constructor(name = '') { this.name = name; this.ports = new SafeSet(); }
    entangle(...datas) {
      for (const data of datas) { this.ports.add(data); data.group = this; }
    }
    disentangle(data) {
      this.ports.delete(data);
      data.group = null;
      data.add(CLOSE);
      if (this.ports.size === 1 && this.name === '') for (const other of this.ports) other.add(CLOSE);
      if (this.name !== '' && this.ports.size === 0) groups.delete(this.name);
    }
    dispatch(source, message) {
      if (this.ports.size > 2 && message.hosts.length > 0) {
        return 'Transferables cannot be used with multiple destinations.';
      }
      for (const data of this.ports) {
        if (data === source) continue;
        for (let i = 0; i < message.hosts.length; i++) {
          if (message.hosts[i].port === data) return 'The target port was posted to itself, and the communication channel was lost';
        }
        data.add(message);
      }
      return '';
    }
  }
  const CLOSE = { close: true };
  class PortData {
    constructor() { this.queue = []; this.group = null; this.owner = null; }
    add(message) {
      ArrayPrototypePush(this.queue, message);
      if (this.owner) this.owner.triggerAsync();
    }
    disentangle() { if (this.group) this.group.disentangle(this); }
  }

  // The native half of a MessagePort object.
  const ports = new SafeWeakMap();
  class Port {
    constructor(object) {
      this.object = object;
      this.data = new PortData();
      this.data.owner = this;
      this.receiving = false;
      this.closing = false;
      this.scheduled = false;
      this.handle = loop.open('MessagePort', object);
    }
    triggerAsync() {
      if (this.closing || this.scheduled) return;
      this.scheduled = true;
      loop.send(() => { this.scheduled = false; this.onMessage(false); });
    }
    detached() { return this.data === null || this.closing; }
    close(callback) {
      if (this.closing) return;
      this.closing = true;
      if (typeof callback === 'function') this.object[handle_onclose] = callback;
      loop.close(this.handle, () => {
        ports.delete(this.object);
        if (this.data) this.detach().disentangle();
        if (handle_onclose in this.object) FunctionPrototypeCall(this.object[handle_onclose], this.object);
      });
    }
    detach() {
      const data = this.data;
      data.owner = null;
      this.data = null;
      return data;
    }
    // MessagePort::ReceiveMessage: the payload, or no_message_symbol.
    receive(force, portList) {
      const queue = this.data.queue;
      if (queue.length === 0 || (!(this.receiving || force) && !queue[0].close)) return no_message_symbol;
      const message = ArrayPrototypeShift(queue);
      if (message.close) {
        this.close();
        return no_message_symbol;
      }
      return deserialize(message, portList);
    }
    // MessagePort::OnMessage.
    onMessage(force) {
      if (this.detached()) return;
      let limit = force ? Infinity : Math.max(this.data.queue.length, 1000);
      while (this.data) {
        if (limit-- === 0) { this.triggerAsync(); return; }
        const portList = [];
        let payload;
        try {
          payload = this.receive(force, portList);
        } catch (error) {
          FunctionPrototypeCall(emitMessage, this.object, error, undefined, 'messageerror');
          if (this.data) this.triggerAsync();
          return;
        }
        if (payload === no_message_symbol) break;
        FunctionPrototypeCall(emitMessage, this.object, payload, portList, 'message');
      }
    }
  }

  // MessagePort::New: an instance without running the constructor, which
  // throws for script callers.
  const newPort = (data, group) => {
    const object = ObjectCreate(MessagePort.prototype);
    const port = new Port(object);
    ports.set(object, port);
    const init = object[oninit];
    if (typeof init === 'function') FunctionPrototypeCall(init, object);
    if (data) {
      port.data.owner = null;
      port.data = data;
      data.owner = port;
      port.triggerAsync();
    } else if (group) {
      group.entangle(port.data);
    }
    return object;
  };
  const unwrap = (object) => (isObject(object) ? ports.get(object) : undefined);
  const isPort = (object) => isObject(object) && ports.has(object);

  function MessagePort() {
    throw codeError(TypeError, 'ERR_CONSTRUCT_CALL_INVALID', 'Constructor cannot be called');
  }
  const methods = {
    postMessage(message, transfer) {
      if (arguments.length === 0) {
        throw codeError(TypeError, 'ERR_MISSING_ARGS', 'Not enough arguments to MessagePort.postMessage');
      }
      const list = transferList(transfer);
      const port = unwrap(this);
      if (port === undefined || port.closing) {
        serialize(message, list, this);
        return;
      }
      const serialized = serialize(message, list, this);
      if (port.data === null) return true;
      if (!port.data.group) throw new Error('MessagePortData is not entangled.');
      const error = port.data.group.dispatch(port.data, serialized);
      if (error) env.emitWarningSync ? env.emitWarningSync(error) : undefined;
      return true;
    },
    start() {
      const port = unwrap(this);
      if (port === undefined || !port.data) return;
      port.receiving = true;
      if (port.data.queue.length) port.triggerAsync();
    },
    close(callback) {
      const port = unwrap(this);
      if (port !== undefined) port.close(callback);
    },
    ref() {
      const port = unwrap(this);
      if (port !== undefined && !port.closing) loop.ref(port.handle, true);
    },
    unref() {
      const port = unwrap(this);
      if (port !== undefined && !port.closing) loop.ref(port.handle, false);
    },
    hasRef() {
      const port = unwrap(this);
      if (port === undefined) return undefined;
      return !port.closing && port.handle.refed;
    },
  };
  for (const name of ObjectKeys(methods)) {
    ObjectDefineProperty(MessagePort.prototype, name, {
      __proto__: null, value: methods[name], writable: true, enumerable: true, configurable: true,
    });
  }

  function MessageChannel() {
    if (new.target === undefined) {
      throw codeError(TypeError, 'ERR_CONSTRUCT_CALL_REQUIRED', 'Cannot call constructor without `new`');
    }
    const port1 = newPort();
    const port2 = newPort();
    new SiblingGroup().entangle(unwrap(port1).data, unwrap(port2).data);
    this.port1 = port1;
    this.port2 = port2;
  }

  // GetTransferList / ReadIterable.
  const readIterable = (value) => {
    if (!isObject(value)) return undefined;
    if (ArrayIsArray(value)) {
      const out = [];
      for (let i = 0; i < value.length; i++) ArrayPrototypePush(out, value[i]);
      return out;
    }
    const iteratorMethod = value[SymbolIterator];
    if (typeof iteratorMethod !== 'function') return undefined;
    const iterator = FunctionPrototypeCall(iteratorMethod, value);
    if (!isObject(iterator)) return [];
    const next = iterator.next;
    if (typeof next !== 'function') return [];
    const out = [];
    for (;;) {
      const result = FunctionPrototypeCall(next, iterator);
      if (!isObject(result)) break;
      if (result.done) break;
      ArrayPrototypePush(out, result.value);
    }
    return out;
  };
  const transferList = (value) => {
    if (value === undefined || value === null) return [];
    if (!isObject(value)) {
      throw codeError(TypeError, 'ERR_INVALID_ARG_TYPE', 'Optional transferList argument must be an iterable');
    }
    let list = readIterable(value);
    if (list === undefined) {
      const option = value.transfer;
      if (option === undefined) return [];
      list = readIterable(option);
      if (list === undefined) {
        throw codeError(TypeError, 'ERR_INVALID_ARG_TYPE', 'Optional options.transfer argument must be an iterable');
      }
    }
    return list;
  };

  // ---- serialization --------------------------------------------------
  const isTransferableJS = (object) => transfer_mode_private_symbol in object;

  // Message::Serialize. `source` is the posting port, if any.
  function serialize(value, transfer, source) {
    const buffers = [];
    const hosts = [];
    for (let t = 0; t < transfer.length; t++) {
      const entry = transfer[t];
      if (!isObject(entry)) throw dataCloneError('Found invalid value in transferList.');
      if (untransferable_object_private_symbol in entry) throw dataCloneError('Cannot transfer object of unsupported type.');
      if (classId(entry) === C.ARRAY_BUFFER) {
        if (isDetached(entry)) throw dataCloneError('Cannot transfer object of unsupported type.');
        if (ArrayPrototypeIncludes(buffers, entry)) throw dataCloneError('Transfer list contains duplicate ArrayBuffer');
        ArrayPrototypePush(buffers, entry);
        continue;
      }
      if (source !== undefined && entry === source) throw dataCloneError('Transfer list contains source port');
      const port = isPort(entry) ? unwrap(entry) : undefined;
      if (port === undefined && !isTransferableJS(entry)) throw dataCloneError('Found invalid value in transferList.');
      if (port !== undefined && port.detached()) throw dataCloneError('MessagePort in transfer list is already detached');
      if (ArrayPrototypeSome(hosts, (host) => host.object === entry)) {
        throw dataCloneError(`Transfer list contains duplicate ${constructorName(entry)}`);
      }
      if (port === undefined && (entry[transfer_mode_private_symbol] & kTransferable) === 0) {
        throw dataCloneError('Found invalid value in transferList.');
      }
      ArrayPrototypePush(hosts, { object: entry, port });
    }
    // AddNestedHostObjects.
    for (let i = 0; i < hosts.length; i++) {
      const object = hosts[i].object;
      if (hosts[i].port !== undefined) continue;
      const method = object[messaging_transfer_list_symbol];
      if (typeof method !== 'function') continue;
      const nested = FunctionPrototypeCall(method, object);
      if (!ArrayIsArray(nested)) continue;
      for (let j = 0; j < nested.length; j++) {
        const item = nested[j];
        if (!isObject(item)) continue;
        const port = isPort(item) ? unwrap(item) : undefined;
        if (port === undefined && !isTransferableJS(item)) continue;
        if (ArrayPrototypeSome(hosts, (host) => host.object === item)) throw dataCloneError('The transfer list is invalid.');
        ArrayPrototypePush(hosts, { object: item, port });
      }
    }
    const transferred = hosts.length;
    const ids = new SafeMap();
    let nextId = 0;

    const write = (v) => {
      switch (typeof v) {
        case 'undefined': case 'boolean': case 'number': case 'string': case 'bigint': return v;
        case 'symbol': case 'function': throw notCloneable(v);
        default: break;
      }
      if (v === null) return null;
      const seen = ids.get(v);
      if (seen !== undefined) return { k: 'ref', id: seen };
      const id = nextId++;
      ids.set(v, id);
      const kind = v === env.process?.env ? C.OBJECT : classId(v);
      if (typedArrays.has(kind)) {
        const buffer = viewBuffer(v);
        return { k: 'view', id, type: kind, buffer: write(buffer), offset: viewOffset(v), length: viewLength(v) };
      }
      switch (kind) {
        case C.ARRAY: {
          const record = { k: 'array', id, length: v.length, keys: [], values: [] };
          for (const key of ObjectKeys(v)) {
            if (!ObjectPrototypeHasOwnProperty(v, key)) continue;
            ArrayPrototypePush(record.keys, key);
            ArrayPrototypePush(record.values, write(v[key]));
          }
          return record;
        }
        case C.OBJECT: case C.ARGUMENTS: case C.MAPPED_ARGUMENTS: {
          const port = isPort(v) ? unwrap(v) : undefined;
          if (port !== undefined || isTransferableJS(v)) return writeHost(v, port, id);
          const record = { k: 'object', id, keys: [], values: [] };
          for (const key of ObjectKeys(v)) {
            if (!ObjectPrototypeHasOwnProperty(v, key)) continue;
            ArrayPrototypePush(record.keys, key);
            ArrayPrototypePush(record.values, write(v[key]));
          }
          return record;
        }
        case C.DATE: return { k: 'date', id, time: DatePrototypeGetTime(v) };
        case C.REGEXP: return { k: 'regexp', id, source: RegExpPrototypeGetSource(v), flags: RegExpPrototypeGetFlags(v) };
        case C.BOOLEAN: return { k: 'boolean', id, value: BooleanPrototypeValueOf(v) };
        case C.NUMBER: return { k: 'number', id, value: NumberPrototypeValueOf(v) };
        case C.STRING: return { k: 'string', id, value: StringPrototypeValueOf(v) };
        case C.BIG_INT: return { k: 'bigint', id, value: BigIntPrototypeValueOf(v) };
        case C.MAP: {
          const entries = [];
          MapPrototypeForEach(v, (value, key) => { ArrayPrototypePush(entries, key, value); });
          return { k: 'map', id, entries: ArrayPrototypeMap(entries, (entry) => write(entry)) };
        }
        case C.SET: {
          const entries = [];
          SetPrototypeForEach(v, (value) => { ArrayPrototypePush(entries, value); });
          return { k: 'set', id, entries: ArrayPrototypeMap(entries, (entry) => write(entry)) };
        }
        case C.ARRAY_BUFFER: {
          const index = ArrayPrototypeIndexOf(buffers, v);
          if (index !== -1) return { k: 'transferred', id, index };
          if (isDetached(v)) throw dataCloneError('An ArrayBuffer is detached and could not be cloned.');
          const record = { k: 'buffer', id, bytes: ArrayBufferPrototypeSlice(v, 0) };
          if (isResizable(v)) record.max = maxByteLength(v);
          return record;
        }
        case C.SHARED_ARRAY_BUFFER: return { k: 'shared', id, buffer: v };
        case C.DATAVIEW: {
          const buffer = dataViewBuffer(v);
          return { k: 'dataview', id, buffer: write(buffer), offset: dataViewOffset(v), length: dataViewLength(v) };
        }
        case C.ERROR: {
          const message = ObjectGetOwnPropertyDescriptor(v, 'message');
          const cause = ObjectGetOwnPropertyDescriptor(v, 'cause');
          const record = { k: 'error', id, proto: errorPrototypes.get(`${v.name}`) ?? Error.prototype };
          if (message && ObjectPrototypeHasOwnProperty(message, 'value')) record.message = `${message.value}`;
          const stack = v.stack;
          if (typeof stack === 'string') record.stack = stack;
          if (cause && ObjectPrototypeHasOwnProperty(cause, 'value')) record.cause = write(cause.value);
          return record;
        }
        default:
          throw notCloneable(v);
      }
    };
    // SerializerDelegate::WriteHostObject.
    const writeHost = (object, port, id) => {
      const mode = port !== undefined ? (port.detached() ? 0 : kTransferable) : object[transfer_mode_private_symbol];
      if (!mode) throw dataCloneError('Cannot clone object of unsupported type.');
      if (mode & kTransferable) {
        const index = ArrayPrototypeFindIndex(hosts, (host) => host.object === object);
        if (index === -1) throw dataCloneError('Object that needs transfer was found in message but not listed in transferList');
        return { k: 'host', id, index };
      }
      ArrayPrototypePush(hosts, { object, port: undefined });
      return { k: 'host', id, index: hosts.length - 1 };
    };

    const root = write(value);
    const moved = ArrayPrototypeMap(buffers, (buffer) => ArrayBufferPrototypeTransfer(buffer));
    // SerializerDelegate::Finish: transfer or clone each host object, and
    // write a JS transferable's data after the value.
    const records = [];
    for (let i = 0; i < hosts.length; i++) {
      const host = hosts[i];
      if (host.port !== undefined) {
        host.port.close();
        ArrayPrototypePush(records, { port: host.port.detach() });
        continue;
      }
      const method = host.object[i < transferred ? messaging_transfer_symbol : messaging_clone_symbol];
      if (typeof method !== 'function') throw dataCloneError('Cannot clone object of unsupported type.');
      const result = FunctionPrototypeCall(method, host.object);
      if (!isObject(result)) throw dataCloneError('Cannot clone object of unsupported type.');
      const { data, deserializeInfo } = result;
      ArrayPrototypePush(records, { info: `${deserializeInfo}`, data: write(data) });
    }
    return { root, buffers: moved, hosts: records };
  }

  let createObject;
  // Message::Deserialize. Ports received are pushed to `portList`.
  function deserialize(message, portList) {
    const objects = [];
    const hosts = ArrayPrototypeMap(message.hosts, (host) => {
      if (host.port) {
        const object = newPort(host.port);
        if (portList) ArrayPrototypePush(portList, object);
        return object;
      }
      check(typeof createObject === 'function', '!env->messaging_deserialize_create_object().IsEmpty()');
      const object = createObject(host.info);
      if (!isObject(object) || !isTransferableJS(object)) throw dataCloneError('Unable to deserialize cloned data.');
      return object;
    });
    const read = (r) => {
      if (r === null || typeof r !== 'object') return r;
      const set = (value) => { objects[r.id] = value; return value; };
      switch (r.k) {
        case 'ref': return objects[r.id];
        case 'array': {
          const out = set(new Array(r.length));
          for (let i = 0; i < r.keys.length; i++) out[r.keys[i]] = read(r.values[i]);
          return out;
        }
        case 'object': {
          const out = set({});
          for (let i = 0; i < r.keys.length; i++) {
            ObjectDefineProperty(out, r.keys[i], { __proto__: null, value: read(r.values[i]), writable: true, enumerable: true, configurable: true });
          }
          return out;
        }
        case 'date': return set(new Date(r.time));
        case 'regexp': return set(new RegExp(r.source, r.flags));
        case 'boolean': return set(new Boolean(r.value));
        case 'number': return set(new Number(r.value));
        case 'string': return set(new String(r.value));
        case 'bigint': return set(Object(r.value));
        case 'map': {
          const out = set(new Map());
          for (let i = 0; i < r.entries.length; i += 2) MapPrototypeSet(out, read(r.entries[i]), read(r.entries[i + 1]));
          return out;
        }
        case 'set': {
          const out = set(new Set());
          for (let i = 0; i < r.entries.length; i++) SetPrototypeAdd(out, read(r.entries[i]));
          return out;
        }
        case 'buffer': {
          const length = ArrayBufferPrototypeGetByteLength(r.bytes);
          if (r.max === undefined) return set(ArrayBufferPrototypeSlice(r.bytes, 0));
          const out = set(new ArrayBuffer(length, { maxByteLength: r.max }));
          new Uint8Array(out).set(new Uint8Array(r.bytes));
          return out;
        }
        case 'transferred': return set(message.buffers[r.index]);
        case 'shared': return set(r.buffer);
        case 'view': {
          const Ctor = typedArrays.get(r.type);
          return set(new Ctor(read(r.buffer), r.offset, r.length));
        }
        case 'dataview': return set(new DataView(read(r.buffer), r.offset, r.length));
        case 'error': {
          const Ctor = r.proto.constructor;
          const out = set(new Ctor());
          if (r.message !== undefined) {
            ObjectDefineProperty(out, 'message', { __proto__: null, value: r.message, writable: true, enumerable: false, configurable: true });
          }
          if (r.stack !== undefined) {
            ObjectDefineProperty(out, 'stack', { __proto__: null, value: r.stack, writable: true, enumerable: false, configurable: true });
          } else {
            delete out.stack;
          }
          if (r.cause !== undefined) {
            ObjectDefineProperty(out, 'cause', { __proto__: null, value: read(r.cause), writable: true, enumerable: false, configurable: true });
          }
          return out;
        }
        case 'host': return set(hosts[r.index]);
        default: throw new Error(`Unknown record ${r.k}`);
      }
    };
    const value = read(message.root);
    ArrayPrototypeForEach(message.hosts, (host, i) => {
      if (host.port) return;
      const data = read(host.data);
      const method = hosts[i][messaging_deserialize_symbol];
      if (typeof method === 'function') FunctionPrototypeCall(method, hosts[i], data);
    });
    return value;
  }

  const requirePort = (value) => {
    if (!isPort(value)) {
      throw codeError(TypeError, 'ERR_INVALID_ARG_TYPE', 'The "port" argument must be a MessagePort instance');
    }
  };

  return {
    MessageChannel,
    MessagePort,
    DOMException,
    QuotaExceededError: perContextExports.QuotaExceededError,
    exposeLazyDOMExceptionProperty(target) {
      check(isObject(target), 'args[0]->IsObject()');
      let value = DOMException;
      ObjectDefineProperty(target, 'DOMException', {
        __proto__: null, enumerable: false, configurable: true,
        get() { return value; }, set(v) { value = v; },
      });
    },
    stopMessagePort(port) {
      check(isObject(port), 'args[0]->IsObject()');
      const native = unwrap(port);
      if (native !== undefined && native.data) native.receiving = false;
    },
    drainMessagePort(port) {
      const native = unwrap(port);
      if (native !== undefined) native.onMessage(true);
    },
    receiveMessageOnPort(port) {
      requirePort(port);
      const native = unwrap(port);
      if (native === undefined || native.data === null) return no_message_symbol;
      return native.receive(true);
    },
    moveMessagePortToContext(port) {
      requirePort(port);
      throw codeError(TypeError, 'ERR_METHOD_NOT_IMPLEMENTED', 'The moveMessagePortToContext() method is not implemented');
    },
    setDeserializerCreateObjectFunction(fn) {
      check(typeof fn === 'function', 'args[0]->IsFunction()');
      createObject = fn;
    },
    broadcastChannel(name) {
      check(typeof name === 'string', 'args[0]->IsString()');
      let group = groups.get(name);
      if (group === undefined) groups.set(name, group = new SiblingGroup(name));
      return newPort(undefined, group);
    },
    structuredClone(value, options) {
      const list = options.transfer;
      const transfer = [];
      for (let i = 0; i < list.length; i++) ArrayPrototypePush(transfer, list[i]);
      return deserialize(serialize(value, transfer, undefined), undefined);
    },
  };
});

// src/node_blob.cc: in-memory and file-backed Blob handles. File-backed
// blobs stat and read through the gated `fs` module.
define('blob', (env, loaders) => {
  const objects = new Map();
  let fsMod;
  const fs = () => fsMod ??= loaders.require('fs');

  const makeHandle = (parts) => {
    const hasFile = parts.some((p) => p.kind === 'file');
    return {
      __parts: parts,
      slice(start, end) {
        const sliced = [];
        let pos = 0;
        for (const part of parts) {
          const len = part.kind === 'mem' ? part.bytes.byteLength : part.end - part.start;
          const s = Math.max(0, start - pos);
          const e = Math.min(len, end - pos);
          if (e > s) {
            if (part.kind === 'mem') {
              sliced.push({ kind: 'mem', bytes: part.bytes.subarray(s, e) });
            } else {
              sliced.push({ ...part, start: part.start + s, end: part.start + e });
            }
          }
          pos += len;
        }
        return makeHandle(sliced);
      },
      getReader() {
        let index = 0;
        return {
          setWakeup() {},
          pull(cb) {
            if (index >= parts.length) {
              if (hasFile) queueMicrotask(() => cb(0, undefined));
              else cb(0, undefined);
              return;
            }
            const part = parts[index++];
            if (part.kind === 'mem') {
              const ab = part.bytes.buffer.slice(part.bytes.byteOffset, part.bytes.byteOffset + part.bytes.byteLength);
              if (hasFile) queueMicrotask(() => cb(1, ab));
              else cb(1, ab);
              return;
            }
            queueMicrotask(() => {
              let fd;
              try {
                const stat = fs().statSync(part.path);
                if (stat.size !== part.size || stat.mtimeMs !== part.mtimeMs) {
                  cb(-1, undefined);
                  return;
                }
                const len = part.end - part.start;
                const buf = new Uint8Array(len);
                if (len > 0) {
                  fd = fs().openSync(part.path, 'r');
                  const read = fs().readSync(fd, buf, 0, len, part.start);
                  if (read !== len) {
                    cb(-1, undefined);
                    return;
                  }
                }
                cb(1, buf.buffer);
              } catch {
                cb(-1, undefined);
              } finally {
                if (fd !== undefined) {
                  try { fs().closeSync(fd); } catch {}
                }
              }
            });
          },
        };
      },
    };
  };

  return {
    createBlob(sources, _length) {
      const parts = [];
      for (const src of sources) {
        if (src && Array.isArray(src.__parts)) {
          parts.push(...src.__parts);
        } else if (src instanceof Uint8Array) {
          parts.push({ kind: 'mem', bytes: src });
        }
      }
      return makeHandle(parts);
    },
    createBlobFromFilePath(path) {
      const stat = fs().statSync(path);
      if (!stat.isFile()) return undefined;
      const handle = makeHandle([{
        kind: 'file', path, start: 0, end: stat.size, mtimeMs: stat.mtimeMs, size: stat.size,
      }]);
      return [handle, stat.size];
    },
    concat(buffers) {
      let total = 0;
      for (let i = 0; i < buffers.length; i++) total += buffers[i].byteLength;
      const out = new Uint8Array(total);
      let offset = 0;
      for (let i = 0; i < buffers.length; i++) {
        out.set(new Uint8Array(buffers[i]), offset);
        offset += buffers[i].byteLength;
      }
      return out.buffer;
    },
    storeDataObject(id, handle, length, type) {
      objects.set(`${id}`, [handle, length, type]);
    },
    getDataObject(id) {
      return objects.get(`${id}`);
    },
    revokeDataObject(url) {
      const str = `${url}`;
      const prefix = 'blob:nodedata:';
      if (str.startsWith(prefix)) objects.delete(str.slice(prefix.length));
    },
  };
});
