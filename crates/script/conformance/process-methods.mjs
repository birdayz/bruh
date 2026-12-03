// process methods whose values vary: their types and shapes, and how the
// argument checks fail. Deterministic output only.
const types = (object) => Object.entries(object).map(([k, v]) => `${k}:${typeof v}`).join(' ');
const hr = process.hrtime();
console.log(Array.isArray(hr), hr.length, typeof hr[0], typeof process.hrtime.bigint());
const [s, ns] = process.hrtime(hr);
console.log(s >= 0, ns >= 0 && ns < 1e9);
console.log(types(process.memoryUsage()));
console.log(typeof process.memoryUsage.rss(), process.memoryUsage.rss() > 0);
console.log(types(process.cpuUsage()));
const prev = process.cpuUsage();
const diff = process.cpuUsage(prev);
console.log(diff.user >= 0, diff.system >= 0);
console.log(Object.keys(process.resourceUsage()).join(' '));
console.log(typeof process.uptime(), process.uptime() >= 0);
console.log(typeof process.constrainedMemory(), typeof process.availableMemory());
console.log(typeof process.umask(), process.umask() === process.umask());
console.log(typeof process.cwd(), process.cwd().startsWith('/'));
console.log(typeof process.pid, typeof process.ppid, process.argv0 === process.argv[0]);
console.log(typeof performance.now(), performance.now() >= 0, typeof performance.timeOrigin);
console.log(Object.keys(performance.toJSON()).join(' '));
console.log(typeof performance.nodeTiming.bootstrapComplete);
for (const [label, fn] of [
  ['hrtime', () => process.hrtime(1)],
  ['hrtime length', () => process.hrtime([1])],
  ['cpuUsage', () => process.cpuUsage({ user: -1, system: 0 })],
  ['exitCode', () => { process.exitCode = 'x'; }],
  ['kill', () => process.kill('x')],
  ['kill signal', () => process.kill(process.pid, 'SIGNOPE')],
]) {
  try { fn(); console.log(label, 'ok'); } catch (e) { console.log(label, e.name, e.code, e.message); }
}
process.exitCode = undefined;
console.log(process.title.length > 0, typeof process.config.variables, typeof process.features.inspector);
console.log(typeof process.emitWarning, typeof process.nextTick, typeof process.getBuiltinModule('node:path').join);
process.on('exit', (code) => console.log('exit', code));
process.exit(0);
console.log('never');
