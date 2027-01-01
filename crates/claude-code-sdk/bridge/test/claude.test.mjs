import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, mkdir, rm, symlink, unlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { installedClaude, MINIMUM_VERSION, parseVersion } from '../claude.mjs';

async function scratch(t) {
  const directory = await mkdtemp(join(tmpdir(), 'bruh-cli-test-'));
  t.after(() => rm(directory, { recursive: true, force: true }));
  return directory;
}

async function executable(directory, name, output, mode = 0o700) {
  const path = join(directory, name);
  await writeFile(path, `#!/bin/sh\nprintf '%s\\n' '${output}'\n`, { mode });
  return path;
}

test('native version floor accepts current and future releases', () => {
  for (const version of [MINIMUM_VERSION, '2.1.321', '2.2.0', '3.0.0']) {
    assert.equal(parseVersion(`${version} (Claude Code)\n`), version);
  }
  for (const version of ['2.1.291', '2.0.999', '1.99.999']) {
    assert.throws(() => parseVersion(`${version} (Claude Code)\n`), /too old.*claude update/);
  }
});

test('malformed native version output is not echoed', () => {
  for (const output of ['secret-token', '2.1.321', 'v2.1.321 (Claude Code)', '2.1.321 (Other CLI)']) {
    assert.throws(() => parseVersion(output), error => {
      assert.match(error.message, /did not report its version/);
      assert.ok(!error.message.includes(output));
      return true;
    });
  }
});

test('PATH selects an installed executable, skipping nonexecutables and directories', async t => {
  const directory = await scratch(t);
  const first = join(directory, 'first');
  const second = join(directory, 'second');
  const third = join(directory, 'third');
  await Promise.all([first, second, third].map(path => mkdir(path)));
  await executable(first, 'claude', '2.1.292 (Claude Code)', 0o600);
  await mkdir(join(second, 'claude'));
  const path = await executable(third, 'claude', '2.1.321 (Claude Code)');
  assert.deepEqual(await installedClaude({ PATH: [first, second, third].join(':') }),
    { executable: path, version: '2.1.321' });
});

test('absolute override takes precedence and never silently falls back', async t => {
  const directory = await scratch(t);
  await executable(directory, 'claude', '2.1.292 (Claude Code)');
  const path = await executable(directory, 'custom-claude', '2.1.321 (Claude Code)');
  assert.deepEqual(await installedClaude({ PATH: directory, BRUH_CLAUDE_PATH: path }),
    { executable: path, version: '2.1.321' });
  await assert.rejects(installedClaude({ PATH: directory, BRUH_CLAUDE_PATH: join(directory, 'missing') }),
    /not installed or executable/);
  for (const value of ['', 'relative/claude']) {
    await assert.rejects(installedClaude({ PATH: directory, BRUH_CLAUDE_PATH: value }), /absolute/);
  }
});

test('native updater symlink changes are picked up without an SDK update', async t => {
  const directory = await scratch(t);
  const old = await executable(directory, 'old', '2.1.292 (Claude Code)');
  const next = await executable(directory, 'next', '2.1.321 (Claude Code)');
  const path = join(directory, 'claude');
  await symlink(old, path);
  assert.deepEqual(await installedClaude({ PATH: directory }), { executable: path, version: '2.1.292' });
  await unlink(path);
  await symlink(next, path);
  assert.deepEqual(await installedClaude({ PATH: directory }), { executable: path, version: '2.1.321' });
});

test('version check failures do not echo process diagnostics or fall back to the bundled CLI', async t => {
  const directory = await scratch(t);
  const path = join(directory, 'claude');
  await writeFile(path, "#!/bin/sh\necho secret-token >&2\nexit 1\n", { mode: 0o700 });
  await assert.rejects(installedClaude({ PATH: directory }), error => {
    assert.match(error.message, /Could not check Claude Code version/);
    assert.ok(!error.message.includes('secret-token'));
    return true;
  });
  await assert.rejects(installedClaude({ PATH: join(directory, 'missing') }), /not installed or executable/);
});
