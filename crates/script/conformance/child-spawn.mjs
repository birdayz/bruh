// spawn: streamed output, stdin, events in order, exit codes and signals.
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';

const run = (file, args, options, feed) => new Promise((resolve) => {
  const events = [];
  let out = '';
  let err = '';
  const child = spawn(file, args, options);
  child.on('spawn', () => events.push('spawn'));
  child.on('error', (e) => events.push(`error ${e.code} ${e.syscall} ${e.path} ${JSON.stringify(e.spawnargs)}`));
  child.stdout?.on('data', (d) => { out += d; });
  child.stderr?.on('data', (d) => { err += d; });
  child.on('exit', (code, signal) => events.push(`exit ${code} ${signal}`));
  child.on('close', (code, signal) => {
    events.push(`close ${code} ${signal}`);
    resolve({ events, out, err, exitCode: child.exitCode, signalCode: child.signalCode, killed: child.killed,
      spawnfile: child.spawnfile, spawnargs: child.spawnargs, pid: typeof child.pid });
  });
  if (feed) feed(child);
});

console.log(await run('sh', ['-c', 'echo out; echo err >&2; exit 3']));
console.log(await run('sh', ['-c', 'cat; echo done'], {}, (child) => {
  child.stdin.write('line one\n');
  child.stdin.end(Buffer.from('line two\n'));
}));
console.log(await run('sh', ['-c', 'read a; echo "[$a]"'], { stdio: ['pipe', 'pipe', 'ignore'] }, (child) => {
  child.stdin.end('typed\n');
}));
console.log(await run('sleep', ['10'], {}, (child) => {
  child.on('spawn', () => console.log('kill', child.kill()));
}));
console.log(await run('sleep', ['10'], {}, (child) => {
  child.on('spawn', () => console.log('kill SIGKILL', child.kill('SIGKILL')));
}));
console.log(await run('bruh-no-such-program', ['a', 'b']));
console.log(await run('echo $X-$Y', [], { shell: true, env: { X: 'x', Y: 'y', PATH: process.env.PATH } }));
console.log(await run('pwd', [], { cwd: '/' }));
const stdio = spawn('sh', ['-c', 'exit 0'], { stdio: ['pipe', 'ignore', 'pipe'] });
console.log(stdio.stdio.length, stdio.stdin !== null, stdio.stdout, stdio.stderr !== null);
await new Promise((resolve) => stdio.on('close', resolve));
// Lines through readline, as a script reads child output.
const lines = [];
const reader = spawn('printf', ['a\\nb\\nc\\n']);
for await (const line of createInterface({ input: reader.stdout })) lines.push(line);
console.log(lines);
