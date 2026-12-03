// src/node_url.cc over the WHATWG parser in realm/url.rs (natives.url).
// Natives return `[href, ...components]`; the components go to
// `urlComponents` as BindingData::UpdateComponents writes them. Strings are
// made well-formed first, as Utf8Value replaces lone surrogates with U+FFFD.
define('url', (env) => {
  const n = env.natives.url;
  const urlComponents = new Uint32Array(9);
  const wellFormed = (value) => String.prototype.toWellFormed.call(value);
  const check = (ok, what) => {
    if (!ok) throw new Error(`Assertion failed: ${what}`);
  };
  // ThrowInvalidURL: ERR_INVALID_URL with `input`, and `base` when given.
  const invalidURL = (input, base) => {
    const error = new TypeError('Invalid URL');
    error.code = 'ERR_INVALID_URL';
    if (input !== undefined) error.input = input;
    if (base !== undefined) error.base = base;
    return error;
  };
  const take = (result) => {
    for (let i = 0; i < 9; i++) urlComponents[i] = result[i + 1];
    return result[0];
  };

  function parse(input, base, raiseException) {
    check(typeof input === 'string', 'args[0]->IsString()');
    input = wellFormed(input);
    if (typeof base === 'string') base = wellFormed(base);
    else base = undefined;
    const result = n.parse(input, base);
    if (result === undefined) {
      if (raiseException === true) throw invalidURL(input, base);
      return undefined;
    }
    return take(result);
  }

  function canParse(input, base) {
    // The fast paths convert with ToString; the slow one CHECKs a string.
    input = wellFormed(`${input}`);
    if (arguments.length > 1) {
      return n.canParse(input, typeof base === 'string' ? wellFormed(base) : wellFormed(`${base}`));
    }
    return n.canParse(input, undefined);
  }

  function update(href, action, value) {
    check(typeof href === 'string', 'args[0]->IsString()');
    check(typeof action === 'number', 'args[1]->IsNumber()');
    check(typeof value === 'string', 'args[2]->IsString()');
    const result = n.update(wellFormed(href), action >>> 0, wellFormed(value));
    if (result === false) return false;
    return take(result);
  }

  function format(href, hash, unicode, search, auth) {
    check(arguments.length > 4, 'args.Length() > 4');
    check(typeof href === 'string', 'args[0]->IsString()');
    return n.format(wellFormed(href), hash === true, unicode === true, search === true, auth === true);
  }

  function getOrigin(input) {
    check(typeof input === 'string', 'args[0]->IsString()');
    const origin = n.getOrigin(wellFormed(input));
    if (origin === undefined) throw invalidURL();
    return origin;
  }

  function domainToASCII(input) {
    check(typeof input === 'string', 'args[0]->IsString()');
    return n.domainToASCII(wellFormed(input));
  }

  function domainToUnicode(input) {
    check(typeof input === 'string', 'args[0]->IsString()');
    return n.domainToUnicode(wellFormed(input));
  }

  function pathToFileURL(input, windows, hostname) {
    check(arguments.length >= 2, 'args.Length() >= 2');
    check(typeof input === 'string', 'args[0]->IsString()');
    check(typeof windows === 'boolean', 'args[1]->IsBoolean()');
    input = wellFormed(input);
    check(input.length > 0, '!input_str.empty()');
    if (windows && hostname !== undefined) {
      check(typeof hostname === 'string', 'args[2]->IsString()');
      hostname = wellFormed(hostname);
    } else {
      hostname = undefined;
    }
    const result = n.pathToFileURL(input, windows, hostname);
    if (result === 1) throw invalidURL(input);
    if (result === 2) throw invalidURL(input, hostname);
    return take(result);
  }

  return {
    urlComponents,
    parse, canParse, update, format, getOrigin,
    domainToASCII, domainToUnicode, pathToFileURL,
  };
});
