import EventEmitter, { once } from 'node:events';
const e = new EventEmitter();
const seen = [];
e.on('x', (a, b) => seen.push(`on ${a} ${b}`));
e.prependListener('x', () => seen.push('prepended'));
e.once('x', () => seen.push('once'));
e.emit('x', 1, 2);
e.emit('x', 3, 4);
console.log(seen.join(', '));
console.log(e.listenerCount('x'), e.eventNames().join(','), EventEmitter.defaultMaxListeners);
e.removeAllListeners('x');
console.log(e.listenerCount('x'));
try { e.emit('error', new Error('boom')); } catch (err) { console.log('thrown', err.message); }
try { e.emit('error', 'plain'); } catch (err) { console.log('thrown', err.code, err.message); }
const p = once(e, 'ready');
e.emit('ready', 'v');
p.then((args) => console.log('once resolved', JSON.stringify(args)));
class Sub extends EventEmitter {}
const s = new Sub();
s.on('newListener', (name) => console.log('newListener', name));
s.on('y', () => {});
console.log(s instanceof EventEmitter, typeof EventEmitter.on, typeof EventEmitter.getEventListeners);
