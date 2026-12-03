// What the engine itself throws: the messages Node's tests and scripts
// written for Node compare against.
const show = (label, fn) => {
  try {
    fn();
    console.log(label, 'no error');
  } catch (error) {
    console.log(label, `${error.name}: ${error.message}`);
  }
};
const nil = null;
const undef = undefined;
const obj = { a: { b: null }, num: 1 };
const sym = Symbol('s');

// Property access on null and undefined.
show('read null', () => nil.x);
show('read undefined', () => undef.x);
show('read nested', () => obj.a.b.c);
show('read computed', () => nil[0]);
show('read symbol', () => nil[sym]);
show('write null', () => { nil.x = 1; });
show('write undefined', () => { undef.x = 1; });
show('destructure null', () => { const { x } = nil; return x; });
show('destructure undefined', () => { const [x] = undef; return x; });

// Calls.
show('call undefined var', () => undef());
show('call number', () => obj.num());
show('call missing method', () => obj.missing());
show('call nested missing', () => obj.a.missing());
show('call computed', () => obj['missing']());
show('call result', () => (() => 1)()());
show('new non-constructor', () => new obj.num());
show('new arrow', () => { const f = () => {}; return new f(); });
show('class without new', () => { class K {} return K(); });

// Names.
show('undefined name', () => notDefinedAnywhere);
show('tdz', () => { later; let later = 1; });
show('assign const', () => { const c = 1; c = 2; });

// Iteration and spread.
show('iterate number', () => { for (const x of 5) return x; });
show('iterate object', () => [...{}]);
show('spread undefined', () => Math.max(...undef));
show('destructure number', () => { const [a] = 1; return a; });

// Conversions.
show('symbol to string', () => `${sym}`);
show('symbol concat', () => 'a' + sym);
show('symbol to number', () => +sym);
show('bigint mix', () => 1n + 1);
show('bigint to number', () => +1n);
show('bigint from float', () => BigInt(1.5));
show('null to object', () => Object.keys(nil));
show('undefined to object', () => Object.entries(undef));

// Ranges.
show('array length', () => new Array(-1));
show('array length set', () => { [].length = -1; });
show('string repeat', () => 'a'.repeat(-1));
show('to fixed', () => (1).toFixed(101));
show('to precision', () => (1).toPrecision(0));
show('to string radix', () => (1).toString(1));
show('invalid date', () => new Date(NaN).toISOString());
show('normalize', () => 'a'.normalize('x'));
show('code point', () => String.fromCodePoint(-1));
show('typed array length', () => new Uint8Array(-1));
show('array buffer length', () => new ArrayBuffer(-1));
show('stack overflow', () => { const f = () => f(); f(); });

// Objects.
show('frozen write', () => { 'use strict'; Object.freeze(obj.a).b = 1; });
show('define on frozen', () => Object.defineProperty(Object.freeze({}), 'x', { value: 1 }));
show('redefine', () => { const o = {}; Object.defineProperty(o, 'x', { value: 1 }); Object.defineProperty(o, 'x', { value: 2 }); });
show('delete non-configurable', () => { 'use strict'; delete Object.prototype; });
show('getter only', () => { 'use strict'; const o = { get x() { return 1; } }; o.x = 2; });
show('prototype cycle', () => { const a = {}; Object.setPrototypeOf(Object.prototype, a); });
show('instanceof non-callable', () => ({}) instanceof obj);
show('in non-object', () => 'x' in 1);
show('reduce empty', () => [].reduce((a, b) => a + b));
show('json bigint', () => JSON.stringify({ n: 1n }));
show('json parse', () => JSON.parse('{x'));
show('json parse end', () => JSON.parse(''));
show('private field', () => { class P { #x; static get(o) { return o.#x; } } return P.get({}); });
show('super before this', () => { class B {} class D extends B { constructor() { this.x = 1; super(); } } return new D(); });
show('incompatible receiver', () => Map.prototype.get.call({}, 1));
show('promise resolver', () => new Promise(1));
show('weakmap key', () => new WeakMap().set(1, 1));
show('proxy revoked', () => { const p = Proxy.revocable({}, {}); p.revoke(); return p.proxy.x; });
show('detached', () => { const b = new ArrayBuffer(8); structuredClone(b, { transfer: [b] }); return new Uint8Array(b); });
show('uri', () => decodeURIComponent('%'));
