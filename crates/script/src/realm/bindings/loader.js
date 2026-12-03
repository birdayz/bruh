// src/node_builtins.cc, src/module_wrap.cc: the built-in loader's natives.
define('builtins', (env, loaders) => ({
  builtinIds: env.ids,
  compileFunction(id) {
    return env.compile(id, 'exports, require, module, process, internalBinding, primordials');
  },
  setInternalLoaders(internalBinding, requireBuiltin) {
    loaders.internalBinding = internalBinding;
    loaders.require = requireBuiltin;
  },
  hasCachedBuiltins() { return true; },
  natives: new Proxy({}, { get: () => '' }),
  builtinCategories: { cannotBeRequired: [], canBeRequired: env.ids },
  // config.gypi as process.config shows it: a release build without ICU,
  // OpenSSL, the V8 sandbox, FFI or the TypeScript stripper.
  config: JSON.stringify({
    target_defaults: { cflags: [], default_configuration: 'Release', defines: [], include_dirs: [], libraries: [] },
    variables: {
      asan: 0, coverage: false, debug_node: false, icu_small: false, node_module_version: 147, node_shared: false,
      node_shared_openssl: false, node_use_amaro: false, node_use_dtls: false, node_use_ffi: false,
      node_use_openssl: false, node_use_quic: false, node_use_v8_platform: true, v8_enable_i18n_support: 0,
      v8_enable_sandbox: 0, v8_enable_temporal_support: 0, v8_use_perfetto: false,
    },
  }),
}));

define('module_wrap', () => ({
  ModuleWrap: class ModuleWrap {},
  kUninstantiated: 0, kInstantiating: 1, kInstantiated: 2, kEvaluating: 3, kEvaluationPhase: 3,
  kEvaluated: 4, kErrored: 5, kSourcePhase: 1,
  setImportModuleDynamicallyCallback() {},
  setInitializeImportMetaObjectCallback() {},
  createRequiredModuleFacade() { throw new Error('require(esm) is not supported in bruh scripts'); },
  throwIfPromiseRejected() {},
}));
