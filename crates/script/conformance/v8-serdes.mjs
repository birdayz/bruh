// node:v8's Serializer and Deserializer over internalBinding('serdes'): V8's
// wire format byte for byte, both directions, and the delegate hooks.
import v8 from 'node:v8';
import { inspect } from 'node:util';

const hex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
const raw = (value) => {
  const s = new v8.Serializer();
  s.writeHeader();
  s.writeValue(value);
  return hex(s.releaseBuffer());
};
const deserialize = (text) => v8.deserialize(Buffer.from(text, 'hex'));
const attempt = (label, f) => {
  try {
    console.log(label, f());
  } catch (e) {
    console.log(label, 'throws', e.constructor.name, e.code, e.message);
  }
};
const withStack = (error, stack) => {
  Object.defineProperty(error, 'stack', { value: stack, writable: true, configurable: true });
  return error;
};

const values = {
  int: 1, int2: 2 ** 31, neg: -1, negzero: -0, half: 0.5, smimax: 2 ** 31 - 1, smimin: -(2 ** 31), nan: NaN, inf: -Infinity,
  str: 'abc', latin1: 'é', twobyte: 'ä€', empty: '', padded: 'x'.repeat(20) + '€',
  big: 123n, bigneg: -1n, big64: 2n ** 64n, big0: 0n, bighuge: -(3n ** 100n),
  obj: { a: 1, b: 'x' }, objindex: { 1: 'a', b: 2, 0: 'z' }, objbigindex: { 4294967294: 1, 4294967295: 2, 2147483648: 3, '01': 4, '-1': 5 },
  arr: [1, 2, 3], arrdouble: [1, 1.5], arrmixed: [1, 'a', 1.5], holey: [1, , 3], newarray: new Array(3), empty_arr: [],
  arrprops: Object.assign([1, 2], { x: 1 }), frozen: Object.freeze([1, 2]),
  accessor: Object.defineProperty([1, 2], 0, { get() { return 9; }, enumerable: true }),
  date: new Date(0), baddate: new Date(NaN), regexp: /a+/gimsuy, unicodesets: /x/v, indices: /x/d, escaped: new RegExp('a/b\n'),
  wrappers: [new Boolean(true), new Boolean(false), new Number(3), new String('ab'), new String('€'), Object(5n)],
  map: new Map([[1, 'a'], [{}, [2]]]), set: new Set(['x', 1]),
  buffer: new ArrayBuffer(3), u8: new Uint8Array([1, 2]), dataview: new DataView(new ArrayBuffer(4), 1, 2),
  i16: new Int16Array([1, -1]), f64: new Float64Array([0.5]), b64: new BigInt64Array([-1n]), u8c: new Uint8ClampedArray(2),
  subarray: new Uint8Array([1, 2, 3, 4]).subarray(1, 3), f16: new Float16Array([1.5]),
  resizable: new ArrayBuffer(2, { maxByteLength: 8 }), tracking: new Uint8Array(new ArrayBuffer(4, { maxByteLength: 8 })),
  fixed: new Uint8Array(new ArrayBuffer(4, { maxByteLength: 8 }), 0, 4),
  error: withStack(new TypeError('m'), 'S'), cause: withStack(new Error('x', { cause: 5 }), 'st'),
  named: withStack(Object.assign(new Error('a'), { name: 'Foo' }), 's'), nostack: withStack(new SyntaxError(), undefined),
  cycle: (() => { const o = {}; o.self = o; return o; })(), repeated: (() => { const o = {}; return [o, o]; })(),
  nested: { a: [1, { b: null }], c: undefined, d: true, e: false },
  skipped: { [Symbol('x')]: 1, k: 2, get g() { return 7; } }, inherited: Object.create({ inherited: 1 }),
  nonenum: Object.defineProperty({ a: 1 }, 'b', { value: 2 }), protokey: JSON.parse('{"__proto__": 1}'),
  sameview: (() => { const u = new Uint8Array([1]); return [u, u]; })(), bufferthenview: (() => { const u = new Uint8Array([1]); return [u.buffer, u]; })(),
  instance: new (class A { constructor() { this.x = 1; } })(), submap: new (class M extends Map {})([[1, 2]]),
};
for (const [name, value] of Object.entries(values)) {
  attempt(name, () => {
    const r = raw(value);
    const d = hex(v8.serialize(value));
    return r === d ? r : `${r} default ${d}`;
  });
}
const refused = {
  arrow: () => 1, symbol: Symbol('q'), weakmap: new WeakMap(), promise: Promise.resolve(), proxy: new Proxy({}, {}),
  shared: new SharedArrayBuffer(2), named: function named() {}, symbolobject: Object(Symbol('s')),
  args: (function () { return arguments; })(1), global: globalThis, nested: { a: [new WeakSet()] },
};
for (const [name, value] of Object.entries(refused)) {
  // A function is shown by its source, which the TypeScript transpile may
  // have reformatted.
  attempt(`refused ${name}`, () => {
    try {
      return raw(value);
    } catch (e) {
      const source = typeof value === 'function' ? Function.prototype.toString.call(value) : '\0';
      throw Object.assign(e, { message: e.message.replace(source, '<source>') });
    }
  });
}
attempt('detached', () => { const ab = new ArrayBuffer(2); ab.transfer(); return raw(ab); });

const show = (value) => inspect(value, { depth: 5 });
attempt('roundtrip', () => show(v8.deserialize(v8.serialize({
  a: [1, { b: 'x' }], c: new Date(5), d: /x/g, e: new Map([[1, new Set([2])]]), f: Object(1n), g: new String('s'),
  h: [1, , 3], i: 2n ** 70n, j: -(2n ** 70n), k: '€', l: undefined, m: null, n: -0,
  o: new Uint16Array([1, 2]), p: Buffer.from('hi'), q: new DataView(new ArrayBuffer(2)), r: new Float32Array([0.5]),
}))));
attempt('roundtrip again', () => hex(v8.serialize(v8.deserialize(v8.serialize([[1, 2], { a: [3] }])))));
attempt('error', () => {
  const e = v8.deserialize(v8.serialize(withStack(new TypeError('m'), 'S')));
  return [e instanceof TypeError, e.message, e.stack, Object.getOwnPropertyNames(e).join()].join('|');
});
attempt('error without stack', () => {
  const e = deserialize('ff0f72546d22016d2e');
  return [e.stack, Object.getOwnPropertyNames(e).join(), e.message, e instanceof TypeError].join('|');
});
attempt('error cause', () => {
  const e = v8.deserialize(v8.serialize(withStack(new Error('x', { cause: { a: 1 } }), 's')));
  return JSON.stringify([e.cause, Object.getOwnPropertyDescriptor(e, 'cause')]);
});
attempt('cycle', () => {
  const o = { a: [] };
  o.a.push(o);
  o.self = o;
  const r = v8.deserialize(v8.serialize(o));
  return [r.self === r, r.a[0] === r].join();
});
attempt('views', () => {
  const ab = new ArrayBuffer(8);
  const s = new v8.Serializer();
  s.writeHeader();
  s.writeValue([new Uint8Array(ab, 1, 2), new Int32Array(ab, 4, 1), new DataView(ab, 2)]);
  const d = new v8.Deserializer(s.releaseBuffer());
  d.readHeader();
  const r = d.readValue();
  return [show(r), r[0].buffer === r[1].buffer].join('|');
});
attempt('length tracking', () => {
  const s = new v8.Serializer();
  s.writeHeader();
  s.writeValue(new Uint8Array(new ArrayBuffer(4, { maxByteLength: 8 })));
  const d = new v8.Deserializer(s.releaseBuffer());
  d.readHeader();
  const r = d.readValue();
  r.buffer.resize(6);
  return [r.length, r.buffer.maxByteLength].join();
});
attempt('shared', () => {
  const s = new v8.Serializer();
  s._getSharedArrayBufferId = () => 7;
  s.writeHeader();
  s.writeValue(new SharedArrayBuffer(2));
  const b = s.releaseBuffer();
  const d = new v8.Deserializer(b);
  d.readHeader();
  d.transferArrayBuffer(7, new SharedArrayBuffer(2));
  try { d.readValue(); } catch (e) { return `${hex(b)} ${e.message}`; }
});
attempt('transfer', () => {
  const ab = new ArrayBuffer(4);
  const s = new v8.Serializer();
  s.transferArrayBuffer(3, ab);
  s.writeHeader();
  s.writeValue([ab, new Uint8Array(ab, 1, 2)]);
  const b = s.releaseBuffer();
  const d = new v8.Deserializer(b);
  d.readHeader();
  const ab2 = new ArrayBuffer(4);
  d.transferArrayBuffer(3, ab2);
  const v = d.readValue();
  return [hex(b), v[0] === ab2, show(v[1]), v[1].buffer === ab2].join(' ');
});
attempt('raw values', () => {
  const s = new v8.Serializer();
  s.writeUint32(300);
  s.writeUint64(1, 2);
  s.writeUint64(0xffffffff, 0xffffffff);
  s.writeDouble(1.5);
  s.writeRawBytes(Buffer.from('ab'));
  const b = s.releaseBuffer();
  const d = new v8.Deserializer(b);
  return [hex(b), d.readUint32(), d.readUint64(), d.readUint64(), d.readDouble(), hex(d.readRawBytes(2)), d._readRawBytes(0)].join(' ');
});
attempt('ids persist', () => {
  const o = {};
  const s = new v8.Serializer();
  s.writeValue(o);
  s.writeValue(o);
  return hex(s.releaseBuffer());
});
attempt('data clone error hook', () => {
  const s = new v8.Serializer();
  s._getDataCloneError = function (message) { return { message, self: this === s }; };
  try { s.writeValue(Symbol()); } catch (e) { return JSON.stringify(e); }
});
attempt('transfer default', () => {
  const ab = new ArrayBuffer(2);
  const s = new v8.DefaultSerializer();
  s.transferArrayBuffer(0, ab);
  s.writeHeader();
  s.writeValue(ab);
  return hex(s.releaseBuffer());
});
attempt('unserializable host object', () => new v8.DefaultSerializer()._writeHostObject({}));
attempt('shape', () => JSON.stringify([
  v8.Serializer.length, v8.Deserializer.length, Object.keys(v8.Serializer.prototype), Object.keys(v8.Deserializer.prototype),
  Object.getOwnPropertyDescriptor(v8.Serializer, 'prototype').writable, v8.Serializer.prototype.writeValue.length,
  new v8.Serializer().writeValue(1), (() => { const b = Buffer.from('ff0f4902', 'hex'); const d = new v8.Deserializer(b); return [d.buffer === b, Object.keys(d)]; })(),
]));

const reads = {
  'no header': () => new v8.Deserializer(Buffer.from('4902', 'hex')).readValue(),
  'no header readHeader': () => new v8.Deserializer(Buffer.from('4902', 'hex')).readHeader(),
  'version 16': () => new v8.Deserializer(Buffer.from('ff104902', 'hex')).readHeader(),
  'version 13': () => { const d = new v8.Deserializer(Buffer.from('ff0d4902', 'hex')); return [d.readHeader(), d.readValue(), d.getWireFormatVersion()].join(); },
  'version 13 view': () => { const d = new v8.Deserializer(Buffer.from('ff0d420201025642000200', 'hex')); d.readHeader(); return show(d.readValue()); },
  'version 13 broken view': () => { const d = new v8.Deserializer(Buffer.from('ff0d42020102564200020000', 'hex')); d.readHeader(); return show(d.readValue()); },
  truncated: () => deserialize('ff0f6f'),
  'host object without hook': () => deserialize('ff0f5c').constructor,
  'host object not an object': () => { const d = new v8.Deserializer(Buffer.from('ff0f5c', 'hex')); d._readHostObject = () => 1; d.readHeader(); return d.readValue(); },
  'readUint32 past end': () => new v8.Deserializer(Buffer.alloc(0)).readUint32(),
  'readDouble past end': () => new v8.Deserializer(Buffer.alloc(0)).readDouble(),
  'readRawBytes past end': () => new v8.Deserializer(Buffer.alloc(0)).readRawBytes(1),
  'readUint64 past end': () => new v8.Deserializer(Buffer.alloc(0)).readUint64(),
  'Serializer without new': () => v8.Serializer(),
  'Deserializer without new': () => v8.Deserializer(Buffer.alloc(0)),
  'Deserializer of a string': () => new v8.Deserializer('x'),
  'transfer not a buffer': () => new v8.Serializer().transferArrayBuffer(1, {}),
  'deserializer transfer not a buffer': () => new v8.Deserializer(Buffer.alloc(1)).transferArrayBuffer(1, {}),
  'writeRawBytes of a string': () => new v8.Serializer().writeRawBytes('x'),
  'regexp linear flag': () => deserialize('ff0f5222017840'),
  'regexp u and v': () => deserialize('ff0f522201788101'),
  'dense hole': () => { const r = deserialize('ff0f4103490249022d240003'); return [show(r), 1 in r, 2 in r].join(); },
  'duplicate key': () => deserialize('ff0f6f22016149022201614904' + '7b02'),
  'wrong property count': () => deserialize('ff0f6f2201614902' + '7b05'),
  'trailing bytes': () => deserialize('ff0f490249'),
  'legacy object': () => show(new v8.Deserializer(Buffer.from('22016149027b01', 'hex')).readValue()),
  'legacy array': () => show(new v8.Deserializer(Buffer.from('49004902400103', 'hex')).readValue()),
  'legacy utf8': () => new v8.Deserializer(Buffer.from('5303e282ac', 'hex')).readValue(),
  padding: () => deserialize('ff0f000000490a'),
  'verify count': () => deserialize('ff0f3f05490a'),
  uint32: () => deserialize('ff0f55ffffffff0f'),
  'varint overflow': () => deserialize('ff0f49ffffffffff01'),
  'bad reference': () => deserialize('ff0f5e00'),
  'unknown tag': () => deserialize('ff0f01'),
  'odd two-byte length': () => deserialize('ff0f6303616200'),
  'object key': () => deserialize('ff0f6f6f7b0049027b01'),
  'dense array too long': () => deserialize('ff0f41ff01'),
  'view out of bounds': () => deserialize('ff0f42020102564201050000'),
  'view misaligned': () => deserialize('ff0f4204010203045677010200'),
  'host objects': () => show(v8.deserialize(v8.serialize([new Uint16Array([1, 2]), Buffer.from('hi'), new DataView(new ArrayBuffer(2)), new BigUint64Array([5n])]))),
  'date clipped': () => deserialize('ff0f440000000000002e44').getTime(),
  'bigint -0': () => deserialize('ff0f5a01'),
  strings: () => { const s = 'aé€\u{1F600}\uD800'; return v8.deserialize(v8.serialize(s)) === s; },
  numbers: () => [0, -0, 1.5, 2 ** 53, -(2 ** 31), 2 ** 31 - 1, NaN, Infinity].map((n) => Object.is(v8.deserialize(v8.serialize(n)), n)).join(),
};
for (const [name, read] of Object.entries(reads)) attempt(name, read);
