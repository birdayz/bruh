// Node's startup, as its C++ embedder performs it (src/node_realm.cc,
// src/api/environment.cc): the per-context scripts, then the realm loader
// with `internalBinding`. `natives` is the Rust half; it never leaves this
// closure. Bindings come from `bindings.js`.
(natives) => {
  'use strict';
  const { compile, ids, version } = natives;
  const perContext = 'exports, primordials, privateSymbols, perIsolateSymbols';
  const primordials = Object.create(null);
  const privateSymbols = Object.create(null);
  const perIsolateSymbols = Object.create(null);
  // Node keeps these in V8 as private symbols; ordinary symbols are the
  // closest QuickJS has. Names follow src/env_properties.h.
  for (const name of [
    'arrow_message_private_symbol', 'contextify_context_private_symbol', 'decorated_private_symbol',
    'transfer_mode_private_symbol', 'host_defined_option_symbol', 'js_transferable_wrapper_private_symbol',
    'entry_point_module_private_symbol', 'entry_point_promise_private_symbol', 'module_source_private_symbol',
    'module_export_names_private_symbol', 'module_circular_visited_private_symbol', 'module_export_private_symbol',
    'module_parent_private_symbol', 'module_first_parent_private_symbol', 'napi_type_tag', 'napi_wrapper',
    'untransferable_object_private_symbol', 'exit_info_private_symbol', 'promise_trace_id', 'source_map_data_private_symbol',
    'empty_context_frame_sentinel_symbol', 'ffi_pointer_address_private_symbol', 'module_last_parent_private_symbol',
  ]) privateSymbols[name] = Symbol(name);
  // PER_ISOLATE_SYMBOL_PROPERTIES, by the names JavaScript sees.
  for (const name of [
    'fs_use_promises_symbol', 'async_id_symbol', 'handle_onclose', 'no_message_symbol',
    'messaging_deserialize_symbol', 'messaging_transfer_symbol', 'messaging_clone_symbol',
    'messaging_transfer_list_symbol', 'oninit', 'owner_symbol', 'onpskexchange',
    'resource_symbol', 'trigger_async_id_symbol', 'source_text_module_default_hdo',
    'vm_context_no_contextify', 'vm_dynamic_import_default_internal', 'vm_dynamic_import_main_context_default',
    'vm_dynamic_import_missing_flag', 'vm_dynamic_import_no_callback', 'entry_point_module_private_symbol',
    'ffi_sb_shared_buffer_symbol', 'ffi_sb_invoke_slow_symbol', 'ffi_sb_arguments_symbol', 'ffi_sb_return_symbol',
    'constructor_key_symbol', 'imported_cjs_symbol', 'builtin_source_text_module_hdo', 'embedder_module_hdo',
  ]) perIsolateSymbols[name] = Symbol(name);

  const perContextExports = Object.create(null);
  for (const id of ['internal/per_context/primordials', 'internal/per_context/domexception', 'internal/per_context/messageport']) {
    compile(id, perContext)(perContextExports, primordials, privateSymbols, perIsolateSymbols);
  }

  // src/node_process_object.cc: what the process object holds before
  // internal/bootstrap/node.js adds its methods.
  // An instance of a constructor named `process`, as V8's FunctionTemplate
  // makes it; bootstrap gives its prototype EventEmitter.prototype.
  const process = new ({ process: function () {} }.process)();
  const readonly = (name, value) => Object.defineProperty(process, name, { __proto__: null, value, enumerable: true, writable: false, configurable: true });
  const semver = version.replace(/^v/, '');
  readonly('version', version);
  readonly('versions', { node: semver, bruh: '1' });
  readonly('arch', natives.arch);
  readonly('platform', natives.platform);
  readonly('release', { name: 'node' });
  readonly('pid', natives.pid);
  // Environment::exit_info(): [kExiting, kExitCode, kHasExitCode].
  Object.defineProperty(process, privateSymbols.exit_info_private_symbol, { __proto__: null, value: new Int32Array(3) });
  process.title = 'bruh';
  process.argv = ['bruh', 'script'];
  process.execArgv = [];
  process.execPath = 'node';
  const bindings = BINDINGS_JS;
  const env = { sources: new Map(), natives, primordials, privateSymbols, perIsolateSymbols, perContextExports, process, ids, compile, version };
  const binding = bindings(env);
  const getLinkedBinding = (name) => { throw new Error(`No such binding: ${name}`); };
  compile('internal/bootstrap/realm', 'process, getLinkedBinding, getInternalBinding, primordials')(
    process, getLinkedBinding, binding.get, primordials);
  const { BuiltinModule } = binding.loaders.require('internal/bootstrap/realm');

  // PrincipalRealm::BootstrapRealm (src/node_realm.cc): Node's bootstrap
  // scripts, then the process.env proxy; then the steps of
  // prepareMainThreadExecution (internal/process/pre_execution.js) that
  // apply to a script, as an embedder's main script would run them.
  {
    const internalRequire = binding.loaders.require;
    const bootstrap = (id) => compile(id, 'process, require, internalBinding, primordials')(
      process, internalRequire, binding.get, primordials);
    bootstrap('internal/bootstrap/node');
    bootstrap('internal/bootstrap/web/exposed-wildcard');
    bootstrap('internal/bootstrap/web/exposed-window-or-worker');
    // The network is outside a script's modules (RFC 0024): fetch stays a
    // global, as code and Node's tests expect, and refuses.
    Object.defineProperty(globalThis, 'fetch', {
      __proto__: null, writable: true, enumerable: true, configurable: true,
      value: { fetch(input, init = undefined) { return Promise.reject(env.accessDenied('Net', `${input}`)); } }.fetch,
    });
    (MAIN_THREAD_JS)(process, internalRequire, binding.get, primordials, natives);
    bootstrap('internal/bootstrap/switches/does_own_process_state');
    // src/node_env_var.cc semantics over the script's own copy of bruh's
    // environment: values become strings, deletion removes. Writes reach this
    // script and the processes it starts, never bruh's own environment.
    // The interceptors of CreateEnvProxyTemplate over the script's copy:
    // symbols read as undefined and cannot be set (their string conversion
    // throws, as ToString does), deletion always succeeds, and only plain
    // data descriptors define.
    const invalidDefine = (message) => {
      const error = new TypeError(message);
      error.code = 'ERR_INVALID_OBJECT_DEFINE_PROPERTY';
      return error;
    };
    const envStore = Object.fromEntries(natives.env);
    env.getenv = (key) => (Object.prototype.hasOwnProperty.call(envStore, key) ? envStore[key] : undefined);
    process.env = new Proxy(envStore, {
      __proto__: null,
      get(target, key, receiver) {
        if (typeof key === 'symbol') return undefined;
        return Reflect.get(target, key, receiver);
      },
      set(target, key, value) {
        const name = `${key}`;
        if (name !== '') target[name] = `${value}`;
        return true;
      },
      deleteProperty(target, key) {
        if (typeof key === 'string') delete target[key];
        return true;
      },
      defineProperty(target, key, descriptor) {
        if ('value' in descriptor) {
          if (!('writable' in descriptor) || !('enumerable' in descriptor) || !('configurable' in descriptor) ||
              !descriptor.configurable || !descriptor.enumerable || !descriptor.writable) {
            throw invalidDefine(`'process.env' only accepts a configurable, writable, and enumerable data descriptor`);
          }
          const name = `${key}`;
          if (name !== '') target[name] = `${descriptor.value}`;
          return true;
        }
        if ('get' in descriptor || 'set' in descriptor) {
          throw invalidDefine(`'process.env' does not accept an accessor(getter/setter) descriptor`);
        }
        throw invalidDefine(`'process.env' only accepts a configurable, writable, and enumerable data descriptor`);
      },
    });
    // prepareExecution, in its order, for the steps a script has: not the
    // inspector, the permission model, IPC channels, signal handlers or the
    // module loaders (bruh loads modules itself).
    const { getOptionValue } = internalRequire('internal/options');
    const { exposeLazyInterfaces, defineReplaceableLazyAttribute } = internalRequire('internal/util');
    // patchProcessObject(false).
    binding.get('process_methods').patchProcessObject(process);
    Object.defineProperty(process, 'argv0', { __proto__: null, enumerable: true, configurable: false, value: process.argv[0] });
    process.exitCode = undefined;
    process._exiting = false;
    process.argv[0] = process.execPath;
    internalRequire('internal/console/constructor').initializeGlobalConsole(internalRequire('internal/console/global'));
    // setupNavigator.
    if (!getOptionValue('--no-experimental-global-navigator')) {
      exposeLazyInterfaces(globalThis, 'internal/navigator', ['Navigator']);
      defineReplaceableLazyAttribute(globalThis, 'internal/navigator', ['navigator'], false);
    }
    // setupWarningHandler.
    if (getOptionValue('--warnings') && process.env.NODE_NO_WARNINGS !== '1') {
      process.on('warning', internalRequire('internal/process/warning').onWarning);
    }
    // setupWebsocket, setupEventsource.
    if (getOptionValue('--no-experimental-websocket')) {
      delete globalThis.WebSocket;
      delete globalThis.CloseEvent;
    }
    if (!getOptionValue('--experimental-eventsource')) delete globalThis.EventSource;
    // setupDebugEnv.
    internalRequire('internal/util/debuglog').initializeDebugEnv(process.env.NODE_DEBUG);
    // initializeReport.
    Object.defineProperty(process, 'report', {
      __proto__: null, enumerable: true, configurable: true,
      get() { return internalRequire('internal/process/report').report; },
    });
    // initializeDeprecations, without --pending-deprecation.
    {
      const utilBinding = binding.get('util');
      const types = internalRequire('internal/util/types');
      for (const name of ['isArrayBuffer', 'isArrayBufferView', 'isAsyncFunction', 'isDataView', 'isDate', 'isExternal',
        'isMap', 'isMapIterator', 'isNativeError', 'isPromise', 'isRegExp', 'isSet', 'isSetIterator', 'isTypedArray',
        'isUint8Array', 'isAnyArrayBuffer']) {
        utilBinding[name] = types[name];
      }
    }
    binding.get('performance').markBootstrapComplete();
  }

  // The public loader: built-in modules, and `.json` files read through the
  // gated filesystem (as `node -e "require('./data.json')"` loads them).
  const jsonCache = new Map();
  function require(name) {
    if (typeof name !== 'string') throw new TypeError(`The "id" argument must be of type string. Received ${typeof name}`);
    const scheme = name.startsWith('node:');
    if (!scheme && (name.startsWith('./') || name.startsWith('../') || name.startsWith('/')) && name.endsWith('.json')) {
      const path = BuiltinModule.map.get('path').compileForPublicLoader();
      const fs = BuiltinModule.map.get('fs').compileForPublicLoader();
      const resolved = path.resolve(process.cwd(), name);
      if (jsonCache.has(resolved)) return jsonCache.get(resolved);
      let text;
      try {
        text = fs.readFileSync(name, 'utf8');
      } catch (err) {
        if (err && err.code === 'ENOENT') {
          const error = new Error(`Cannot find module '${name}'`);
          error.code = 'MODULE_NOT_FOUND';
          throw error;
        }
        throw err;
      }
      const parsed = JSON.parse(text.charCodeAt(0) === 0xfeff ? text.slice(1) : text);
      jsonCache.set(resolved, parsed);
      return parsed;
    }
    const id = scheme ? name.slice(5) : name;
    const ok = scheme ? BuiltinModule.canBeRequiredByUsers(id) : BuiltinModule.canBeRequiredWithoutScheme(id);
    if (!ok) {
      const error = new Error(`Cannot find module '${name}'`);
      error.code = scheme ? 'ERR_UNKNOWN_BUILTIN_MODULE' : 'MODULE_NOT_FOUND';
      throw error;
    }
    return BuiltinModule.map.get(id).compileForPublicLoader();
  }
  Object.defineProperty(globalThis, 'require', { value: require, writable: true, configurable: true, enumerable: false });
  // Sources of the code bruh runs, by the file name its stack frames show,
  // for what V8 answers from a script's source (errors.getErrorSourcePositions).
  Object.defineProperty(globalThis, Symbol.for('bruh.node.registerSource'), {
    value: (name, source, lineOneOffset = 0) => { env.sources.set(`${name}`, { text: `${source}`, lineOneOffset }); },
  });
  // What `import 'node:fs'` loads through, whatever a script does to `require`.
  Object.defineProperty(globalThis, Symbol.for('bruh.node.require'), { value: require });
  // Binding properties the library read and no binding has, for tests.
  Object.defineProperty(globalThis, Symbol.for('bruh.node.missing'), { value: () => [...binding.missing].sort() });
  return {
    require, missing: () => [...binding.missing].sort(), loop: env.loop, complete: env.complete, event: env.event,
    internalBinding: binding.get, internalRequire: binding.loaders.require, env,
  };
}
