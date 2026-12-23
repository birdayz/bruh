// The script tool's `text` parameter (docs/specs/scripting.md#text-blocks):
// named raw strings as the frozen global `T` and the `bruh` module's `text`
// export. Reading a name the call did not pass throws, listing those it did.
(function (blocks) {
  'use strict';
  const names = Object.keys(blocks);
  const target = {};
  for (const name of names) {
    Object.defineProperty(target, name, { value: blocks[name], enumerable: true });
  }
  Object.freeze(target);
  const passed = () => names.length
    ? `this call's text blocks: ${names.join(', ')}`
    : "this call passed no text blocks; pass them in the script tool's text parameter, {name: '...'}";
  // What awaiting, logging and serializing read: never a block's name.
  const ordinary = key => key === 'then' || key === 'toJSON' || key in Object.prototype;
  const T = new Proxy(target, {
    get(object, key, receiver) {
      if (typeof key === 'string' && !Object.prototype.hasOwnProperty.call(object, key) && !ordinary(key)) {
        throw new ReferenceError(`T.${key}: no text block named '${key}'; ${passed()}`);
      }
      return Reflect.get(object, key, receiver);
    },
  });
  Object.defineProperty(globalThis, Symbol.for('bruh.text'), { value: T });
  if (!('T' in globalThis)) {
    Object.defineProperty(globalThis, 'T', { value: T, enumerable: false, configurable: true });
  }
})
