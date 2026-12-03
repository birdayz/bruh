// TextEncoder and TextDecoder (utf-8 and the single-byte ones).
const enc = new TextEncoder();
const list = (u) => Array.from(u).join(',');
console.log(enc.encoding, list(enc.encode('aé€😀')), list(enc.encode('\ud800x\udc00')), enc.encode().length, enc.encode('x') instanceof Uint8Array);
const into = (s, n) => {
  const dest = new Uint8Array(n);
  const { read, written } = enc.encodeInto(s, dest);
  return `${read}/${written}:${list(dest)}`;
};
for (const n of [0, 1, 2, 3, 4, 5, 6, 7]) console.log('into', n, into('a€😀b', n), into('\ud83dx', n));
const long = 'д'.repeat(40);
console.log(into(long, 12), into(long, 13), into('😀'.repeat(20), 6), into('😀'.repeat(20), 7), into('é'.repeat(40), 9), into('a'.repeat(40) + '\ud800', 43));
const dec = new TextDecoder();
const bytes = (a) => new Uint8Array(a);
console.log(dec.encoding, dec.fatal, dec.ignoreBOM, JSON.stringify(dec.decode(bytes([0xef, 0xbb, 0xbf, 0x61, 0xff, 0xe2, 0x82]))));
console.log(JSON.stringify(new TextDecoder('utf-8', { ignoreBOM: true }).decode(bytes([0xef, 0xbb, 0xbf, 0x61]))));
console.log(JSON.stringify(dec.decode(new Uint16Array([0x6261]))), JSON.stringify(dec.decode(new DataView(bytes([0x63]).buffer))), JSON.stringify(dec.decode(bytes([0x64]).buffer)));
try { new TextDecoder('utf-8', { fatal: true }).decode(bytes([0x61, 0xff])); } catch (e) { console.log(e.name, e.code, e.message); }
try { dec.decode('str'); } catch (e) { console.log(e.code); }
try { new TextDecoder('nope'); } catch (e) { console.log(e.code, e.message); }
const stream = new TextDecoder();
console.log([[0xe2], [0x82], [0xac, 0xf0, 0x9f], [0x98, 0x80]].map((c) => JSON.stringify(stream.decode(bytes(c), { stream: true }))).join(' '), JSON.stringify(stream.decode()));
const partial = new TextDecoder();
console.log(JSON.stringify(partial.decode(bytes([0xe2, 0x82]), { stream: true })), JSON.stringify(partial.decode()));
const bom = new TextDecoder();
console.log(JSON.stringify(bom.decode(bytes([0xef, 0xbb]), { stream: true }) + bom.decode(bytes([0xbf, 0x41]), { stream: true }) + bom.decode(bytes([0xef, 0xbb, 0xbf]))));
for (const label of ['latin1', 'windows-1252', 'ascii', 'iso-8859-2', 'UTF8', ' utf-8 ', 'unicode-1-1-utf-8']) {
  try {
    const d = new TextDecoder(label);
    console.log(label, d.encoding, JSON.stringify(d.decode(bytes([0x41, 0x80, 0xe9, 0x00, 0x3d, 0xd8]))));
  } catch (e) { console.log(label, e.code); }
}
