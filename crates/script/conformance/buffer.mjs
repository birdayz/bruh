import { StringDecoder } from 'node:string_decoder';
const b = Buffer.from('héllo wörld €', 'utf8');
console.log(b.length, b.toString('hex'));
console.log(b.toString('base64'), b.toString('base64url'));
console.log(Buffer.from('aGVsbG8=', 'base64').toString(), Buffer.from('68656c6c6f', 'hex').toString('latin1'));
console.log(Buffer.byteLength('€'), Buffer.byteLength('aGVsbG8=', 'base64'));
console.log(Buffer.compare(Buffer.from('a'), Buffer.from('b')), Buffer.concat([Buffer.from('ab'), Buffer.from('cd')]).toString());
const c = Buffer.alloc(8);
c.writeUInt32BE(0xdeadbeef, 0);
c.writeInt16LE(-2, 4);
console.log(c.toString('hex'), c.readUInt32BE(0).toString(16), c.readInt16LE(4));
console.log(b.indexOf('wörld'), b.includes('€'), b.slice(1, 3).toString('hex'), b.subarray(-3).toString());
console.log(Buffer.from([1, 2, 3]).equals(Buffer.from([1, 2, 3])), Buffer.isBuffer(b), Buffer.isEncoding('UTF-8'));
console.log(JSON.stringify(Buffer.from('hi')));
console.log(Buffer.from('ab').toString('utf16le').length, Buffer.from('ab', 'utf16le').toString('hex'));
console.log(Buffer.alloc(3, 'ab').toString(), Buffer.from('xyz').fill('q', 1).toString());
try { Buffer.alloc(-1); } catch (e) { console.log(e.code); }
try { c.readUInt32BE(6); } catch (e) { console.log(e.code, e.message); }
const d = new StringDecoder('utf8');
console.log(d.write(Buffer.from([0xe2, 0x82])) + '|' + d.write(Buffer.from([0xac])) + '|' + d.end());
console.log(new TextDecoder().decode(new TextEncoder().encode('ok ✓')));
console.log(atob(btoa('binary')));
