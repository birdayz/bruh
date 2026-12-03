// src/node_serdes.cc over V8's ValueSerializer and ValueDeserializer
// (deps/v8/src/objects/value-serializer.cc, wire format version 15), byte
// for byte. Node's SerializerContext and DeserializerContext are the
// delegates: _getDataCloneError, _getSharedArrayBufferId, _writeHostObject
// and _readHostObject are looked up on the JavaScript object.
//
// What V8 decides from a value's heap representation is inferred from what
// JavaScript can see: an integer in int32 range (other than -0) is a Smi; a
// string is one-byte when every code unit fits in a byte; an array is
// serialized densely when it is extensible and every index below its length
// is an own enumerable data property (V8's packed, fast elements), and its
// numbers as doubles when they are all numbers and one is not a Smi (V8's
// PACKED_DOUBLE_ELEMENTS). A typed array or DataView on a resizable buffer
// is length-tracking when it follows the buffer's length, found by growing
// the buffer by a byte and back.
define('serdes', (env) => {
  const {
    ArrayBufferIsView, ArrayBufferPrototypeGetByteLength, ArrayBufferPrototypeGetDetached,
    ArrayBufferPrototypeGetMaxByteLength, ArrayBufferPrototypeGetResizable, ArrayPrototypePush,
    BigIntPrototypeValueOf, BooleanPrototypeValueOf, DataViewPrototypeGetBuffer, DataViewPrototypeGetByteLength,
    DataViewPrototypeGetByteOffset, DatePrototypeGetTime, Error, EvalError, FunctionPrototypeCall,
    FunctionPrototypeToString, MapPrototypeForEach, MapPrototypeSet, NumberIsInteger, NumberPrototypeValueOf,
    ObjectDefineProperty, ObjectGetOwnPropertyDescriptor, ObjectGetPrototypeOf, ObjectIsExtensible, ObjectKeys,
    ObjectPrototypeHasOwnProperty, ObjectSetPrototypeOf, RangeError, ReferenceError, RegExpPrototypeGetSource,
    SafeMap, SafeWeakMap, SafeWeakSet, SetPrototypeAdd, SetPrototypeForEach, StringPrototypeCharCodeAt, StringPrototypeValueOf,
    SymbolPrototypeToString, SyntaxError, TypeError, TypedArrayPrototypeGetBuffer, TypedArrayPrototypeGetByteLength,
    TypedArrayPrototypeGetByteOffset, URIError,
  } = env.primordials;
  const { classId, classes: C } = env.natives.util;
  const decodeUTF8 = env.natives.encoding_binding.decodeUTF8;

  const kLatestVersion = 15;
  // FixedArray::kMaxLength on 64-bit hosts.
  const kMaxFixedArrayLength = 134217725;
  const T = {
    kVersion: 0xFF, kPadding: 0x00, kVerifyObjectCount: 0x3F, kTheHole: 0x2D, kUndefined: 0x5F, kNull: 0x30,
    kTrue: 0x54, kFalse: 0x46, kInt32: 0x49, kUint32: 0x55, kDouble: 0x4E, kBigInt: 0x5A, kUtf8String: 0x53,
    kOneByteString: 0x22, kTwoByteString: 0x63, kObjectReference: 0x5E, kBeginJSObject: 0x6F, kEndJSObject: 0x7B,
    kBeginSparseJSArray: 0x61, kEndSparseJSArray: 0x40, kBeginDenseJSArray: 0x41, kEndDenseJSArray: 0x24,
    kDate: 0x44, kTrueObject: 0x79, kFalseObject: 0x78, kNumberObject: 0x6E, kBigIntObject: 0x7A,
    kStringObject: 0x73, kRegExp: 0x52, kBeginJSMap: 0x3B, kEndJSMap: 0x3A, kBeginJSSet: 0x27, kEndJSSet: 0x2C,
    kArrayBuffer: 0x42, kImmutableArrayBuffer: 0x43, kResizableArrayBuffer: 0x7E, kArrayBufferTransfer: 0x74,
    kArrayBufferView: 0x56, kSharedArrayBuffer: 0x75, kSharedObject: 0x70, kWasmModuleTransfer: 0x77,
    kHostObject: 0x5C, kWasmMemoryTransfer: 0x6D, kError: 0x72,
  };
  // ErrorTag.
  const E = {
    kEvalErrorPrototype: 0x45, kRangeErrorPrototype: 0x52, kReferenceErrorPrototype: 0x46,
    kSyntaxErrorPrototype: 0x53, kTypeErrorPrototype: 0x54, kUriErrorPrototype: 0x55, kMessage: 0x6D,
    kCause: 0x63, kStack: 0x73, kEnd: 0x2E,
  };
  const errorTags = new SafeMap([
    ['EvalError', E.kEvalErrorPrototype], ['RangeError', E.kRangeErrorPrototype],
    ['ReferenceError', E.kReferenceErrorPrototype], ['SyntaxError', E.kSyntaxErrorPrototype],
    ['TypeError', E.kTypeErrorPrototype], ['URIError', E.kUriErrorPrototype],
  ]);
  const errorConstructors = new SafeMap([
    [E.kEvalErrorPrototype, EvalError], [E.kRangeErrorPrototype, RangeError],
    [E.kReferenceErrorPrototype, ReferenceError], [E.kSyntaxErrorPrototype, SyntaxError],
    [E.kTypeErrorPrototype, TypeError], [E.kUriErrorPrototype, URIError],
  ]);
  // ArrayBufferViewTag by QuickJS class, and the constructor and element
  // size by tag.
  const viewTags = new SafeMap([
    [C.INT8_ARRAY, 0x62], [C.UINT8_ARRAY, 0x42], [C.UINT8C_ARRAY, 0x43], [C.INT16_ARRAY, 0x77],
    [C.UINT16_ARRAY, 0x57], [C.INT32_ARRAY, 0x64], [C.UINT32_ARRAY, 0x44], [C.FLOAT32_ARRAY, 0x66],
    [C.FLOAT64_ARRAY, 0x46], [C.BIG_INT64_ARRAY, 0x71], [C.BIG_UINT64_ARRAY, 0x51], [C.DATAVIEW, 0x3F],
  ]);
  const viewTypes = new SafeMap([
    [0x62, [Int8Array, 1]], [0x42, [Uint8Array, 1]], [0x43, [Uint8ClampedArray, 1]], [0x77, [Int16Array, 2]],
    [0x57, [Uint16Array, 2]], [0x64, [Int32Array, 4]], [0x44, [Uint32Array, 4]], [0x66, [Float32Array, 4]],
    [0x46, [Float64Array, 8]], [0x71, [BigInt64Array, 8]], [0x51, [BigUint64Array, 8]],
  ]);
  if (typeof Float16Array === 'function') {
    viewTags.set(C.FLOAT16_ARRAY, 0x68);
    viewTypes.set(0x68, [Float16Array, 2]);
  }
  // JSRegExp::Flags bits.
  const regExpFlags = [
    ['global', 'g', 1], ['ignoreCase', 'i', 2], ['multiline', 'm', 4], ['sticky', 'y', 8], ['unicode', 'u', 16],
    ['dotAll', 's', 32], ['hasIndices', 'd', 128], ['unicodeSets', 'v', 256],
  ];
  const kRegExpLinear = 64;
  const kRegExpFlagCount = 9;
  const regExpGetter = (name) => ObjectGetOwnPropertyDescriptor(RegExp.prototype, name).get;
  const regExpFlagGetters = regExpFlags.map(([name, letter, bit]) => [regExpGetter(name), letter, bit]);
  const immutableGetter = ObjectGetOwnPropertyDescriptor(ArrayBuffer.prototype, 'immutable')?.get;
  const transferToImmutable = ArrayBuffer.prototype.transferToImmutable;
  const resize = ArrayBuffer.prototype.resize;

  const codeError = (Ctor, code, message) => {
    const error = new Ctor(message);
    error.code = code;
    return error;
  };
  const check = (ok, what) => {
    if (!ok) throw new Error(`Assertion failed: ${what}`);
  };
  const isObject = (value) => value !== null && (typeof value === 'object' || typeof value === 'function');
  const isArrayBuffer = (value) => isObject(value) && classId(value) === C.ARRAY_BUFFER;
  const isSharedArrayBuffer = (value) => isObject(value) && classId(value) === C.SHARED_ARRAY_BUFFER;
  const isSmi = (n) => NumberIsInteger(n) && n >= -2147483648 && n <= 2147483647 && !(n === 0 && 1 / n < 0);
  // A canonical array index: an integer key below 2 ** 32 - 1.
  const arrayIndex = (key) => {
    if (key === '0') return 0;
    const c = StringPrototypeCharCodeAt(key, 0);
    if (!(c >= 0x31 && c <= 0x39) || key.length > 10) return -1;
    const n = +key;
    return NumberIsInteger(n) && n < 4294967295 && `${n}` === key ? n : -1;
  };

  // JSReceiver::GetConstructorName, for "#<Name> could not be cloned.".
  const constructorName = (value) => {
    if (classId(value) === C.PROXY) return 'Object';
    for (let o = value; o !== null; o = ObjectGetPrototypeOf(o)) {
      const d = ObjectGetOwnPropertyDescriptor(o, 'constructor');
      if (d && typeof d.value === 'function' && typeof d.value.name === 'string' && d.value.name) return d.value.name;
    }
    return 'Object';
  };
  // Object::NoSideEffectsToString of what could not be cloned.
  const describe = (value) => {
    if (typeof value === 'symbol') return SymbolPrototypeToString(value);
    if (typeof value === 'function') return FunctionPrototypeToString(value);
    if (classId(value) === C.SYMBOL) return '[object Symbol]';
    return `#<${constructorName(value)}>`;
  };

  // ---- ValueSerializer ------------------------------------------------
  // Arrays the deserializer made: V8 makes them with holey elements (or
  // through SetLength), so they serialize sparsely ever after.
  const holeyArrays = new SafeWeakSet();
  const serializers = new SafeWeakMap();
  class ValueSerializer {
    constructor(holder) {
      this.holder = holder;
      this.buffer = new Uint8Array(0);
      this.view = new DataView(this.buffer.buffer);
      this.size = 0;
      this.ids = new SafeMap();
      this.nextId = 0;
      this.transfers = new SafeMap();
      this.viewsAsHostObjects = false;
    }
    reserve(bytes) {
      const needed = this.size + bytes;
      if (needed > this.buffer.length) {
        const grown = new Uint8Array(Math.max(needed, this.buffer.length * 2) + 64);
        grown.set(this.buffer.subarray(0, this.size));
        this.buffer = grown;
        this.view = new DataView(grown.buffer);
      }
      const at = this.size;
      this.size = needed;
      return at;
    }
    // `reserve` may replace the buffer: it runs before the buffer is read.
    tag(tag) {
      const at = this.reserve(1);
      this.buffer[at] = tag;
    }
    rawBytes(bytes) {
      const at = this.reserve(bytes.length);
      this.buffer.set(bytes, at);
    }
    varint(value) {
      value = value >>> 0;
      do {
        let byte = value & 0x7F;
        value = Math.floor(value / 128);
        if (value) byte |= 0x80;
        this.tag(byte);
      } while (value);
    }
    varint64(value) {
      do {
        let byte = Number(value & 0x7Fn);
        value >>= 7n;
        if (value) byte |= 0x80;
        this.tag(byte);
      } while (value);
    }
    zigzag(value) { this.varint(((value << 1) ^ (value >> 31)) >>> 0); }
    double(value) {
      const at = this.reserve(8);
      this.view.setFloat64(at, value, true);
    }
    // Through the delegate: ThrowDataCloneError.
    cloneError(message) {
      const make = this.holder._getDataCloneError;
      check(typeof make === 'function', 'get_data_clone_error->IsFunction()');
      throw FunctionPrototypeCall(make, this.holder, message);
    }

    header() {
      this.tag(T.kVersion);
      this.varint(kLatestVersion);
    }
    writeObject(value) {
      switch (typeof value) {
        case 'undefined': return this.tag(T.kUndefined);
        case 'boolean': return this.tag(value ? T.kTrue : T.kFalse);
        case 'number': return this.writeNumber(value);
        case 'bigint':
          this.tag(T.kBigInt);
          return this.bigIntContents(value);
        case 'string': return this.writeString(value);
        case 'symbol': return this.cloneError(`${describe(value)} could not be cloned.`);
        default: break;
      }
      if (value === null) return this.tag(T.kNull);
      // A view's buffer goes first, before the view gets its id.
      const kind = classId(value);
      if (viewTags.has(kind) && !this.ids.has(value) && !this.viewsAsHostObjects) {
        this.writeReceiver(kind === C.DATAVIEW ? DataViewPrototypeGetBuffer(value) : TypedArrayPrototypeGetBuffer(value));
      }
      return this.writeReceiver(value);
    }
    writeNumber(value) {
      if (isSmi(value)) {
        this.tag(T.kInt32);
        this.zigzag(value);
      } else {
        this.tag(T.kDouble);
        this.double(value);
      }
    }
    bigIntContents(value) {
      const negative = value < 0n;
      let magnitude = negative ? -value : value;
      const bytes = [];
      while (magnitude > 0n) {
        ArrayPrototypePush(bytes, Number(magnitude & 0xFFn));
        magnitude >>= 8n;
      }
      while (bytes.length % 8) ArrayPrototypePush(bytes, 0);
      this.varint(bytes.length * 2 + (negative && bytes.length ? 1 : 0));
      this.rawBytes(bytes);
    }
    writeString(value) {
      const length = value.length;
      let oneByte = true;
      for (let i = 0; i < length; i++) {
        if (StringPrototypeCharCodeAt(value, i) > 0xFF) { oneByte = false; break; }
      }
      if (oneByte) {
        this.tag(T.kOneByteString);
        this.varint(length);
        const at = this.reserve(length);
        for (let i = 0; i < length; i++) this.buffer[at + i] = StringPrototypeCharCodeAt(value, i);
        return;
      }
      const byteLength = length * 2;
      // The reading code expects two-byte strings to be aligned.
      if ((this.size + 1 + varintSize(byteLength)) & 1) this.tag(T.kPadding);
      this.tag(T.kTwoByteString);
      this.varint(byteLength);
      const at = this.reserve(byteLength);
      for (let i = 0; i < length; i++) this.view.setUint16(at + i * 2, StringPrototypeCharCodeAt(value, i), true);
    }
    writeReceiver(value) {
      const seen = this.ids.get(value);
      if (seen !== undefined) {
        this.tag(T.kObjectReference);
        return this.varint(seen);
      }
      this.ids.set(value, this.nextId++);
      if (typeof value === 'function' || value === globalThis) {
        return this.cloneError(`${describe(value)} could not be cloned.`);
      }
      const kind = classId(value);
      switch (kind) {
        case C.ARRAY: return this.writeArray(value);
        case C.OBJECT: return this.writeJSObject(value);
        case C.DATE:
          this.tag(T.kDate);
          return this.double(DatePrototypeGetTime(value));
        case C.BOOLEAN: return this.tag(BooleanPrototypeValueOf(value) ? T.kTrueObject : T.kFalseObject);
        case C.NUMBER:
          this.tag(T.kNumberObject);
          return this.double(NumberPrototypeValueOf(value));
        case C.BIG_INT:
          this.tag(T.kBigIntObject);
          return this.bigIntContents(BigIntPrototypeValueOf(value));
        case C.STRING:
          this.tag(T.kStringObject);
          return this.writeString(StringPrototypeValueOf(value));
        case C.REGEXP: {
          this.tag(T.kRegExp);
          this.writeString(RegExpPrototypeGetSource(value));
          let flags = 0;
          for (const [get, , bit] of regExpFlagGetters) if (get && FunctionPrototypeCall(get, value)) flags |= bit;
          return this.varint(flags);
        }
        case C.MAP: {
          const entries = [];
          MapPrototypeForEach(value, (v, k) => { ArrayPrototypePush(entries, k, v); });
          this.tag(T.kBeginJSMap);
          for (let i = 0; i < entries.length; i++) this.writeObject(entries[i]);
          this.tag(T.kEndJSMap);
          return this.varint(entries.length);
        }
        case C.SET: {
          const entries = [];
          SetPrototypeForEach(value, (v) => { ArrayPrototypePush(entries, v); });
          this.tag(T.kBeginJSSet);
          for (let i = 0; i < entries.length; i++) this.writeObject(entries[i]);
          this.tag(T.kEndJSSet);
          return this.varint(entries.length);
        }
        case C.ARRAY_BUFFER: return this.writeArrayBuffer(value);
        case C.SHARED_ARRAY_BUFFER: {
          const id = this.holder._getSharedArrayBufferId;
          // The delegate's default: ValueSerializer::Delegate::GetSharedArrayBufferId.
          if (typeof id !== 'function') throw new Error(`${describe(value)} could not be cloned.`);
          const index = FunctionPrototypeCall(id, this.holder, value) >>> 0;
          this.tag(T.kSharedArrayBuffer);
          return this.varint(index);
        }
        case C.ERROR: case C.DOM_EXCEPTION: return this.writeError(value);
        default:
          if (viewTags.has(kind)) return this.writeView(value, kind);
          return this.cloneError(`${describe(value)} could not be cloned.`);
      }
    }
    // The own enumerable string-keyed properties, indices as numbers.
    writeProperties(object, keys) {
      let written = 0;
      for (let i = 0; i < keys.length; i++) {
        const key = keys[i];
        const value = object[key];
        // A getter may have deleted it.
        if (!ObjectPrototypeHasOwnProperty(object, key)) continue;
        const index = arrayIndex(key);
        if (index === -1) this.writeString(key);
        else this.writeNumber(index);
        this.writeObject(value);
        written++;
      }
      return written;
    }
    writeJSObject(object) {
      this.tag(T.kBeginJSObject);
      const written = this.writeProperties(object, ObjectKeys(object));
      this.tag(T.kEndJSObject);
      this.varint(written);
    }
    writeArray(array) {
      const length = array.length;
      const keys = ObjectKeys(array);
      let dense = !holeyArrays.has(array) && ObjectIsExtensible(array) && keys.length >= length;
      for (let i = 0; dense && i < length; i++) {
        const d = ObjectGetOwnPropertyDescriptor(array, i);
        if (arrayIndex(keys[i]) !== i || d === undefined || !ObjectPrototypeHasOwnProperty(d, 'value')) dense = false;
      }
      if (!dense) {
        this.tag(T.kBeginSparseJSArray);
        this.varint(length);
        const written = this.writeProperties(array, keys);
        this.tag(T.kEndSparseJSArray);
        this.varint(written);
        return this.varint(length);
      }
      this.tag(T.kBeginDenseJSArray);
      this.varint(length);
      let doubles = length > 0;
      let anyDouble = false;
      for (let i = 0; doubles && i < length; i++) {
        const element = array[i];
        if (typeof element !== 'number') doubles = false;
        else if (!isSmi(element)) anyDouble = true;
      }
      if (doubles && anyDouble) {
        for (let i = 0; i < length; i++) {
          this.tag(T.kDouble);
          this.double(array[i]);
        }
      } else {
        for (let i = 0; i < length; i++) {
          // An element may have gone while serializing the ones before.
          if (!ObjectPrototypeHasOwnProperty(array, i)) {
            this.tag(T.kTheHole);
            continue;
          }
          this.writeObject(array[i]);
        }
      }
      const written = this.writeProperties(array, keys.slice(length));
      this.tag(T.kEndDenseJSArray);
      this.varint(written);
      this.varint(length);
    }
    writeArrayBuffer(buffer) {
      const transfer = this.transfers.get(buffer);
      if (transfer !== undefined) {
        this.tag(T.kArrayBufferTransfer);
        return this.varint(transfer);
      }
      if (ArrayBufferPrototypeGetDetached(buffer)) {
        return this.cloneError('An ArrayBuffer is detached and could not be cloned.');
      }
      const byteLength = ArrayBufferPrototypeGetByteLength(buffer);
      const bytes = new Uint8Array(buffer, 0, byteLength);
      if (ArrayBufferPrototypeGetResizable(buffer)) {
        this.tag(T.kResizableArrayBuffer);
        this.varint(byteLength);
        this.varint(ArrayBufferPrototypeGetMaxByteLength(buffer));
        return this.rawBytes(bytes);
      }
      this.tag(immutableGetter && FunctionPrototypeCall(immutableGetter, buffer) ? T.kImmutableArrayBuffer : T.kArrayBuffer);
      this.varint(byteLength);
      this.rawBytes(bytes);
    }
    writeView(view, kind) {
      if (this.viewsAsHostObjects) return this.writeHostObject(view);
      this.tag(T.kArrayBufferView);
      const isDataView = kind === C.DATAVIEW;
      const buffer = isDataView ? DataViewPrototypeGetBuffer(view) : TypedArrayPrototypeGetBuffer(view);
      const byteOffset = isDataView ? DataViewPrototypeGetByteOffset(view) : TypedArrayPrototypeGetByteOffset(view);
      const byteLength = isDataView ? DataViewPrototypeGetByteLength(view) : TypedArrayPrototypeGetByteLength(view);
      const backedByRab = isArrayBuffer(buffer) && ArrayBufferPrototypeGetResizable(buffer);
      const lengthTracking = backedByRab && isLengthTracking(view, isDataView, buffer, byteOffset, byteLength);
      this.varint(viewTags.get(kind));
      this.varint(byteOffset);
      // A length-tracking view's own byte length is 0.
      this.varint(lengthTracking ? 0 : byteLength);
      this.varint((lengthTracking ? 1 : 0) | (backedByRab ? 2 : 0));
    }
    writeError(error) {
      const message = ObjectGetOwnPropertyDescriptor(error, 'message');
      const cause = ObjectGetOwnPropertyDescriptor(error, 'cause');
      this.tag(T.kError);
      const prototype = errorTags.get(`${error.name}`);
      if (prototype !== undefined) this.varint(prototype);
      if (message !== undefined && ObjectPrototypeHasOwnProperty(message, 'value')) {
        const text = `${message.value}`;
        this.varint(E.kMessage);
        this.writeString(text);
      }
      const stack = error.stack;
      if (typeof stack === 'string') {
        this.varint(E.kStack);
        this.writeString(stack);
      }
      if (cause !== undefined && ObjectPrototypeHasOwnProperty(cause, 'value')) {
        this.varint(E.kCause);
        this.writeObject(cause.value);
      }
      this.varint(E.kEnd);
    }
    writeHostObject(object) {
      this.tag(T.kHostObject);
      const write = this.holder._writeHostObject;
      // The delegate's default: ValueSerializer::Delegate::WriteHostObject.
      if (typeof write !== 'function') throw new Error(`${describe(object)} could not be cloned.`);
      FunctionPrototypeCall(write, this.holder, object);
    }
  }
  const varintSize = (value) => {
    let size = 0;
    do { size++; value = Math.floor(value / 128); } while (value);
    return size;
  };
  // Whether a view on a resizable buffer follows the buffer's length: grow
  // the buffer by a byte (or, at its maximum, shrink it by one) and back.
  const isLengthTracking = (view, isDataView, buffer, byteOffset, byteLength) => {
    const length = ArrayBufferPrototypeGetByteLength(buffer);
    if (byteOffset + byteLength !== length) return false;
    const viewLength = () => (isDataView ? DataViewPrototypeGetByteLength(view) : TypedArrayPrototypeGetByteLength(view));
    if (length < ArrayBufferPrototypeGetMaxByteLength(buffer)) {
      FunctionPrototypeCall(resize, buffer, length + 1);
      const tracks = viewLength() !== byteLength;
      FunctionPrototypeCall(resize, buffer, length);
      return tracks;
    }
    if (length === 0 || byteLength === 0) return true;
    const last = new Uint8Array(buffer, length - 1, 1)[0];
    FunctionPrototypeCall(resize, buffer, length - 1);
    let tracks;
    try { tracks = viewLength() !== 0; } catch { tracks = false; }
    FunctionPrototypeCall(resize, buffer, length);
    new Uint8Array(buffer, length - 1, 1)[0] = last;
    return tracks;
  };

  function Serializer() {
    if (new.target === undefined) {
      throw codeError(TypeError, 'ERR_CONSTRUCT_CALL_REQUIRED', "Class constructor Serializer cannot be invoked without 'new'");
    }
    serializers.set(this, new ValueSerializer(this));
  }
  const serializerMethods = {
    writeHeader() {
      serializers.get(this)?.header();
    },
    writeValue(...args) {
      const s = serializers.get(this);
      if (s === undefined) return undefined;
      s.writeObject(args[0]);
      return true;
    },
    releaseBuffer() {
      const s = serializers.get(this);
      if (s === undefined) return undefined;
      const out = new Uint8Array(s.size);
      out.set(s.buffer.subarray(0, s.size));
      s.buffer = new Uint8Array(0);
      s.view = new DataView(s.buffer.buffer);
      s.size = 0;
      if (env.bufferPrototype) ObjectSetPrototypeOf(out, env.bufferPrototype);
      return out;
    },
    transferArrayBuffer(...args) {
      const s = serializers.get(this);
      if (s === undefined) return;
      const id = args[0] >>> 0;
      if (!isArrayBuffer(args[1])) {
        throw codeError(TypeError, 'ERR_INVALID_ARG_TYPE', 'arrayBuffer must be an ArrayBuffer');
      }
      s.transfers.set(args[1], id);
    },
    writeUint32(...args) {
      const s = serializers.get(this);
      if (s !== undefined) s.varint(toNumber(args[0]) >>> 0);
    },
    writeUint64(...args) {
      const s = serializers.get(this);
      if (s === undefined) return;
      const hi = toNumber(args[0]) >>> 0;
      const lo = toNumber(args[1]) >>> 0;
      s.varint64((BigInt(hi) << 32n) | BigInt(lo));
    },
    writeDouble(...args) {
      const s = serializers.get(this);
      if (s !== undefined) s.double(toNumber(args[0]));
    },
    writeRawBytes(...args) {
      const s = serializers.get(this);
      if (s === undefined) return;
      const source = args[0];
      if (!ArrayBufferIsView(source)) {
        throw codeError(TypeError, 'ERR_INVALID_ARG_TYPE', 'source must be a TypedArray or a DataView');
      }
      s.rawBytes(new Uint8Array(source.buffer, source.byteOffset, source.byteLength));
    },
    _setTreatArrayBufferViewsAsHostObjects(...args) {
      const s = serializers.get(this);
      if (s !== undefined) s.viewsAsHostObjects = !!args[0];
    },
  };
  // Value::NumberValue: ToNumber, which refuses a BigInt.
  const toNumber = (value) => +value;

  // ---- ValueDeserializer ----------------------------------------------
  const FAIL = Symbol('fail');
  const deserializationError = () => new Error('Unable to deserialize cloned data.');
  const versionError = () => new Error('Unable to deserialize cloned data due to invalid or unsupported version.');
  const deserializers = new SafeWeakMap();
  class ValueDeserializer {
    constructor(holder, bytes) {
      this.holder = holder;
      this.bytes = bytes;
      this.view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
      this.position = 0;
      this.end = bytes.length;
      this.version = 0;
      this.ids = [];
      this.nextId = 0;
      this.transfers = undefined;
      this.version13Broken = false;
    }
    readTag() {
      let tag;
      do {
        if (this.position >= this.end) return undefined;
        tag = this.bytes[this.position++];
      } while (tag === T.kPadding);
      return tag;
    }
    peekTag() {
      let at = this.position;
      let tag;
      do {
        if (at >= this.end) return undefined;
        tag = this.bytes[at++];
      } while (tag === T.kPadding);
      return tag;
    }
    consumeTag() { this.readTag(); }
    // A base-128 varint of `bits` bits: more significant bits are dropped,
    // and no more bytes are read than the type can hold.
    readVarint(bits = 32) {
      let value = 0;
      let shift = 0;
      for (;;) {
        if (this.position >= this.end) return FAIL;
        const byte = this.bytes[this.position];
        if (shift >= bits) return value;
        value += (byte & 0x7F) * 2 ** shift;
        shift += 7;
        this.position++;
        if (!(byte & 0x80)) break;
      }
      return value % 2 ** bits;
    }
    readVarint64() {
      let value = 0n;
      let shift = 0n;
      for (;;) {
        if (this.position >= this.end) return FAIL;
        const byte = this.bytes[this.position];
        if (shift >= 64n) return value;
        value |= BigInt(byte & 0x7F) << shift;
        shift += 7n;
        this.position++;
        if (!(byte & 0x80)) break;
      }
      return value & 0xFFFFFFFFFFFFFFFFn;
    }
    readZigZag() {
      const value = this.readVarint();
      if (value === FAIL) return FAIL;
      return (value >>> 1) ^ -(value & 1);
    }
    readDouble() {
      if (this.end - this.position < 8) return FAIL;
      const value = this.view.getFloat64(this.position, true);
      this.position += 8;
      return value;
    }
    readRawBytes(size) {
      if (size > this.end - this.position) return FAIL;
      const at = this.position;
      this.position += size;
      return at;
    }

    readHeader() {
      if (this.position < this.end && this.bytes[this.position] === T.kVersion) {
        this.readTag();
        const version = this.readVarint();
        if (version === FAIL || version > kLatestVersion) throw versionError();
        this.version = version;
      }
    }
    // ReadObjectWrapper.
    readValue() {
      if (this.version === 0) return this.readLegacy();
      const start = this.position;
      let result = this.readObject();
      // Data written by a broken version 13 serializer (crbug.com/1284506).
      if (result === FAIL && this.version === 13) {
        this.version13Broken = true;
        this.position = start;
        result = this.readObject();
      }
      if (result === FAIL) throw deserializationError();
      return result;
    }
    addObject(id, object) { this.ids[id] = object; }
    readObject() {
      let result = this.readObjectInternal();
      // A view consumes the buffer read before it.
      if (result !== FAIL && isArrayBuffer(result) && this.peekTag() === T.kArrayBufferView) {
        this.consumeTag();
        result = this.readView(result);
      }
      return result;
    }
    readObjectInternal() {
      const tag = this.readTag();
      switch (tag) {
        case undefined: return FAIL;
        case T.kVerifyObjectCount:
          if (this.readVarint() === FAIL) return FAIL;
          return this.readObject();
        case T.kUndefined: return undefined;
        case T.kNull: return null;
        case T.kTrue: return true;
        case T.kFalse: return false;
        case T.kInt32: return this.readZigZag();
        case T.kUint32: return this.readVarint();
        case T.kDouble: return this.readDouble();
        case T.kBigInt: return this.readBigInt();
        case T.kUtf8String: return this.readUtf8String();
        case T.kOneByteString: return this.readOneByteString();
        case T.kTwoByteString: return this.readTwoByteString();
        case T.kObjectReference: {
          const id = this.readVarint();
          if (id === FAIL || !(id in this.ids)) return FAIL;
          return this.ids[id];
        }
        case T.kBeginJSObject: return this.readJSObject();
        case T.kBeginSparseJSArray: return this.readSparseArray();
        case T.kBeginDenseJSArray: return this.readDenseArray();
        case T.kDate: {
          const time = this.readDouble();
          if (time === FAIL) return FAIL;
          const date = new Date(time);
          this.addObject(this.nextId++, date);
          return date;
        }
        case T.kTrueObject: case T.kFalseObject: case T.kNumberObject: case T.kBigIntObject: case T.kStringObject:
          return this.readPrimitiveWrapper(tag);
        case T.kRegExp: return this.readRegExp();
        case T.kBeginJSMap: return this.readMap();
        case T.kBeginJSSet: return this.readSet();
        case T.kArrayBuffer: return this.readArrayBuffer(false, false);
        case T.kResizableArrayBuffer: return this.readArrayBuffer(true, false);
        case T.kImmutableArrayBuffer: return this.readArrayBuffer(false, true);
        case T.kArrayBufferTransfer: {
          const id = this.nextId++;
          const transferId = this.readVarint();
          if (transferId === FAIL || this.transfers === undefined || !this.transfers.has(transferId)) return FAIL;
          const buffer = this.transfers.get(transferId);
          this.addObject(id, buffer);
          return buffer;
        }
        case T.kSharedArrayBuffer: {
          this.nextId++;
          if (this.readVarint() === FAIL) return FAIL;
          // Node's delegate has no GetSharedArrayBufferFromId: the default throws.
          throw deserializationError();
        }
        case T.kError: return this.readError();
        case T.kWasmModuleTransfer: {
          if (this.readVarint() === FAIL) return FAIL;
          throw deserializationError();
        }
        case T.kWasmMemoryTransfer: {
          this.nextId++;
          if (this.readZigZag() === FAIL || this.position >= this.end || this.bytes[this.position++] > 1) return FAIL;
          const buffer = this.readObject();
          if (buffer === FAIL || !isSharedArrayBuffer(buffer)) return FAIL;
          // No WebAssembly.Memory here.
          return FAIL;
        }
        case T.kHostObject: return this.readHostObject();
        case T.kSharedObject:
          if (this.version >= 15) {
            if (this.readVarint() === FAIL) return FAIL;
            // Node's delegate has no shared value conveyor.
            throw deserializationError();
          }
        // falls through
        default:
          // Before version 13, every unknown tag was the host's.
          if (this.version < 13) {
            this.position--;
            return this.readHostObject();
          }
          return FAIL;
      }
    }
    readString() {
      if (this.version < 12) return this.readUtf8String();
      const value = this.readObject();
      return typeof value === 'string' ? value : FAIL;
    }
    readBigInt() {
      const bitfield = this.readVarint();
      if (bitfield === FAIL) return FAIL;
      const byteLength = Math.floor(bitfield / 2) % 2 ** 30;
      const at = this.readRawBytes(byteLength);
      if (at === FAIL) return FAIL;
      // There is no -0n (BigInt::FromSerializedDigits).
      if (byteLength === 0 && (bitfield & 1)) return FAIL;
      let value = 0n;
      for (let i = byteLength - 1; i >= 0; i--) value = (value << 8n) | BigInt(this.bytes[at + i]);
      return bitfield & 1 ? -value : value;
    }
    readUtf8String() {
      const length = this.readVarint();
      if (length === FAIL) return FAIL;
      const at = this.readRawBytes(length);
      if (at === FAIL) return FAIL;
      return decodeUTF8(this.bytes.subarray(at, at + length), true, false);
    }
    readOneByteString() {
      const length = this.readVarint();
      if (length === FAIL) return FAIL;
      const at = this.readRawBytes(length);
      if (at === FAIL) return FAIL;
      let out = '';
      for (let i = 0; i < length; i += 8192) {
        out += String.fromCharCode.apply(null, this.bytes.subarray(at + i, at + Math.min(length, i + 8192)));
      }
      return out;
    }
    readTwoByteString() {
      const byteLength = this.readVarint();
      if (byteLength === FAIL || byteLength % 2 !== 0) return FAIL;
      const at = this.readRawBytes(byteLength);
      if (at === FAIL) return FAIL;
      const units = [];
      let out = '';
      for (let i = 0; i < byteLength; i += 2) {
        ArrayPrototypePush(units, this.view.getUint16(at + i, true));
        if (units.length === 8192) {
          out += String.fromCharCode.apply(null, units);
          units.length = 0;
        }
      }
      return out + String.fromCharCode.apply(null, units);
    }
    // ReadJSObjectProperties: key and value pairs until `endTag`, each a
    // new own property.
    readProperties(object, endTag) {
      let count = 0;
      for (;;) {
        const tag = this.peekTag();
        if (tag === undefined) return FAIL;
        if (tag === endTag) {
          this.consumeTag();
          return count;
        }
        const key = this.readObject();
        if (key === FAIL || (typeof key !== 'string' && typeof key !== 'number')) return FAIL;
        const value = this.readObject();
        if (value === FAIL) return FAIL;
        if (ObjectPrototypeHasOwnProperty(object, key)) return FAIL;
        ObjectDefineProperty(object, key, { value, writable: true, enumerable: true, configurable: true });
        count++;
      }
    }
    readJSObject() {
      const object = {};
      this.addObject(this.nextId++, object);
      const count = this.readProperties(object, T.kEndJSObject);
      if (count === FAIL) return FAIL;
      const expected = this.readVarint();
      if (expected === FAIL || expected !== count) return FAIL;
      return object;
    }
    readSparseArray() {
      const length = this.readVarint();
      if (length === FAIL) return FAIL;
      const array = [];
      holeyArrays.add(array);
      array.length = length;
      this.addObject(this.nextId++, array);
      const count = this.readProperties(array, T.kEndSparseJSArray);
      if (count === FAIL) return FAIL;
      const expected = this.readVarint();
      const expectedLength = this.readVarint();
      if (expected === FAIL || expectedLength === FAIL || expected !== count || expectedLength !== length) return FAIL;
      return array;
    }
    readDenseArray() {
      const length = this.readVarint();
      if (length === FAIL || length > kMaxFixedArrayLength || length > this.end - this.position) return FAIL;
      const array = new Array(length);
      holeyArrays.add(array);
      this.addObject(this.nextId++, array);
      for (let i = 0; i < length; i++) {
        if (this.peekTag() === T.kTheHole) {
          this.consumeTag();
          continue;
        }
        const element = this.readObject();
        if (element === FAIL) return FAIL;
        // Before version 11, undefined was the hole.
        if (this.version < 11 && element === undefined) continue;
        array[i] = element;
      }
      const count = this.readProperties(array, T.kEndDenseJSArray);
      if (count === FAIL) return FAIL;
      const expected = this.readVarint();
      const expectedLength = this.readVarint();
      if (expected === FAIL || expectedLength === FAIL || expected !== count || expectedLength !== length) return FAIL;
      return array;
    }
    readPrimitiveWrapper(tag) {
      const id = this.nextId++;
      let value;
      switch (tag) {
        case T.kTrueObject: value = Object(true); break;
        case T.kFalseObject: value = Object(false); break;
        case T.kNumberObject: {
          const number = this.readDouble();
          if (number === FAIL) return FAIL;
          value = Object(number);
          break;
        }
        case T.kBigIntObject: {
          const bigint = this.readBigInt();
          if (bigint === FAIL) return FAIL;
          value = Object(bigint);
          break;
        }
        default: {
          const string = this.readString();
          if (string === FAIL) return FAIL;
          value = Object(string);
          break;
        }
      }
      this.addObject(id, value);
      return value;
    }
    readRegExp() {
      const id = this.nextId++;
      const pattern = this.readString();
      if (pattern === FAIL) return FAIL;
      const raw = this.readVarint();
      if (raw === FAIL) return FAIL;
      // Only valid flags; never the experimental linear engine's; not u
      // with v (RegExp::VerifyFlags).
      if (raw >= 2 ** kRegExpFlagCount || (raw & kRegExpLinear) || ((raw & 16) && (raw & 256))) return FAIL;
      let flags = '';
      for (const [, letter, bit] of regExpFlags) if (raw & bit) flags += letter;
      // An invalid pattern throws its SyntaxError, as JSRegExp::New does.
      const regexp = new RegExp(pattern, flags);
      this.addObject(id, regexp);
      return regexp;
    }
    readMap() {
      const map = new Map();
      this.addObject(this.nextId++, map);
      let length = 0;
      for (;;) {
        const tag = this.peekTag();
        if (tag === undefined) return FAIL;
        if (tag === T.kEndJSMap) {
          this.consumeTag();
          break;
        }
        const key = this.readObject();
        if (key === FAIL) return FAIL;
        const value = this.readObject();
        if (value === FAIL) return FAIL;
        MapPrototypeSet(map, key, value);
        length += 2;
      }
      const expected = this.readVarint();
      if (expected === FAIL || expected !== length) return FAIL;
      return map;
    }
    readSet() {
      const set = new Set();
      this.addObject(this.nextId++, set);
      let length = 0;
      for (;;) {
        const tag = this.peekTag();
        if (tag === undefined) return FAIL;
        if (tag === T.kEndJSSet) {
          this.consumeTag();
          break;
        }
        const value = this.readObject();
        if (value === FAIL) return FAIL;
        SetPrototypeAdd(set, value);
        length++;
      }
      const expected = this.readVarint();
      if (expected === FAIL || expected !== length) return FAIL;
      return set;
    }
    readArrayBuffer(resizable, immutable) {
      const id = this.nextId++;
      const byteLength = this.readVarint();
      if (byteLength === FAIL) return FAIL;
      let maxByteLength = byteLength;
      if (resizable) {
        maxByteLength = this.readVarint();
        if (maxByteLength === FAIL || byteLength > maxByteLength) return FAIL;
      }
      if (byteLength > this.end - this.position) return FAIL;
      let buffer = resizable ? new ArrayBuffer(byteLength, { maxByteLength }) : new ArrayBuffer(byteLength);
      new Uint8Array(buffer).set(this.bytes.subarray(this.position, this.position + byteLength));
      if (immutable && transferToImmutable) buffer = FunctionPrototypeCall(transferToImmutable, buffer);
      this.position += byteLength;
      this.addObject(id, buffer);
      return buffer;
    }
    readView(buffer) {
      const bufferByteLength = ArrayBufferPrototypeGetByteLength(buffer);
      const tag = this.readVarint(8);
      if (tag === FAIL) return FAIL;
      const byteOffset = this.readVarint();
      if (byteOffset === FAIL) return FAIL;
      const byteLength = this.readVarint();
      if (byteLength === FAIL || byteOffset > bufferByteLength || byteLength > bufferByteLength - byteOffset) return FAIL;
      let flags = 0;
      if (this.version >= 14 || this.version13Broken) {
        flags = this.readVarint();
        if (flags === FAIL) return FAIL;
      }
      const id = this.nextId++;
      const lengthTracking = (flags & 1) !== 0;
      const backedByRab = (flags & 2) !== 0;
      // ValidateJSArrayBufferViewFlags.
      const resizable = ArrayBufferPrototypeGetResizable(buffer);
      if ((backedByRab || lengthTracking) && !resizable) return FAIL;
      if (resizable && !backedByRab) return FAIL;
      let view;
      if (tag === 0x3F) {
        view = lengthTracking ? new DataView(buffer, byteOffset) : new DataView(buffer, byteOffset, byteLength);
      } else {
        const type = viewTypes.get(tag);
        if (type === undefined) return FAIL;
        const [Ctor, size] = type;
        if (byteOffset % size !== 0 || byteLength % size !== 0) return FAIL;
        view = lengthTracking ? new Ctor(buffer, byteOffset) : new Ctor(buffer, byteOffset, byteLength / size);
      }
      this.addObject(id, view);
      return view;
    }
    readError() {
      const id = this.nextId++;
      let tag = this.readVarint(8);
      if (tag === FAIL) return FAIL;
      let Ctor = errorConstructors.get(tag);
      if (Ctor !== undefined) {
        tag = this.readVarint(8);
        if (tag === FAIL) return FAIL;
      } else {
        Ctor = Error;
      }
      let message;
      if (tag === E.kMessage) {
        message = this.readString();
        if (message === FAIL) return FAIL;
        tag = this.readVarint(8);
        if (tag === FAIL) return FAIL;
      }
      let stack;
      if (tag === E.kStack) {
        stack = this.readString();
        if (stack === FAIL) return FAIL;
        tag = this.readVarint(8);
        if (tag === FAIL) return FAIL;
      }
      const error = new Ctor();
      ObjectDefineProperty(error, 'stack', { value: stack, writable: true, enumerable: false, configurable: true });
      if (message !== undefined) {
        ObjectDefineProperty(error, 'message', { value: message, writable: true, enumerable: false, configurable: true });
      }
      this.addObject(id, error);
      if (tag === E.kCause) {
        const cause = this.readObject();
        if (cause === FAIL) return FAIL;
        ObjectDefineProperty(error, 'cause', { value: cause, writable: true, enumerable: false, configurable: true });
        tag = this.readVarint(8);
        if (tag === FAIL) return FAIL;
      }
      return tag === E.kEnd ? error : FAIL;
    }
    readHostObject() {
      const id = this.nextId++;
      const read = this.holder._readHostObject;
      // The delegate's default: ValueDeserializer::Delegate::ReadHostObject.
      if (typeof read !== 'function') throw deserializationError();
      const object = FunctionPrototypeCall(read, this.holder);
      if (!isObject(object)) throw new TypeError('readHostObject must return an object');
      this.addObject(id, object);
      return object;
    }
    // ReadObjectUsingEntireBufferForLegacyFormat: version 0 data, a stack
    // of values that end tags gather into objects and sparse arrays.
    readLegacy() {
      const stack = [];
      const gather = (object, count) => {
        const begin = stack.length - 2 * count;
        for (let i = begin; i < stack.length; i += 2) {
          const key = stack[i];
          if (typeof key !== 'string' && typeof key !== 'number') throw deserializationError();
          if (ObjectPrototypeHasOwnProperty(object, key)) throw deserializationError();
          ObjectDefineProperty(object, key, { value: stack[i + 1], writable: true, enumerable: true, configurable: true });
        }
        stack.length = begin;
      };
      while (this.position < this.end) {
        const tag = this.peekTag();
        if (tag === undefined) break;
        let object;
        if (tag === T.kEndJSObject) {
          this.consumeTag();
          const count = this.readVarint();
          if (count === FAIL || Math.floor(stack.length / 2) < count) throw deserializationError();
          object = {};
          gather(object, count);
        } else if (tag === T.kEndSparseJSArray) {
          this.consumeTag();
          const count = this.readVarint();
          const length = this.readVarint();
          if (count === FAIL || length === FAIL || Math.floor(stack.length / 2) < count) throw deserializationError();
          object = [];
          object.length = length;
          gather(object, count);
        } else if (tag === T.kEndDenseJSArray) {
          throw deserializationError();
        } else {
          object = this.readObject();
          if (object === FAIL) throw deserializationError();
        }
        ArrayPrototypePush(stack, object);
      }
      this.position = this.end;
      if (stack.length !== 1) throw deserializationError();
      return stack[0];
    }
  }

  function Deserializer(buffer) {
    if (new.target === undefined) {
      throw codeError(TypeError, 'ERR_CONSTRUCT_CALL_REQUIRED', "Class constructor Deserializer cannot be invoked without 'new'");
    }
    if (!ArrayBufferIsView(buffer)) {
      throw codeError(TypeError, 'ERR_INVALID_ARG_TYPE', 'buffer must be a TypedArray or a DataView');
    }
    const bytes = new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength);
    deserializers.set(this, new ValueDeserializer(this, bytes));
    this.buffer = buffer;
  }
  const deserializerMethods = {
    readHeader() {
      const d = deserializers.get(this);
      if (d === undefined) return undefined;
      d.readHeader();
      // Node's deserializer does not support the legacy wire format.
      if (d.version < 13) throw versionError();
      return true;
    },
    readValue() {
      return deserializers.get(this)?.readValue();
    },
    getWireFormatVersion() {
      return deserializers.get(this)?.version;
    },
    transferArrayBuffer(...args) {
      const d = deserializers.get(this);
      if (d === undefined) return;
      const id = args[0] >>> 0;
      if (!isArrayBuffer(args[1]) && !isSharedArrayBuffer(args[1])) {
        throw codeError(TypeError, 'ERR_INVALID_ARG_TYPE', 'arrayBuffer must be an ArrayBuffer or SharedArrayBuffer');
      }
      d.transfers ??= new SafeMap();
      d.transfers.set(id, args[1]);
    },
    readUint32() {
      const d = deserializers.get(this);
      if (d === undefined) return undefined;
      const value = d.readVarint();
      if (value === FAIL) throw new Error('ReadUint32() failed');
      return value;
    },
    readUint64() {
      const d = deserializers.get(this);
      if (d === undefined) return undefined;
      const value = d.readVarint64();
      if (value === FAIL) throw new Error('ReadUint64() failed');
      return [Number(value >> 32n), Number(value & 0xFFFFFFFFn)];
    },
    readDouble() {
      const d = deserializers.get(this);
      if (d === undefined) return undefined;
      const value = d.readDouble();
      if (value === FAIL) throw new Error('ReadDouble() failed');
      return value;
    },
    _readRawBytes(...args) {
      const d = deserializers.get(this);
      if (d === undefined) return undefined;
      // IntegerValue, then a size_t: a negative length is huge.
      let length = Math.trunc(toNumber(args[0]));
      if (length !== length) length = 0;
      const at = length < 0 ? FAIL : d.readRawBytes(length);
      if (at === FAIL) throw new Error('ReadRawBytes() failed');
      return at;
    },
  };

  // FunctionTemplate methods: enumerable, length 0; a read-only prototype.
  const install = (Ctor, methods) => {
    for (const name of ObjectKeys(methods)) {
      const method = methods[name];
      ObjectDefineProperty(method, 'length', { value: 0 });
      Ctor.prototype[name] = method;
    }
    ObjectDefineProperty(Ctor, 'prototype', { writable: false });
  };
  install(Serializer, serializerMethods);
  install(Deserializer, deserializerMethods);
  return { Serializer, Deserializer };
});
