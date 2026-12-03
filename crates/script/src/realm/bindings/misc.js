// Bindings that describe the embedder rather than do anything: build
// configuration, command-line options, tracing and snapshot hooks.
define('config', () => ({
  isDebugBuild: false, openSSLIsBoringSSL: false, hasOpenSSL: false, fipsMode: false,
  hasIntl: false, hasSmallICU: false, hasTracing: false, hasNodeOptions: true,
  hasInspector: false, noBrowserGlobals: false, bits: 64,
  getDefaultLocale() { return undefined; },
}));

// src/node_options.cc: every option at its default (cli_options.json,
// recorded from `node` with no flags).
define('options', (env) => {
  const values = Object.assign(Object.create(null), JSON.parse(env.natives.cliOptions));
  return {
    getCLIOptionsValues() { return values; },
    getCLIOptionsInfo() {
      const options = new Map();
      for (const [name, val] of Object.entries(values)) {
        if (!/^--?[a-zA-Z0-9._-]+$/.test(name)) continue;
        const type = typeof val === 'boolean' ? 2 : Array.isArray(val) ? 7 : typeof val === 'number' ? 3 : 5;
        options.set(name, { envVarSettings: 0, type });
      }
      options.set('--perf-basic-prof', { envVarSettings: 0, type: 1 });
      options.set('--stack-trace-limit', { envVarSettings: 0, type: 1 });
      options.set('--require', { envVarSettings: 0, type: 7 });
      const aliases = new Map([['-r', ['--require']]]);
      return { options, aliases };
    },
    getOptionsAsFlags() { return []; },
    getEmbedderOptions() {
      return { shouldNotRegisterESMLoader: true, noGlobalSearchPaths: true, noBrowserGlobals: false, hasEmbedderPreload: false };
    },
    getEnvOptionsInputType() { return new Map(); },
    getNamespaceOptionsInputType() { return new Map(); },
    parseNodeOptionsEnvVar() { return []; },
    envSettings: { kAllowedInEnvvar: 0, kDisallowedInEnvvar: 1 },
    types: { kNoOp: 0, kV8Option: 1, kBoolean: 2, kInteger: 3, kUInteger: 4, kString: 5, kHostPort: 6, kStringList: 7 },
    noGlobalSearchPaths: true, shouldNotRegisterESMLoader: true,
  };
});

define('symbols', (env) => env.perIsolateSymbols);

define('mksnapshot', () => ({
  setSerializeCallback() {}, setDeserializeCallback() {}, setDeserializeMainFunction() {},
  isBuildingSnapshotBuffer: new Uint8Array(1),
  anonymousMainPath: '__node_anonymous_main',
}));

define('trace_events', () => ({
  trace() {}, isTraceCategoryEnabled() { return false; }, getCategoryEnabledBuffer() { return new Uint8Array(1); },
  setTraceCategoryStateUpdateHandler() {}, usePerfetto: false, availableCategories: [],
}));
