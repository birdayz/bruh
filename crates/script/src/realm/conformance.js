// Test-only: what `node test/parallel/x.js` provides around a test file that
// is not Node's library — its CommonJS loader for files on disk (Node's
// lib/internal/modules/cjs/loader.js needs the fs and contextify bindings, so
// files under node/test are loaded here instead), `module.createRequire`,
// and the end of a run: uncaught errors, unhandled rejections and
// process 'exit', as src/node.cc and lib/internal/process/execution.js do.
// `host` is the Rust half in conformance.rs; it only reads vendored files.
(host) => {
  'use strict';
  const builtinRequire = globalThis[Symbol.for('bruh.node.require')];
  const path = builtinRequire('node:path');
  const cache = Object.create(null);
  const wrapperParams = 'exports, require, module, __filename, __dirname';

  function notFound(request, parent) {
    const error = new Error(`Cannot find module '${request}'${parent ? `\nRequire stack:\n- ${parent}` : ''}`);
    error.code = 'MODULE_NOT_FOUND';
    error.requireStack = parent ? [parent] : [];
    return error;
  }

  const isFile = (p) => host.kind(p) === 'file';
  function tryExtensions(p) {
    for (const ext of ['.js', '.json']) if (isFile(p + ext)) return p + ext;
    return null;
  }
  function tryDirectory(p) {
    if (host.kind(p) !== 'dir') return null;
    const pkg = path.join(p, 'package.json');
    if (isFile(pkg)) {
      let main;
      try { main = JSON.parse(host.read(pkg)).main; } catch { main = undefined; }
      if (typeof main === 'string') {
        const target = path.resolve(p, main);
        const found = (isFile(target) && target) || tryExtensions(target) || tryExtensions(path.join(target, 'index'));
        if (found) return found;
      }
    }
    return tryExtensions(path.join(p, 'index'));
  }
  const tryPath = (p) => (isFile(p) && p) || tryExtensions(p) || tryDirectory(p);

  // lib/internal/modules/cjs/loader.js Module._resolveFilename, for the
  // cases test files use: built-ins, relative and absolute paths, and
  // node_modules directories up the tree.
  function resolve(request, parent) {
    if (typeof request !== 'string') {
      const error = new TypeError(`The "id" argument must be of type string. Received ${typeof request}`);
      error.code = 'ERR_INVALID_ARG_TYPE';
      throw error;
    }
    if (request === 'module' || request === 'node:module') return 'module';
    if (request.startsWith('node:') || host.builtin(request)) return request;
    const from = parent ? path.dirname(parent) : host.cwd();
    let found = null;
    if (request.startsWith('./') || request.startsWith('../') || request === '.' || request === '..' || path.isAbsolute(request)) {
      found = tryPath(path.resolve(from, request));
    } else {
      for (let dir = from; ; dir = path.dirname(dir)) {
        if (path.basename(dir) !== 'node_modules') {
          found = tryPath(path.join(dir, 'node_modules', request));
          if (found) break;
        }
        if (dir === path.dirname(dir)) break;
      }
    }
    if (!found) throw notFound(request, parent);
    return found;
  }

  function Module(id, parent) {
    this.id = id;
    this.path = path.dirname(id);
    this.exports = {};
    this.filename = id;
    this.loaded = false;
    this.children = [];
    this.parent = parent;
    this.paths = [];
  }

  function makeRequire(module) {
    const require = (request) => load(resolve(request, module && module.filename), module);
    require.resolve = (request) => resolve(request, module && module.filename);
    require.cache = cache;
    require.main = main;
    return require;
  }

  function load(id, parent) {
    if (id === 'module') return moduleBuiltin;
    if (!path.isAbsolute(id)) return builtinRequire(id);
    const cached = cache[id];
    if (cached) return cached.exports;
    const module = new Module(id, parent);
    if (!main) main = module;
    cache[id] = module;
    if (parent) parent.children.push(module);
    try {
      const source = host.read(id);
      const cjsOffset = id.endsWith('.json') || id.endsWith('.mjs') ? 0 : `(function (${wrapperParams}) {`.length;
      globalThis[Symbol.for('bruh.node.registerSource')](id, source, cjsOffset);
      if (id.endsWith('.json')) {
        module.exports = JSON.parse(source);
      } else if (id.endsWith('.mjs')) {
        throw Object.assign(new Error(`require() of ES module ${id} is not supported by the conformance loader`), { code: 'ERR_REQUIRE_ESM' });
      } else {
        const fn = host.compile(source.replace(/^#!.*/, ''), id, wrapperParams);
        fn.call(module.exports, module.exports, makeRequire(module), module, id, path.dirname(id));
      }
    } catch (error) {
      delete cache[id];
      throw error;
    }
    module.loaded = true;
    return module.exports;
  }

  let main;
  const fileOf = (from) => {
    if (typeof from === 'string' && from.startsWith('file:')) return decodeURIComponent(from.slice(7));
    if (from && typeof from === 'object' && from.href) return decodeURIComponent(from.pathname);
    return from;
  };
  // `module.createRequire`, the one part of the module built-in test files use.
  const moduleBuiltin = {
    createRequire(from) {
      const filename = fileOf(from);
      return makeRequire({ filename, children: [] });
    },
    builtinModules: host.publicIds,
    isBuiltin: (name) => name === 'module' || name === 'node:module' || Boolean(host.builtin(name)),
  };

  const process = () => globalThis.process;
  const listeners = (name) => {
    const p = process();
    return p && typeof p.listenerCount === 'function' ? p.listenerCount(name) : 0;
  };
  const emit = (...args) => {
    const p = process();
    return p && typeof p.emit === 'function' ? p.emit(...args) : false;
  };

  return {
    module: moduleBuiltin,
    // A test file run as `node file`: process.argv names it.
    prepare(filename) {
      const p = process();
      if (p && typeof p === 'object') {
        // Children of `process.execPath` are a real node.
        if (host.execPath) {
          try { p.execPath = host.execPath; } catch {}
        }
        try { p.argv = [p.execPath || 'node', filename]; } catch {}
        try {
          const head = host.read(filename).slice(0, 512);
          if (/^\/\/ Flags:.*--no-warnings/m.test(head)) {
            p.removeAllListeners?.('warning');
          }
        } catch {}
      }
    },
    runMain(filename) { main = undefined; load(filename, null); },
    requireFile(filename) { return load(filename, null); },
    // An exception nothing caught: 'uncaughtException' listeners handle it,
    // as process._fatalException does; otherwise the run fails.
    uncaught(error, origin = 'uncaughtException') {
      // node::errors::TriggerUncaughtException hands it to
      // process._fatalException (internal/process/execution.js).
      const p = process();
      if (p && typeof p._fatalException === 'function') {
        if (p._fatalException(error, origin === 'unhandledRejection') === true) return true;
        if (p.exitCode === 0) {
          p.exit(0);
          return true;
        }
        return false;
      }
      if (listeners('uncaughtException') > 0) {
        emit('uncaughtException', error, origin);
        return true;
      }
      return false;
    },
    // The loop is empty; listeners may schedule more work.
    beforeExit() {
      const p = process();
      if (p && typeof p.emit === 'function') emit('beforeExit', p.exitCode ?? 0);
    },
    // Exit code once the loop has stayed empty, after 'exit'.
    exit() {
      const p = process();
      if (!p || typeof p.emit !== 'function') return 0;
      const code = p.exitCode ?? 0;
      p._exiting = true;
      emit('exit', code);
      return p.exitCode ?? code;
    },
    describe(error) {
      if (error instanceof Error || (error && typeof error === 'object' && 'message' in error)) {
        const name = error.name || 'Error';
        const code = error.code ? ` [${error.code}]` : '';
        const where = String(error.stack || '').split('\n').find((line) => line.trim().startsWith('at ')) || '';
        return `${name}${code}: ${String(error.message).split('\n')[0]}${where ? ` (${where.trim()})` : ''}`;
      }
      try { return `thrown: ${String(error)}`; } catch { return 'thrown: <unprintable>'; }
    },
  };
}
