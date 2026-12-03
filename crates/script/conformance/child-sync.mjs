// spawnSync, execSync and execFileSync: results, encodings and thrown errors.
import { spawnSync, execSync, execFileSync } from 'node:child_process';

const result = (r) => ({ ...r, pid: typeof r.pid, error: r.error && [r.error.code, r.error.syscall, r.error.message] });
const thrown = (f) => {
  try {
    return { value: f() };
  } catch (e) {
    return { name: e.name, message: e.message, keys: Object.keys(e), code: e.code, status: e.status, signal: e.signal,
      stdout: e.stdout && `${e.stdout}`, stderr: e.stderr && `${e.stderr}`, syscall: e.syscall, path: e.path,
      spawnargs: e.spawnargs };
  }
};

console.log(result(spawnSync('sh', ['-c', 'echo out; echo err >&2; exit 3'])));
console.log(result(spawnSync('sh', ['-c', 'cat'], { input: 'piped', encoding: 'utf8' })));
console.log(result(spawnSync('sleep', ['10'], { timeout: 50 })));
console.log(result(spawnSync('sleep', ['10'], { timeout: 50, killSignal: 'SIGINT' })));
console.log(result(spawnSync('sh', ['-c', 'kill -9 $$'])));
console.log(result(spawnSync('bruh-no-such-program', ['a'])));
console.log(result(spawnSync('sh', ['-c', 'echo x'], { stdio: ['ignore', 'pipe', 'ignore'], encoding: 'latin1' })));
console.log(result(spawnSync('echo $0', { shell: true, encoding: 'utf8' })));

console.log(thrown(() => execSync('printf ok')));
console.log(thrown(() => execSync('printf ok', { encoding: 'utf8' })));
console.log(thrown(() => execSync('cat', { input: Buffer.from('bytes') }).toString()));
console.log(thrown(() => execSync('printf out; printf err >&2; exit 4', { stdio: 'pipe' })));
console.log(thrown(() => execSync('sleep 10', { timeout: 50 })));
// Node keeps the whole chunks it read before the overflow, bruh exactly
// maxBuffer bytes: only "at least maxBuffer" is compared.
{
  const overflow = thrown(() => execSync('yes', { maxBuffer: 10 }));
  overflow.stdout = overflow.stdout.length >= 10;
  console.log(overflow);
}
console.log(thrown(() => execFileSync('printf', ['%s', 'file'], { encoding: 'utf8' })));
console.log(thrown(() => execFileSync('sh', ['-c', 'exit 6'], { stdio: 'pipe' })));
console.log(thrown(() => execFileSync('bruh-no-such-program')));
