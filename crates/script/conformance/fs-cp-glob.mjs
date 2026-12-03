// fs.cp in its three forms, and fs glob in its three forms.
import fs from 'node:fs';
import fsp from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'bruh-fs-cp-'));
const p = (...parts) => path.join(root, ...parts);
const tree = (dir) => fs.readdirSync(dir, { recursive: true }).sort().map((f) => {
  const st = fs.lstatSync(path.join(dir, f));
  return `${f}${st.isDirectory() ? '/' : st.isSymbolicLink() ? '@' + fs.readlinkSync(path.join(dir, f)).split(root).join('<root>') : '=' + fs.readFileSync(path.join(dir, f), 'utf8')}`;
});
const show = (e) => [e.name, e.code, e.message.split(root).join('<root>')].join(' | ');
try {
  fs.mkdirSync(p('src', 'sub', 'deep'), { recursive: true });
  fs.writeFileSync(p('src', 'a.txt'), 'A');
  fs.writeFileSync(p('src', 'sub', 'b.js'), 'B');
  fs.writeFileSync(p('src', 'sub', 'deep', 'c.txt'), 'C');
  fs.symlinkSync('a.txt', p('src', 'rel-link'));
  fs.chmodSync(p('src', 'sub', 'b.js'), 0o755);
  fs.cpSync(p('src'), p('dst1'), { recursive: true });
  console.log(tree(p('dst1')));
  console.log((fs.statSync(p('dst1', 'sub', 'b.js')).mode & 0o777).toString(8));
  fs.cpSync(p('src'), p('dst2'), { recursive: true, verbatimSymlinks: true, filter: (s) => !s.endsWith('deep') });
  console.log(tree(p('dst2')));
  fs.cpSync(p('src', 'a.txt'), p('single', 'nested', 'a.txt'));
  console.log(tree(p('single')));
  fs.writeFileSync(p('dst1', 'a.txt'), 'changed');
  fs.cpSync(p('src'), p('dst1'), { recursive: true, force: false });
  console.log(fs.readFileSync(p('dst1', 'a.txt'), 'utf8'));
  fs.cpSync(p('src'), p('dst1'), { recursive: true });
  console.log(fs.readFileSync(p('dst1', 'a.txt'), 'utf8'));
  try { fs.cpSync(p('src'), p('dst1'), { recursive: true, force: false, errorOnExist: true }); } catch (e) { console.log(show(e)); }
  try { fs.cpSync(p('src'), p('nodir')); } catch (e) { console.log(show(e)); }
  try { fs.cpSync(p('src'), p('src', 'sub', 'inside'), { recursive: true }); } catch (e) { console.log(show(e)); }
  try { fs.cpSync(p('src', 'a.txt'), p('src', 'a.txt')); } catch (e) { console.log(show(e)); }
  try { fs.cpSync(p('src'), p('src', 'a.txt'), { recursive: true }); } catch (e) { console.log(show(e)); }
  await fsp.cp(p('src'), p('dst3'), { recursive: true });
  console.log(tree(p('dst3')));
  await new Promise((resolve, reject) => fs.cp(p('src'), p('dst4'), { recursive: true, filter: (s) => !s.endsWith('.js') }, (e) => (e ? reject(e) : resolve())));
  console.log(tree(p('dst4')));
  await fsp.cp(p('src'), p('dst3'), { recursive: true, errorOnExist: true, force: false }).catch((e) => console.log(show(e)));
  console.log(fs.globSync('**/*.txt', { cwd: p('src') }).sort());
  console.log(fs.globSync(['*.txt', 'sub/*'], { cwd: p('src') }).sort());
  console.log(fs.globSync('src/**', { cwd: root, exclude: (f) => f.endsWith('deep') }).sort());
  console.log(fs.globSync('**/*', { cwd: p('src'), withFileTypes: true }).map((d) => `${d.name}:${d.isDirectory()}`).sort());
  const viaPromise = [];
  for await (const f of fsp.glob('**/*.{js,txt}', { cwd: p('src') })) viaPromise.push(f);
  console.log(viaPromise.sort());
  const viaCb = await new Promise((resolve, reject) => fs.glob('sub/**/*.txt', { cwd: p('src') }, (e, r) => (e ? reject(e) : resolve(r))));
  console.log(viaCb.sort());
  console.log(path.matchesGlob('src/sub/b.js', 'src/**/*.js'));
} finally {
  fs.rmSync(root, { recursive: true, force: true });
}
