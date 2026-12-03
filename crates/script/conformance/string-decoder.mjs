// string_decoder: characters split across chunks, in every encoding.
import { StringDecoder } from 'node:string_decoder';
const show = (s) => JSON.stringify(s);
function feed(encoding, chunks) {
  const d = new StringDecoder(encoding);
  const parts = chunks.map((c) => d.write(Buffer.from(c)));
  parts.push(d.end());
  return `${encoding}: ${parts.map(show).join(' ')}`;
}
const euro = [0xe2, 0x82, 0xac];
const smile = [0xf0, 0x9f, 0x98, 0x80];
console.log(feed('utf8', [[0xe2], [0x82], [0xac, 0x61]]));
console.log(feed('utf8', [smile.slice(0, 1), smile.slice(1, 3), smile.slice(3)]));
console.log(feed('utf8', [[0xe2, 0x82], [0x61]]));
console.log(feed('utf8', [[0xe2, 0x82]]));
console.log(feed('utf8', [[0x80, 0x80], [0xff], [0xc3]]));
console.log(feed('utf8', [[0xf0, 0x9f], [0x41], [...euro]]));
console.log(feed('utf8', [[0xed, 0xa0], [0x80]]));
console.log(feed('utf8', [[0x61, 0x80, 0x80, 0x80, 0x80]]));
console.log(feed('utf16le', [[0x61], [0x00, 0x3d, 0xd8], [0x00, 0xde], [0x62]]));
console.log(feed('utf16le', [[0x3d, 0xd8]]));
console.log(feed('utf16le', [[0x61, 0x00, 0x62]]));
console.log(feed('base64', [[0x61], [0x62, 0x63, 0x64], [0x65]]));
console.log(feed('base64url', [[0xff, 0xfe], [0xfd, 0xfc]]));
console.log(feed('hex', [[0xab], [0xcd]]));
console.log(feed('latin1', [[0xe9, 0xff]]));
console.log(feed('ascii', [[0xe9, 0x41]]));
const d = new StringDecoder('utf8');
console.log(show(d.write(Buffer.from([0xe2, 0x82]))), d.lastNeed, d.lastTotal, d.lastChar.subarray(0, 2).toString('hex'));
console.log(show(d.end(Buffer.from([0xac]))), show(d.end()), d.encoding, new StringDecoder('UCS-2').encoding, new StringDecoder().encoding);
console.log(show(d.write('already a string')), show(new StringDecoder('utf8').write(new Uint16Array([0x82e2, 0x61ac]))));
try { new StringDecoder('nope'); } catch (e) { console.log(e.code, e.message); }
try { new StringDecoder().write(42); } catch (e) { console.log(e.code); }
const all = new StringDecoder('utf8');
let out = '';
const text = Buffer.from('a€😀é'.repeat(20));
for (let i = 0; i < text.length; i += 3) out += all.write(text.subarray(i, i + 3));
console.log(out === 'a€😀é'.repeat(20), show(all.end()));
