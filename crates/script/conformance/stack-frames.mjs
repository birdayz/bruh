// Locations differ between node and bruh; F stands for one.
const clean = (s) => String(s).split('\n').map((l) => l.replace(/\([^()]*:\d+:\d+\)$/, '(F)').replace(/at [^ ()]+:\d+:\d+$/, 'at F')).join('\n');
const top = (e, n = 3) => clean(e.stack.split('\n').slice(1, 1 + n).join('\n'));
class A { constructor() { this.s = new Error('c'); } meth() { return new Error('m'); } static st() { return new Error('s'); } get g() { return new Error('g'); } }
console.log(top(new A().s, 1)); console.log(top(new A().meth(), 1)); console.log(top(A.st(), 1)); console.log(top(new A().g, 1));
const o = { run() { return new Error('o'); }, alias: null }; o.alias = o.run;
console.log(top(o.run(), 1)); console.log(top(o.alias(), 1));
const anon = { f: function () { return new Error('a'); } }; console.log(top(anon.f(), 1));
const named = { x: function inner() { return new Error('n'); } }; console.log(top(named.x(), 1));
console.log(top([1].map(function cb() { return new Error('m'); })[0], 2));
console.log(top(JSON.parse('1', function rev() { return new Error('j'); }), 2));
new Map([[1, 1]]).forEach(function mf() { console.log(top(new Error('mf'), 2)); });
console.log(top(Reflect.apply(function ra() { return new Error('ra'); }, null, []), 2));
console.log(top(Array.from([1], () => new Error('af'))[0], 2));
new Promise(function ex() { console.log(top(new Error('p'), 2)); });
function deep(n) { return n === 0 ? new Error('d') : deep(n - 1); }
const deepFrames = (e) => e.stack.split('\n').filter((l) => l.includes('at deep ')).length;
Error.stackTraceLimit = 100; console.log(deepFrames(deep(90)), deepFrames(deep(120)));
// Not deeper: bruh's 512 KiB interpreter stack holds about 270 frames.
Error.stackTraceLimit = Infinity; console.log(deepFrames(deep(180)));
Error.stackTraceLimit = 10; console.log(deepFrames(deep(30)));
Error.prepareStackTrace = (e, cs) => cs;
const s = o.run().stack[0]; console.log(s.getTypeName(), s.getMethodName(), s.getFunctionName(), s.isToplevel(), typeof s.getThis());
const sl = new Function('return { f() { return new Error() } }')().f().stack[0]; console.log(sl.getTypeName(), typeof sl.getThis());
Error.prepareStackTrace = undefined;
async function inner() { await 1; return new Error('i'); }
async function outer() { return await inner(); }
async function af() { await null; const e = await outer(); console.log(top(e, 10).split('\n').filter((l) => !l.includes('node:internal')).join('\n'));
  const [e2] = await Promise.all([(async () => { await 1; return new Error('pa'); })()]); console.log(top(e2, 10).split('\n').filter((l) => !l.includes('node:internal')).join('\n'));
  Error.prepareStackTrace = (e, cs) => cs; const cs = (await outer()).stack; Error.prepareStackTrace = undefined;
  console.log(cs.filter((c) => !String(c).includes('node:internal')).map((c) => [c.getFunctionName(), c.isAsync(), c.isPromiseAll(), c.getPromiseIndex()].join()).join(' '));
}
af();
