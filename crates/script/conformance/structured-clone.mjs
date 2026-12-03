// structuredClone and MessageChannel: what survives a clone, what refuses,
// and the order messages and 'close' arrive in.
const show = (value) => console.log(value);
const attempt = (label, fn) => {
  try { show(fn()); } catch (e) { console.log(label, e.name, e.code, e.message, e instanceof DOMException); }
};
class Point { constructor() { this.x = 1; } get y() { return 2; } }
const arr = [1, , 3];
arr.extra = 'e';
const cyclic = { name: 'c' };
cyclic.self = cyclic;
const shared = new ArrayBuffer(8);
const views = { a: new Uint8Array(shared, 0, 4), b: new Uint16Array(shared, 4, 2) };
const clonedViews = structuredClone(views);
show(structuredClone(new Point()));
show(structuredClone(arr));
show(structuredClone(new Map([[1, { a: [1n, 'x'] }], ['k', new Set([1, 2])]])));
show(structuredClone(new Date(0)).toISOString());
show(structuredClone(/a+b/giu));
show([structuredClone(Object(1n)), structuredClone(new Boolean(false)), structuredClone(new String('s'))]);
const c = structuredClone(cyclic);
show([c.self === c, c !== cyclic]);
show([clonedViews.a.buffer === clonedViews.b.buffer, clonedViews.a.buffer !== shared, clonedViews.b.byteOffset]);
const error = Object.assign(new RangeError('bad', { cause: { why: 1 } }), { code: 'X' });
const ce = structuredClone(error);
show([ce instanceof RangeError, ce.message, ce.cause, ce.code, Object.keys(ce)]);
const renamed = new TypeError('t');
renamed.name = 'Custom';
show(structuredClone(renamed).constructor.name);
for (const [label, value] of [['symbol', Symbol('s')], ['function', Function('a', 'return a')], ['weakmap', new WeakMap()],
  ['promise', Promise.resolve()], ['nested', { f: Symbol() }]]) {
  attempt(label, () => structuredClone(value));
}
const ab = new ArrayBuffer(4);
const moved = structuredClone(ab, { transfer: [ab] });
show([ab.byteLength, moved.byteLength]);
attempt('detached', () => structuredClone(1, { transfer: [ab] }));
attempt('not transferable', () => structuredClone(1, { transfer: [{}] }));
attempt('duplicate', () => { const b = new ArrayBuffer(1); return structuredClone(1, { transfer: [b, b] }); });
attempt('missing', () => structuredClone());

const { port1, port2 } = new MessageChannel();
const order = [];
port2.on('message', (message) => {
  order.push(`message ${JSON.stringify(message)}`);
  if (message === 'last') port1.close();
});
port2.on('close', () => {
  order.push('close');
  console.log(order.join('\n'));
});
port1.postMessage({ n: 1 });
port1.postMessage([2, 'two']);
port1.postMessage('last');
order.push('posted');
