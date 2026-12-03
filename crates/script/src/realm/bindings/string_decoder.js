// src/string_decoder.cc. `encodings` is indexed by Node's `enum encoding`.
// decode and flush are Rust (realm/encoding.rs); decode hands back a pair
// when it finished a character from the previous chunk, joined here as
// String::Concat joins it.
define('string_decoder', (env) => {
  const natives = env.natives.string_decoder;
  return {
    encodings: ['ascii', 'utf8', 'base64', 'utf16le', 'latin1', 'hex', 'buffer', 'base64url'],
    kIncompleteCharactersStart: 0,
    kIncompleteCharactersEnd: 4,
    kMissingBytes: 4,
    kBufferedBytes: 5,
    kEncodingField: 6,
    kNumFields: 7,
    kSize: natives.kSize,
    decode(state, chunk) {
      const decoded = natives.decode(state, chunk);
      return typeof decoded === 'string' ? decoded : decoded[0] + decoded[1];
    },
    flush: natives.flush,
  };
});
