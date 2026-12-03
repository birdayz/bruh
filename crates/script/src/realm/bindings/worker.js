// src/node_worker.cc, src/heap_utils.cc and src/node_report_module.cc.
//
// worker: a script is the main thread and owns its process state; it cannot
// start a Worker (no second interpreter thread), so the constructor refuses.
// heap_utils: QuickJS has no heap snapshots or embedder graph; the calls
// throw ERR_FEATURE_UNAVAILABLE_ON_PLATFORM. report: the settings are kept,
// `getReport` describes this runtime, and `writeReport` (a file) refuses.
{
  const unavailable = (feature) => {
    const error = new TypeError(`The feature ${feature} is unavailable on the current platform, which is being used to run Node.js`);
    error.code = 'ERR_FEATURE_UNAVAILABLE_ON_PLATFORM';
    return error;
  };
  define('worker', () => ({
    isMainThread: true,
    ownsProcessState: true,
    isInternalThread: false,
    threadName: '',
    threadId: 0,
    resourceLimits: undefined,
    Worker: function Worker() { throw unavailable('worker_threads.Worker'); },
    getEnvMessagePort() { return undefined; },
    // node_worker.h ResourceLimitIndex.
    kMaxYoungGenerationSizeMb: 0, kMaxOldGenerationSizeMb: 1, kCodeRangeSizeMb: 2, kStackSizeMb: 3,
    kTotalResourceLimitCount: 4,
  }));

  // src/node_contextify.cc: vm contexts use a secondary QuickJS context in
  // the same runtime (own built-in constructors/prototypes, no host bindings).
  define('contextify', (env) => {
    const contextSymbol = env.privateSymbols.contextify_context_private_symbol;
    const noContextify = env.perIsolateSymbols.vm_context_no_contextify;
    class ContextifyScript {
      #code;
      #filename;
      constructor(code, filename, _lineOffset, _columnOffset, cachedData, _produceCachedData, _parsingContext, _hostDefinedOptionId) {
        this.#code = `${code}`;
        this.#filename = `${filename}`;
        if (cachedData !== undefined) this.cachedDataRejected = true;
        env.natives.util.evalInContext(null, this.#code, this.#filename, true, null);
      }
      runInContext(contextifiedObject, _timeout, _displayErrors, _breakOnSigint, _breakFirstLine) {
        const subId = contextifiedObject === null ? null : contextifiedObject[contextSymbol];
        return env.natives.util.evalInContext(subId ?? null, this.#code, this.#filename, false, contextifiedObject);
      }
      createCachedData() { throw unavailable('vm.Script.prototype.createCachedData'); }
    }
    return {
      ContextifyScript,
      makeContext(contextObject) {
        const id = env.natives.util.createContext();
        const target = contextObject === noContextify ? {} : contextObject;
        Object.defineProperty(target, contextSymbol, { __proto__: null, value: id, configurable: true });
        return target;
      },
      compileFunction(code, filename, _lineOffset, _columnOffset, _cachedData, _produceCachedData, _parsingContext, _contextExtensions, params) {
        const argList = Array.isArray(params) ? params.join(', ') : '';
        const fn = env.natives.util.evalInContext(null, `(function(${argList}) {\n${code}\n})`, `${filename}`, false, null);
        return { function: fn, cacheRejected: false };
      },
      compileFunctionForCJSLoader(code, filename) {
        const fn = env.natives.util.evalInContext(
          null,
          `(function (exports, require, module, __filename, __dirname) { ${code}\n});`,
          `${filename}`,
          false,
          null,
        );
        return { function: fn, cacheKey: null };
      },
      containsModuleSyntax() { return false; },
      startSigintWatchdog() {},
      stopSigintWatchdog() { return false; },
      watchdogHasPendingSigint() { return false; },
      measureMemory() { throw unavailable('vm.measureMemory'); },
      constants: { measureMemory: { mode: { SUMMARY: 0, DETAILED: 1 }, execution: { DEFAULT: 0, EAGER: 1 } } },
    };
  });

  // src/node_modules.cc: package.json lookups read files, which a script
  // does only through the gated fs operations; the compile cache is off.
  define('modules', (env) => {
    const read = (name) => (path) => { throw env.accessDenied('FileSystemRead', `${path}`); };
    return {
      readPackageJSON: read('readPackageJSON'),
      parsePackageJSON() { return undefined; },
      getNearestParentPackageJSONType: read('getNearestParentPackageJSONType'),
      getNearestParentPackageJSON: read('getNearestParentPackageJSON'),
      getPackageScopeConfig: read('getPackageScopeConfig'),
      getPackageType: read('getPackageType'),
      enableCompileCache() { return [3]; },
      getCompileCacheDir() { return ''; },
      flushCompileCache() {},
      getCompileCacheEntry() { return undefined; },
      saveCompileCacheEntry() {},
      compileCacheStatus: ['FAILED', 'ENABLED', 'ALREADY_ENABLED', 'DISABLED'],
      cachedCodeTypes: { __proto__: null, kCommonJS: 0, kESM: 1, kStrippedTypeScript: 2 },
      moduleFormats: { __proto__: null, kCommonJS: 0, kModule: 1 },
    };
  });

  // src/node_wasm_web_api.cc: QuickJS has no WebAssembly to stream into.
  define('wasm_web_api', () => ({ setImplementation() {} }));

  // src/node_v8.cc over QuickJS's memory accounting (natives.process.heap):
  // the heap statistics V8 reports, with one heap where V8 has spaces. V8
  // flags, profilers and heap-limit snapshots have no QuickJS equivalent.
  define('v8', (env) => {
    const heapStatisticsBuffer = new Float64Array(15);
    const heapCodeStatisticsBuffer = new Float64Array(4);
    const heapSpaceStatisticsBuffer = new Float64Array(4);
    let peak = 0;
    function GCProfiler() {}
    GCProfiler.prototype.start = function start() {};
    GCProfiler.prototype.stop = function stop() { return undefined; };
    return {
      heapStatisticsBuffer, heapCodeStatisticsBuffer, heapSpaceStatisticsBuffer,
      cachedDataVersionTag() { return 0; },
      setHeapSnapshotNearHeapLimit() {},
      setHeapProfileNearHeapLimit() {},
      updateHeapStatisticsBuffer() {
        const [total, used, external, , limit] = env.natives.process.heap();
        peak = Math.max(peak, total);
        heapStatisticsBuffer.set([total, 0, total, limit > 0 ? Math.max(0, limit - used) : 0, used,
          limit > 0 ? limit : 0, total, peak, 0, 1, 0, 0, 0, external, total]);
      },
      updateHeapCodeStatisticsBuffer() { heapCodeStatisticsBuffer.fill(0); },
      updateHeapSpaceStatisticsBuffer(index) {
        if (index === 2) {
          const [total, used, , , limit] = env.natives.process.heap();
          heapSpaceStatisticsBuffer.set([total, used, limit > 0 ? Math.max(0, limit - used) : 0, total]);
        } else {
          heapSpaceStatisticsBuffer.fill(0);
        }
      },
      getCppHeapStatistics() { throw unavailable('v8.getCppHeapStatistics'); },
      kHeapSpaces: ['read_only_space', 'new_space', 'old_space', 'code_space', 'shared_space', 'trusted_space',
        'shared_trusted_space', 'new_large_object_space', 'large_object_space', 'code_large_object_space',
        'shared_large_object_space', 'shared_trusted_large_object_space', 'trusted_large_object_space'],
      kTotalHeapSizeIndex: 0, kTotalHeapSizeExecutableIndex: 1, kTotalPhysicalSizeIndex: 2, kTotalAvailableSize: 3,
      kUsedHeapSizeIndex: 4, kHeapSizeLimitIndex: 5, kMallocedMemoryIndex: 6, kPeakMallocedMemoryIndex: 7,
      kDoesZapGarbageIndex: 8, kNumberOfNativeContextsIndex: 9, kNumberOfDetachedContextsIndex: 10,
      kTotalGlobalHandlesSizeIndex: 11, kUsedGlobalHandlesSizeIndex: 12, kExternalMemoryIndex: 13, kTotalAllocatedBytes: 14,
      kCodeAndMetadataSizeIndex: 0, kBytecodeAndMetadataSizeIndex: 1, kExternalScriptSourceSizeIndex: 2,
      kCPUProfilerMetaDataSizeIndex: 3, kSpaceSizeIndex: 0, kSpaceUsedSizeIndex: 1, kSpaceAvailableSizeIndex: 2,
      kPhysicalSpaceSizeIndex: 3,
      setFlagsFromString() {},
      startCpuProfile() { throw unavailable('v8.startCpuProfile'); },
      stopCpuProfile() { throw unavailable('v8.startCpuProfile'); },
      startHeapProfile() { throw unavailable('v8.startHeapProfile'); },
      stopHeapProfile() { throw unavailable('v8.startHeapProfile'); },
      kSamplingNoFlags: 0, kSamplingForceGC: 1, kSamplingIncludeObjectsCollectedByMajorGC: 2,
      kSamplingIncludeObjectsCollectedByMinorGC: 4,
      // V8 keeps a string one byte per character when every character fits
      // in Latin-1, which is QuickJS's rule too.
      isStringOneByteRepresentation(string) {
        for (let i = 0; i < string.length; i++) if (string.charCodeAt(i) > 0xff) return false;
        return true;
      },
      getHashSeed() { return 0; },
      GCProfiler,
      detailLevel: { DETAILED: 1, BRIEF: 0 },
    };
  });

  define('heap_utils', () => ({
    buildEmbedderGraph() { throw unavailable('v8.getHeapSnapshot'); },
    triggerHeapSnapshot() { throw unavailable('v8.writeHeapSnapshot'); },
    createHeapSnapshotStream() { throw unavailable('v8.getHeapSnapshot'); },
  }));

  define('report', (env) => {
    const settings = {
      compact: false, excludeNetwork: false, excludeEnv: false, directory: '', filename: '', signal: 'SIGUSR2',
      reportOnFatalError: false, reportOnSignal: false, reportOnUncaughtException: false,
    };
    const accessor = (get, set, key) => ({ [get]() { return settings[key]; }, [set](value) { settings[key] = value; } });
    return {
      writeReport(event, trigger, file) {
        throw env.accessDenied('FileSystemWrite', typeof file === 'string' && file ? file : 'report');
      },
      getReport(error) {
        const { process } = env;
        const report = {
          header: {
            reportVersion: 5,
            event: 'JavaScript API',
            trigger: 'GetReport',
            nodejsVersion: process.version,
            wordSize: 64,
            arch: process.arch,
            platform: process.platform,
            componentVersions: process.versions,
            release: process.release,
            processId: process.pid,
            threadId: 0,
            commandLine: process.argv,
            networkInterfaces: [],
          },
          javascriptStack: {
            message: error === undefined ? 'No stack.' : String(error && error.message),
            stack: error && typeof error.stack === 'string' ? error.stack.split('\n').slice(1).map((line) => line.trim()) : ['Unavailable.'],
          },
          javascriptHeap: {},
          nativeStack: [],
          resourceUsage: {},
          libuv: [],
          workers: [],
          environmentVariables: settings.excludeEnv ? undefined : { ...process.env },
          sharedObjects: [],
        };
        return JSON.stringify(report, null, settings.compact ? 0 : 2);
      },
      ...accessor('getCompact', 'setCompact', 'compact'),
      ...accessor('getExcludeNetwork', 'setExcludeNetwork', 'excludeNetwork'),
      ...accessor('getExcludeEnv', 'setExcludeEnv', 'excludeEnv'),
      ...accessor('getDirectory', 'setDirectory', 'directory'),
      ...accessor('getFilename', 'setFilename', 'filename'),
      ...accessor('getSignal', 'setSignal', 'signal'),
      ...accessor('shouldReportOnFatalError', 'setReportOnFatalError', 'reportOnFatalError'),
      ...accessor('shouldReportOnSignal', 'setReportOnSignal', 'reportOnSignal'),
      ...accessor('shouldReportOnUncaughtException', 'setReportOnUncaughtException', 'reportOnUncaughtException'),
    };
  });
}
