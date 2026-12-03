// src/node_buffer.cc. The byte work is Rust (realm/buffer.rs); what is left
// here needs no bytes.
define('buffer', (env) => {
  const natives = env.natives.buffer;
  const detachKeys = new WeakMap();
  for (const method of ['transfer', 'transferToFixedLength']) {
    const orig = ArrayBuffer.prototype[method];
    if (typeof orig === 'function') {
      Object.defineProperty(ArrayBuffer.prototype, method, {
        value: function (...args) {
          if (detachKeys.has(this)) throw new TypeError('Cannot detach ArrayBuffer');
          return orig.apply(this, args);
        },
        writable: true,
        enumerable: false,
        configurable: true,
      });
    }
  }
  return {
    ...natives,
    // Realm::set_buffer_prototype_object, for natives that make Buffers;
    // none here do.
    setBufferPrototype(proto) {
      if (proto === null || typeof proto !== 'object') throw new TypeError('prototype must be an object');
      env.bufferPrototype = proto;
    },
    // A fresh ArrayBuffer from the engine's allocator, so it counts toward
    // the heap limit. V8 leaves the bytes uninitialized; QuickJS zeroes them.
    createUnsafeArrayBuffer(size) {
      if (arguments.length !== 1) throw new RangeError('Invalid array buffer length');
      return new ArrayBuffer(size);
    },
    setDetachKey(ab, key) {
      if (ab !== null && typeof ab === 'object') {
        if (key === undefined) detachKeys.delete(ab);
        else detachKeys.set(ab, key);
      }
    },
  };
});
