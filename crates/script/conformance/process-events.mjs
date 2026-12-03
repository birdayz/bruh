// The end of a run, as Node's test runner judges it: 'beforeExit' each time
// the loop empties (work it schedules runs first), then 'exit' once.
const seen = [];
let rounds = 0;
process.on('beforeExit', (code) => {
  seen.push(`beforeExit ${code}`);
  if (++rounds < 3) setTimeout(() => seen.push('timer from beforeExit'), 1);
  else console.log(seen.join('\n'));
});
process.on('exit', (code) => console.log('exit', code, process.exitCode));
process.nextTick(() => seen.push('tick'));
Promise.resolve().then(() => seen.push('microtask'));
setImmediate(() => seen.push('immediate'));
console.log(process.listenerCount('beforeExit'), process.listenerCount('exit'));
