// util.isDeepStrictEqual and assert's deep comparisons, which decide by the
// util/types predicates and the util binding's key lists.
import util from 'node:util';
import assert from 'node:assert';
class Foo {}
const cases = [
  [{ a: [1, { b: 2 }] }, { a: [1, { b: 2 }] }],
  [new Map([[1, { x: 1 }]]), new Map([[1, { x: 1 }]])],
  [new Map([[1, 2]]), new Map([[1, 3]])],
  [new Set([{ a: 1 }, 2]), new Set([2, { a: 1 }])],
  [[1, 2], [1, '2']],
  [new Number(1), new Number(2)],
  [new String('a'), 'a'],
  [Object(1n), Object(1n)],
  [Object(Symbol.for('x')), Object(Symbol.for('x'))],
  [new Date(1), new Date(1)],
  [new Date(1), new Date(2)],
  [/a/g, /a/g],
  [/a/g, /a/i],
  [Object.create(null), {}],
  [[1, , 3], [1, undefined, 3]],
  [new Uint8Array([1]), new Uint8Array([1])],
  [new Uint8Array([1]), new Int8Array([1])],
  [NaN, NaN],
  [-0, 0],
  [{ [Symbol.for('a')]: 1 }, { [Symbol.for('a')]: 1 }],
  [{ [Symbol.for('a')]: 1 }, { [Symbol.for('a')]: 2 }],
  [new WeakMap(), new WeakMap()],
  [Promise.resolve(), Promise.resolve()],
  [(function () { return arguments; })(1), [1]],
  [new Foo(), {}],
  [Object.assign([1], { x: 1 }), Object.assign([1], { x: 1 })],
  [Object.assign([1], { x: 1 }), [1]],
  [new ArrayBuffer(2), new ArrayBuffer(2)],
  [new Proxy({ a: 1 }, {}), { a: 1 }],
];
console.log(cases.map(([a, b]) => (util.isDeepStrictEqual(a, b) ? 1 : 0)).join(''));
console.log(cases.map(([a, b]) => {
  try {
    assert.deepEqual(a, b);
    return 1;
  } catch {
    return 0;
  }
}).join(''));
try {
  assert.deepStrictEqual({ a: 1, m: new Map([[1, 2]]) }, { a: 1, m: new Map([[1, 3]]) });
} catch (error) {
  console.log(error.code, error.message);
}
