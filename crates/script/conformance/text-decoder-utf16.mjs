// TextDecoder('utf-16le'): Node's ICU converter.
const bytes = (a) => new Uint8Array(a);
const u16 = new TextDecoder('utf-16le');
console.log(u16.encoding, JSON.stringify(u16.decode(bytes([0xff, 0xfe, 0x61, 0x00]))));
console.log(JSON.stringify(u16.decode(bytes([0x3d, 0xd8]), { stream: true }) + u16.decode(bytes([0x00, 0xde]))));
console.log(JSON.stringify(u16.decode(bytes([0x41, 0x00, 0x3d, 0xd8]))), JSON.stringify(u16.decode(bytes([0x41, 0x00, 0x42]))));
