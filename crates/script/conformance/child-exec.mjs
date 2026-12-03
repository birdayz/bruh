// exec and execFile: callback arguments, promisified forms, failure shapes.
import { exec, execFile } from 'node:child_process';
import { promisify } from 'node:util';

const call = (f, ...args) => new Promise((resolve) => {
  const child = f(...args, (error, stdout, stderr) => resolve({ error, stdout, stderr, exitCode: child.exitCode }));
});
const shape = ({ error, stdout, stderr, exitCode }) => ({
  error: error && { name: error.name, message: error.message, keys: Object.keys(error), code: error.code,
    killed: error.killed, signal: error.signal, cmd: error.cmd },
  stdout, stderr, exitCode,
});

console.log(shape(await call(exec, 'printf out; printf err >&2')));
console.log(shape(await call(exec, 'printf out; printf err >&2; exit 2')));
console.log(shape(await call(exec, 'sleep 10', { timeout: 50 })));
console.log(shape(await call(exec, 'sleep 10', { timeout: 50, killSignal: 'SIGKILL' })));
console.log(shape(await call(exec, 'printf %0200d 0', { maxBuffer: 10 })));
console.log(shape(await call(exec, 'printf ab', { encoding: 'buffer' })));
console.log(shape(await call(exec, 'printf ab', { encoding: 'hex' })));
console.log(shape(await call(execFile, 'printf', ['%s|%s', 'a b', "it's"])));
console.log(shape(await call(execFile, 'sh', ['-c', 'exit 5'])));
const missing = await call(execFile, 'bruh-no-such-program', ['x']);
console.log(missing.error.code, missing.error.errno < 0, missing.error.syscall, missing.error.path,
  missing.error.spawnargs, missing.error.cmd, missing.stdout, missing.exitCode);

const sh = promisify(exec);
console.log(await sh('echo promised'));
try {
  await sh('echo partial; exit 7');
} catch (error) {
  console.log(Object.keys(error), error.code, error.stdout, error.stderr);
}
const file = promisify(execFile);
console.log(await file('sh', ['-c', 'echo "$0 $1"', 'zero', 'one']));
const pending = sh('exit 0');
console.log(typeof pending.child.pid);
await pending;
