// Buffer's string encodings: lenient decoding, replacement and truncation.
const hex = (b) => b.toString('hex');
const s = 'aé€😀\ud800z';
for (const enc of ['utf8', 'utf16le', 'latin1', 'ascii', 'base64', 'base64url', 'hex']) {
  console.log(enc, hex(Buffer.from(s, enc)), Buffer.byteLength(s, enc));
}
const bytes = Buffer.from([0x61, 0xc3, 0xa9, 0xe2, 0x82, 0xac, 0xf0, 0x9f, 0x98, 0x80, 0xff, 0x80, 0xe2, 0x82, 0xc0, 0xed, 0xa0, 0x80]);
for (const enc of ['utf8', 'utf16le', 'latin1', 'ascii', 'base64', 'base64url', 'hex']) {
  console.log(enc, JSON.stringify(bytes.toString(enc)));
}
console.log(JSON.stringify(bytes.toString('utf8', 1, 5)), JSON.stringify(bytes.subarray(1).toString('utf16le')));
// base64 accepts both alphabets, whitespace, and stops at padding.
for (const b64 of ['aGVsbG8=', 'aGVs bG8', 'aGVsbG8', 'QQ==QQ==', '_-8', '+/8=', 'Q', 'YR==', 'a\nb\r\nc d', '!!aGk']) {
  console.log(JSON.stringify(b64), hex(Buffer.from(b64, 'base64')), hex(Buffer.from(b64, 'base64url')), Buffer.byteLength(b64, 'base64'));
}
// hex stops at the first pair that is not hex.
for (const h of ['abcd', 'abc', 'abzz12', 'ZZ', '0g', 'AbCdEf']) {
  console.log(JSON.stringify(h), hex(Buffer.from(h, 'hex')));
}
// Writes truncate at whole characters.
for (let n = 0; n <= 8; n++) {
  const b = Buffer.alloc(n);
  console.log(n, b.write('a€😀', 'utf8'), hex(b), Buffer.alloc(n).write('a€😀', 'utf16le'), Buffer.alloc(n).write('abcd', 'base64'));
}
const w = Buffer.alloc(6, 0x2e);
console.log(w.write('xyz', 2), w.write('ab', 1, 1), w.write('ffee', 3, 'hex'), w.write('Zm9v', 'base64'), w.toString());
try { w.write('a', 7); } catch (e) { console.log(e.code, e.message); }
console.log(Buffer.from('\u0100\u01ff', 'latin1').toString('hex'), Buffer.from('\u0141', 'base64').toString('hex'), Buffer.from('ǿÿ', 'ascii').toString('hex'));
console.log(Buffer.from([0x80, 0xff, 0x41]).toString('ascii'), Buffer.from([0x80, 0xff, 0x41]).toString('latin1') === '\x80\xffA');
console.log(btoa('hello\u00ff'), atob(' aG Vs\nbG8= '), atob('YR=='));
console.log(Buffer.from('€').toJSON().data.join(','), Buffer.from(new Uint16Array([0x6261, 0x63])).toString('hex'));
