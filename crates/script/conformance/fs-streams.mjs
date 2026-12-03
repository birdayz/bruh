// fs streams: read and write streams, pipeline, ranges, readline over a
// read stream, and stream events.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';
import { pipeline } from 'node:stream/promises';
import { once } from 'node:events';
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'bruh-fs-streams-'));
const p = (...parts) => path.join(root, ...parts);
try {
  const ws = fs.createWriteStream(p('out.txt'));
  const events = [];
  ws.on('open', (fd) => events.push(`open ${typeof fd}`));
  ws.on('ready', () => events.push('ready'));
  ws.on('finish', () => events.push('finish'));
  ws.on('close', () => events.push('close'));
  for (let i = 0; i < 5; i++) ws.write(`line ${i}\n`);
  ws.end('last\n');
  await once(ws, 'close');
  console.log(events, ws.bytesWritten, ws.path === p('out.txt'));
  const rs = fs.createReadStream(p('out.txt'), { encoding: 'utf8', highWaterMark: 8 });
  const chunks = [];
  for await (const chunk of rs) chunks.push(chunk);
  console.log(chunks.length, JSON.stringify(chunks.join('')), rs.bytesRead);
  const range = [];
  for await (const chunk of fs.createReadStream(p('out.txt'), { start: 5, end: 12 })) range.push(chunk.toString());
  console.log(JSON.stringify(range.join('')));
  const rl = readline.createInterface({ input: fs.createReadStream(p('out.txt')), crlfDelay: Infinity });
  const lines = [];
  for await (const line of rl) lines.push(line);
  console.log(lines);
  await pipeline(fs.createReadStream(p('out.txt')), fs.createWriteStream(p('copy.txt')));
  console.log(fs.readFileSync(p('copy.txt'), 'utf8') === fs.readFileSync(p('out.txt'), 'utf8'));
  const append = fs.createWriteStream(p('copy.txt'), { flags: 'a' });
  append.end('appended\n');
  await once(append, 'finish');
  console.log(fs.readFileSync(p('copy.txt'), 'utf8').split('\n').length);
  const at = fs.createWriteStream(p('copy.txt'), { flags: 'r+', start: 0 });
  at.end('LINE');
  await once(at, 'close');
  console.log(fs.readFileSync(p('copy.txt'), 'utf8').slice(0, 10));
  const fd = fs.openSync(p('out.txt'), 'r');
  const byFd = fs.createReadStream(null, { fd, encoding: 'utf8', autoClose: true });
  let all = '';
  for await (const chunk of byFd) all += chunk;
  console.log(all.length);
  const missing = fs.createReadStream(p('nope'));
  const [err] = await once(missing, 'error').catch((e) => [e]);
  console.log(err.code, err.syscall, path.relative(root, err.path));
  const big = Buffer.alloc(200000, 'ab');
  fs.writeFileSync(p('big'), big);
  let total = 0, count = 0;
  for await (const chunk of fs.createReadStream(p('big'))) { total += chunk.length; count++; }
  console.log(total, count);
} finally {
  fs.rmSync(root, { recursive: true, force: true });
}
