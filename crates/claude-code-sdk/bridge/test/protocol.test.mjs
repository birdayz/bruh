import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const executable = fileURLToPath(new URL('../bridge.mjs', import.meta.url));

async function processProbe(t, input, extraEnv = {}) {
  const root = await mkdtemp(join(tmpdir(), 'bruh-protocol-test-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const child = spawn(process.execPath, [executable], { cwd: root,
    env: { PATH: process.env.PATH, BRUH_SDK_WORKDIR: root, BRUH_SDK_CWD: root, ...extraEnv },
    stdio: ['pipe', 'pipe', 'pipe'] });
  t.after(() => child.kill('SIGKILL'));
  const stdout = [];
  const stderr = [];
  child.stdout.on('data', data => stdout.push(data));
  child.stderr.on('data', data => stderr.push(data));
  const exit = new Promise(resolve => child.once('exit', (code, signal) => resolve({ code, signal })));
  child.stdin.end(input);
  const result = await exit;
  return { ...result, stdout: Buffer.concat(stdout).toString(), stderr: Buffer.concat(stderr).toString(), root };
}

test('malformed input yields only protocol JSON, with no native query or private diagnostics', async t => {
  const output = await processProbe(t, '{"private":"secret",bad}\n');
  assert.equal(output.stderr, '');
  const frames = output.stdout.trim().split('\n').map(JSON.parse);
  assert.equal(frames.length, 1);
  assert.equal(frames[0].type, 'error');
  assert.equal(frames[0].v, 1);
  assert.ok(!output.stdout.includes('secret'));
  assert.deepEqual(await readdir(output.root), []);
});

test('protocol rejects unknown operations without invoking the SDK', async t => {
  const output = await processProbe(t, JSON.stringify({ v: 1, id: 'bad', op: 'arbitrary' }) + '\n');
  assert.equal(output.stderr, '');
  const frame = JSON.parse(output.stdout);
  assert.equal(frame.id, 'bad');
  assert.equal(frame.type, 'error');
});

test('truncated input cannot become an incomplete request', async t => {
  const output = await processProbe(t, '{"v":1,"id":"x"');
  assert.equal(output.stderr, '');
  assert.equal(JSON.parse(output.stdout).type, 'error');
});

test('a bridge without the shared working directory refuses to start', async t => {
  const output = await processProbe(t, JSON.stringify({ v: 1, id: 'bad', op: 'arbitrary' }) + '\n',
    { BRUH_SDK_CWD: 'relative' });
  const frame = JSON.parse(output.stdout);
  assert.equal(frame.id, 'protocol');
  assert.match(frame.message, /working directory/);
});
