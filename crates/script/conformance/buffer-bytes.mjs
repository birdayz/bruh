// Buffer's byte operations: search, compare, copy, fill, swap.
const b = Buffer.from('abcabc€abc\u00e9');
const hex = (x) => x.toString('hex');
console.log(b.indexOf('bc'), b.indexOf('bc', 2), b.indexOf('bc', -3), b.lastIndexOf('bc'), b.lastIndexOf('bc', 5), b.lastIndexOf('bc', -100));
console.log(b.indexOf('€'), b.indexOf(0xe2), b.indexOf(0x1e2), b.lastIndexOf(0x61), b.indexOf(''), b.indexOf('', 100), b.lastIndexOf(''));
console.log(b.indexOf(Buffer.from('ca')), b.indexOf(new Uint8Array([0x82, 0xac])), b.indexOf('x'), b.includes('abc', 8), b.indexOf('YWJj', 0, 'base64'));
console.log(b.indexOf('6263', 0, 'hex'), b.indexOf('\u00e9', 0, 'latin1'), b.indexOf('é'), b.lastIndexOf('abc', 4), b.indexOf('abc', NaN), b.lastIndexOf('abc', NaN));
const u = Buffer.from('abcdabcd', 'utf16le');
console.log(u.indexOf('cd', 0, 'utf16le'), u.indexOf('cd', 5, 'ucs2'), u.lastIndexOf('ab', undefined, 'utf16le'), u.indexOf(Buffer.from('c', 'utf16le'), 0, 'utf16le'), u.indexOf('', 3, 'utf16le'));
console.log(Buffer.compare(Buffer.from('ab'), Buffer.from('abc')), Buffer.compare(Buffer.from('b'), Buffer.from('abc')), Buffer.from('abc').compare(Buffer.from('xbcx'), 1, 3, 1, 3));
console.log(Buffer.from('abc').compare(Buffer.from('abc'), 0, 2), Buffer.from('abcd').compare(Buffer.from('bc'), 0, 2, 1, 3), Buffer.from([]).compare(Buffer.from([])));
try { Buffer.from('a').compare(Buffer.from('b'), 5); } catch (e) { console.log(e.code, e.message); }
const t = Buffer.alloc(8, '.');
console.log(Buffer.from('hello').copy(t, 2), hex(t), Buffer.from('xy').copy(t, 7), t.toString(), Buffer.from('abc').copy(t, 0, 1), t.toString());
t.copy(t, 1, 0, 6);
console.log(t.toString(), t.copy(t, 8), Buffer.from('zz').copy(t, 0, 2));
console.log(Buffer.alloc(7).fill('ab').toString(), Buffer.alloc(5).fill('€').toString('hex'), Buffer.alloc(5).fill('a€', 'latin1').toString('hex'));
console.log(Buffer.alloc(5).fill('abcd', 'hex').toString('hex'), Buffer.alloc(5).fill('YWI=', 'base64').toString(), Buffer.alloc(6).fill('ab', 'utf16le').toString('hex'));
console.log(Buffer.alloc(4).fill(0x1ff).toString('hex'), Buffer.alloc(4).fill(-1).toString('hex'), Buffer.alloc(4).fill(Buffer.from('xyz')).toString(), Buffer.alloc(4).fill('').toString('hex'));
console.log(Buffer.alloc(6).fill('x', 2, 4).toString('hex'), Buffer.alloc(3).fill(true).toString('hex'), Buffer.alloc(3, 'ab', 'ucs2').toString('hex'));
try { Buffer.alloc(4).fill('zz', 'hex'); } catch (e) { console.log(e.code, e.message); }
try { Buffer.alloc(4).fill('a', 0, 5); } catch (e) { console.log(e.code, e.message); }
const s = Buffer.from('0123456789abcdef');
console.log(Buffer.from(s).swap16().toString(), Buffer.from(s).swap32().toString(), Buffer.from(s).swap64().toString());
try { Buffer.from('abc').swap16(); } catch (e) { console.log(e.code, e.message); }
const big = Buffer.alloc(1024, 'xy');
console.log(big.swap16().toString().slice(0, 6), big.lastIndexOf('yx'), big.indexOf('yxy', 1000));
console.log(Buffer.concat([Buffer.from('a'), new Uint8Array([98]), Buffer.from('cd')], 3).toString(), Buffer.from('abc').equals(new Uint8Array([97, 98, 99])));
const dv = new DataView(new Uint8Array([0x61, 0x62, 0x63, 0x64]).buffer, 1, 2);
console.log(Buffer.byteLength(dv), Buffer.byteLength(new Float64Array(3)), Buffer.from('xbcx').indexOf(new Uint8Array(dv.buffer, 1, 2)));
const pooled = Buffer.from('pool');
console.log(pooled.byteOffset >= 0, pooled.buffer.byteLength >= 4, Buffer.allocUnsafeSlow(3).length, Buffer.allocUnsafe(0).length);
