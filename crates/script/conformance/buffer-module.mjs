// node:buffer's own exports and Buffers over ArrayBuffers.
import { kMaxLength, constants, isUtf8, isAscii, Buffer as B } from 'node:buffer';
console.log(B === Buffer, kMaxLength > 2 ** 30, constants.MAX_STRING_LENGTH > 2 ** 28, constants.MAX_LENGTH === kMaxLength);
const bytes = Buffer.from([0x61, 0xc3, 0xa9, 0xe2, 0x82, 0xac, 0xff]);
console.log(isUtf8(bytes.subarray(0, 6)), isUtf8(bytes), isAscii(Buffer.from('abc')), isAscii(bytes));
console.log(isUtf8(new Uint8Array([0xed, 0xa0, 0x80])), isUtf8(new ArrayBuffer(0)), isUtf8(new Uint8Array([0xc0, 0x80])));
const ab = new Uint8Array([0x61, 0x62, 0x63, 0x64]).buffer;
const view = Buffer.from(ab, 1, 2);
view[0] = 0x42;
console.log(view.toString(), Buffer.from(ab).toString(), Buffer.from(new SharedArrayBuffer(2)).length, Buffer.from(ab, 4).length);
try { Buffer.from(ab, 5); } catch (e) { console.log(e.code, e.message); }
