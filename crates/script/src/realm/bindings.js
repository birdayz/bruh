// The registry behind `internalBinding(name)`. Each file in `bindings/`
// calls `define(name, factory)`; a factory runs once, on first use, with
// `env` (natives, primordials, the process object, ...). A property a binding
// does not have reads as undefined, as an absent V8 property would, and is
// recorded so tests can name what the library asked for and did not get.
(env) => {
  'use strict';
  const factories = Object.create(null);
  const made = Object.create(null);
  const missing = new Set();
  const loaders = { internalBinding: undefined, require: undefined };
  // Host calls a binding awaits, by id: `callback(ok, meta, bytes)`.
  env.pending = new Map();
  env.complete = (id, ok, meta, bytes) => {
    const callback = env.pending.get(id);
    env.pending.delete(id);
    // From the loop, as MakeCallback: an exception is uncaught.
    if (callback) env.loop.makeCallback(() => callback(ok, JSON.parse(meta), bytes));
  };
  // Host handles (running children) by id: `listener(kind, meta, bytes)`.
  // A binding counts the handles that keep the loop alive in
  // `env.loop.handle[3]`, as libuv counts referenced handles.
  env.handles = new Map();
  env.event = (handle, kind, meta, bytes) => {
    const listener = env.handles.get(handle);
    if (listener) env.loop.makeCallback(() => listener(kind, JSON.parse(meta), bytes));
  };
  const define = (name, factory) => { factories[name] = factory; };
  /*BINDING_FILES*/
  function get(name) {
    if (made[name]) return made[name];
    const factory = factories[name];
    const object = factory ? factory(env, loaders) : {};
    return made[name] = new Proxy(object, {
      get(target, key, receiver) {
        if (typeof key === 'string' && !(key in target) && key !== 'then') missing.add(`${name}.${key}`);
        return Reflect.get(target, key, receiver);
      },
    });
  }
  env.missing = missing;
  return { get, loaders, missing };
}
