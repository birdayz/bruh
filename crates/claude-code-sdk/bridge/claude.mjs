import { constants } from 'node:fs';
import { access, stat } from 'node:fs/promises';
import { execFile } from 'node:child_process';
import { delimiter, isAbsolute, resolve } from 'node:path';
import { BridgeError, requireValue } from './history.mjs';

export const MINIMUM_VERSION = '2.1.292';

export function parseVersion(output) {
  const match = /^(\d+\.\d+\.\d+) \(Claude Code\)\s*$/.exec(output);
  requireValue(Boolean(match), 'Claude Code did not report its version. Run `claude update`.');
  const version = match[1];
  const current = version.split('.').map(Number);
  const minimum = MINIMUM_VERSION.split('.').map(Number);
  const difference = current.findIndex((part, index) => part !== minimum[index]);
  requireValue(difference === -1 || current[difference] > minimum[difference],
    `Claude Code ${version} is too old; ${MINIMUM_VERSION} or later is required. Run \`claude update\`.`);
  return version;
}

export async function installedClaude(env) {
  const override = env.BRUH_CLAUDE_PATH;
  requireValue(override === undefined || (typeof override === 'string' && isAbsolute(override)),
    'BRUH_CLAUDE_PATH must be an absolute executable path.');
  const candidates = override ? [override]
    : (env.PATH ?? '').split(delimiter).map(directory => resolve(directory, 'claude'));
  let executable;
  for (const candidate of candidates) {
    try {
      await access(candidate, constants.X_OK);
      if ((await stat(candidate)).isFile()) { executable = candidate; break; }
    } catch {}
  }
  requireValue(Boolean(executable),
    'Claude Code is not installed or executable. Install it and run `claude auth login`.');
  const output = await new Promise((accept, reject) => {
    execFile(executable, ['--version'], { env, timeout: 5000, maxBuffer: 4096, windowsHide: true },
      (error, stdout) => error
        ? reject(new BridgeError('Could not check Claude Code version. Run `claude update`.'))
        : accept(stdout));
  });
  return { executable, version: parseVersion(output) };
}
