// Unhandled rejections and uncaught exceptions take Node's path:
// 'unhandledRejection', 'rejectionHandled', 'uncaughtExceptionMonitor' and
// 'uncaughtException', in Node's order.
const seen = [];
process.on('unhandledRejection', (reason, promise) => {
  seen.push(`unhandledRejection ${reason.message} ${promise instanceof Promise}`);
});
process.on('rejectionHandled', (promise) => seen.push(`rejectionHandled ${promise instanceof Promise}`));
process.on('uncaughtExceptionMonitor', (error, origin) => seen.push(`monitor ${error.message} ${origin}`));
process.on('uncaughtException', (error, origin) => seen.push(`uncaughtException ${error.message} ${origin}`));
process.on('exit', (code) => {
  seen.push(`exit ${code} ${process.exitCode}`);
  console.log(seen.join('\n'));
});
const late = Promise.reject(new Error('late'));
setTimeout(() => late.catch(() => seen.push('caught late')), 100);
Promise.reject(new Error('never handled'));
Promise.reject(new Error('handled in time')).catch(() => seen.push('caught in time'));
setTimeout(() => { throw new Error('from a timer'); }, 200);
setImmediate(() => { throw new Error('from an immediate'); });
process.nextTick(() => { throw new Error('from a tick'); });
queueMicrotask(() => { throw new Error('from a microtask'); });
throw new Error('top level');
