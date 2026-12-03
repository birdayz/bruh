// Deterministic orderings only: a 0 ms timeout and an immediate race in Node.
import { setTimeout as sleep } from 'node:timers/promises';
const order = [];
// Wide gaps: under load a 2 ms interval may run late, in node too.
setTimeout(() => order.push('timeout 300'), 300);
setTimeout(() => order.push('timeout 1'), 1);
process.nextTick(() => order.push('tick 1'));
process.nextTick(() => {
  order.push('tick 2');
  process.nextTick(() => order.push('nested tick'));
  Promise.resolve().then(() => order.push('microtask in tick'));
});
Promise.resolve().then(() => {
  order.push('microtask');
  process.nextTick(() => order.push('tick from microtask'));
});
queueMicrotask(() => order.push('queueMicrotask'));
const interval = setInterval(() => {
  order.push('interval');
  if (order.filter((x) => x === 'interval').length === 3) clearInterval(interval);
}, 2);
const cleared = setTimeout(() => order.push('cleared'), 5);
clearTimeout(cleared);
setTimeout(() => {
  setImmediate(() => order.push('immediate after timeout'));
  setTimeout(() => order.push('timeout after timeout'), 0);
}, 500);
setTimeout(() => console.log(order.join('\n')), 900);
const t = setTimeout(() => {}, 1000);
console.log(typeof t.ref, typeof t.unref, t.hasRef(), t.unref().hasRef(), typeof t[Symbol.toPrimitive]());
sleep(700, 'value').then((v) => order.push('promise timer ' + v));
