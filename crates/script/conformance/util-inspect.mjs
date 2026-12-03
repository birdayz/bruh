// util.inspect where it relies on what only the engine knows: promise state,
// proxy targets, collection and iterator entries, constructor names, own
// non-index keys. No errors: their stacks are formatted elsewhere.
import util from 'node:util';
const i = (value, options) => util.inspect(value, options);
const map = new Map([[1, 'a'], [2, { b: 2 }], [3, 'c']]);
const advanced = map.entries();
advanced.next();
const done = map.keys();
for (const _ of done);
const set = new Set(['x', 'y']);
const key = { k: 1 };
// One entry each: V8 lists weak entries in identity-hash order.
const weakMap = new WeakMap([[key, 'held']]);
const weakSet = new WeakSet([key]);
console.log(i(map), i(advanced), i(done), i(map.values()), i(set.entries()), i(set.values()));
console.log(i(weakMap), i(weakMap, { showHidden: true }), i(weakSet, { showHidden: true }));
const mutated = new Map([[1, 1], [2, 2], [3, 3]]);
const live = mutated.entries();
live.next();
mutated.delete(2);
mutated.set(4, 4);
console.log(i(live));
const rejected = Promise.reject(new RangeError('no'));
rejected.catch(() => {});
console.log(i(Promise.resolve({ v: 1 })), i(new Promise(() => {})), i(Promise.reject(7).catch(() => {}) && Promise.resolve(8)));
console.log(i([Promise.resolve(1), new Promise(() => {})], { depth: 0 }));
const target = { t: 1 };
const handler = { get: () => 5 };
const revocable = Proxy.revocable({}, {});
revocable.revoke();
console.log(i(new Proxy(target, handler)), i(new Proxy(target, handler), { showProxy: true }));
console.log(i(new Proxy(function named() {}, {})), i(new Proxy([1, 2], {})), i(revocable.proxy), i(revocable.proxy, { showProxy: true }));
class Foo {}
class Bar extends Map {}
function Legacy() {}
function A() {}
function B() {}
B.prototype = new A();
B.prototype.constructor = B;
console.log(i(new Foo()), i(new Bar([[1, 2]])), i(new Legacy()), i(new B()), i(B.prototype), i(new (class {})()));
console.log(i(Object.create(null)), i(Object.setPrototypeOf(new Map([[1, 2]]), null)), i(Object.setPrototypeOf([1, 2], null)));
console.log(i(Object.create(Object.create(null))), i(Object.create(new Proxy({}, {}))), i(Object.setPrototypeOf(function g() {}, null)));
console.log(i({ [Symbol.toStringTag]: 'Tagged', a: 1 }), i(new (class T { get [Symbol.toStringTag]() { return 'X'; } })()));
console.log(i(Object.setPrototypeOf(new Set([1]), null)), i(Object.setPrototypeOf(new Number(3), null)), i(Object.setPrototypeOf(/r/g, null)));
const array = [1, 2, , 4];
array.extra = 'e';
array[-1] = 'neg';
array['4294967295'] = 'big';
Object.defineProperty(array, 'hidden', { value: 'h', enumerable: false });
console.log(i(array), i(array, { showHidden: true }));
const typed = new Uint8Array(3);
typed.tag = 't';
console.log(i(typed), i(Object.assign(new String('ab'), { x: 1 })), i(new String('ab'), { showHidden: true }));
console.log(i((function () { return arguments; })(1, 'a')), i([new Number(1), new Boolean(false), Object(Symbol('s')), Object(2n)]));
console.log(i([function named() {}, () => {}, async function af() {}, function* gf() {}, async function* agf() {}, class K {}]));
console.log(i([(function* () {})(), (async function* () {})(), new WeakRef(key), new Date(0), /a+/gi]));
console.log(i({ get a() { return 1; }, set b(v) {}, get c() { return 2; }, set c(v) {} }, { getters: true }));
console.log(i(new ArrayBuffer(0)), i(new DataView(new ArrayBuffer(0))), i(new SharedArrayBuffer(0)));
console.log(i(new Map([[{ a: 1 }, new Set([[1, 2]])]]), { depth: 0 }), i({ a: { b: { c: {} } } }, { compact: false }));
console.log(util.format('%o', { a: [1, { b: new Map([[1, 2]]) }] }));
