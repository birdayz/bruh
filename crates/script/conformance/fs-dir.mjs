// Directories: opendir/Dir, readdir with file types, recursive readdir in
// every form, Dirent fields.
import fs from 'node:fs';
import fsp from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'bruh-fs-dir-'));
const p = (...parts) => path.join(root, ...parts);
const rel = (x) => path.relative(root, x) || '.';
const dirent = (d) => `${rel(path.join(d.parentPath, d.name))}:${d.isFile() ? 'f' : d.isDirectory() ? 'd' : d.isSymbolicLink() ? 'l' : '?'}`;
try {
  fs.mkdirSync(p('a', 'b', 'c'), { recursive: true });
  fs.mkdirSync(p('e'));
  for (const f of ['top.txt', 'a/one.txt', 'a/b/two.txt', 'a/b/c/three.txt', 'e/z']) fs.writeFileSync(p(f), f);
  fs.symlinkSync('a/b', p('link-dir'));
  fs.symlinkSync('top.txt', p('link-file'));
  console.log(fs.readdirSync(root).sort());
  console.log(fs.readdirSync(root, { withFileTypes: true }).map(dirent).sort());
  console.log(fs.readdirSync(root, { encoding: 'buffer' }).map((b) => Buffer.isBuffer(b)).every(Boolean));
  console.log(fs.readdirSync(root, { recursive: true }).sort());
  console.log(fs.readdirSync(root, { recursive: true, withFileTypes: true }).map(dirent).sort());
  console.log((await fsp.readdir(root, { recursive: true })).sort());
  console.log((await fsp.readdir(root, { recursive: true, withFileTypes: true })).map(dirent).sort());
  const viaCb = await new Promise((resolve, reject) => fs.readdir(root, { recursive: true }, (e, r) => (e ? reject(e) : resolve(r))));
  console.log(viaCb.sort());
  const dir = fs.opendirSync(p('a'));
  console.log(rel(dir.path));
  const names = [];
  let entry;
  while ((entry = dir.readSync()) !== null) names.push(dirent(entry));
  dir.closeSync();
  console.log(names.sort());
  try { dir.readSync(); } catch (e) { console.log(e.code); }
  const d2 = await fsp.opendir(root, { bufferSize: 2 });
  const all = [];
  for await (const e of d2) all.push(e.name);
  console.log(all.sort());
  const d3 = await fsp.opendir(root, { recursive: true });
  const deep = [];
  for await (const e of d3) deep.push(dirent(e));
  console.log(deep.sort());
  const d4 = fs.opendirSync(p('e'));
  console.log((await d4.read()).name, await d4.read());
  await d4.close();
  await new Promise((resolve) => fs.opendir(p('a', 'b'), (err, d) => {
    console.log(err, rel(d.path));
    d.read((e, first) => {
      console.log(e, typeof first.name);
      d.close(resolve);
    });
  }));
  fs.rmSync(p('a'), { recursive: true });
  console.log(fs.readdirSync(root).sort(), fs.existsSync(p('link-dir')));
} finally {
  fs.rmSync(root, { recursive: true, force: true });
}
