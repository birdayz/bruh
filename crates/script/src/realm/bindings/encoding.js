// src/encoding_binding.cc. encodeInto reports (read, written) through
// encodeIntoResults, a Uint32Array the binding owns, as Node's does.
define('encoding_binding', (env) => {
  const natives = env.natives.encoding_binding;
  const encodeIntoResults = new Uint32Array(2);
  return {
    encodeIntoResults,
    encodeInto(source, dest) { natives.encodeInto(source, dest, encodeIntoResults); },
    encodeUtf8String: natives.encodeUtf8String,
    decodeUTF8: natives.decodeUTF8,
    toASCII: natives.toASCII,
    toUnicode: natives.toUnicode,
  };
});
