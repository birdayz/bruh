// util.types: V8's Value::Is* decide by what the engine made a value as, never
// by its prototype chain or Symbol.toStringTag.
import types from 'node:util/types';
const key = {};
const values = {
  object: {},
  array: [],
  map: new Map(),
  set: new Set(),
  mapIterator: new Map().keys(),
  setIterator: new Set().values(),
  weakMap: new WeakMap(),
  weakSet: new WeakSet([key]),
  promise: Promise.resolve(),
  proxy: new Proxy({}, {}),
  proxyOfMap: new Proxy(new Map(), {}),
  error: new Error(),
  typeError: new TypeError(),
  errorSubclass: new (class extends Error {})(),
  fakeError: Object.create(Error.prototype),
  date: new Date(0),
  fakeDate: Object.create(Date.prototype),
  regexp: /x/,
  fakeRegexp: Object.create(RegExp.prototype),
  mapSubclass: new (class extends Map {})(),
  fakeMap: Object.create(Map.prototype),
  fakePromise: Object.create(Promise.prototype),
  thenable: { then() {} },
  taggedMap: { [Symbol.toStringTag]: 'Map' },
  numberObject: new Number(1),
  stringObject: new String(''),
  booleanObject: new Boolean(false),
  symbolObject: Object(Symbol('s')),
  bigintObject: Object(1n),
  arrayBuffer: new ArrayBuffer(1),
  sharedArrayBuffer: new SharedArrayBuffer(1),
  uint8Array: new Uint8Array(1),
  float64Array: new Float64Array(1),
  dataView: new DataView(new ArrayBuffer(1)),
  arguments: (function () { return arguments; })(),
  strictArguments: (function () { 'use strict'; return arguments; })(),
  function: function () {},
  arrow: () => {},
  asyncFunction: async () => {},
  asyncMethod: { async m() {} }.m,
  boundAsync: (async () => {}).bind(null),
  generatorFunction: function* () {},
  asyncGeneratorFunction: async function* () {},
  generator: (function* () {})(),
  asyncGenerator: (async function* () {})(),
  class: class {},
  null: null,
  number: 1,
  string: 'x',
};
const names = Object.keys(types).sort();
console.log(names.join(' '));
for (const [label, value] of Object.entries(values)) {
  const yes = names.filter((name) => types[name](value));
  console.log(`${label}: ${yes.join(' ')}`);
}
