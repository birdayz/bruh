// src/async_wrap.cc and AsyncHooks in src/env.cc: the shared counters
// internal/async_hooks.js reads and writes, and the async id stack.
define('async_wrap', (env) => {
  const kInit = 0, kBefore = 1, kAfter = 2, kDestroy = 3, kPromiseResolve = 4, kTotals = 5,
    kCheck = 6, kStackLength = 7, kUsesExecutionAsyncResource = 8;
  const kExecutionAsyncId = 0, kTriggerAsyncId = 1, kAsyncIdCounter = 2, kDefaultTriggerAsyncId = 3;
  const fields = new Uint32Array(9);
  const ids = new Float64Array(4);
  let stack = new Float64Array(16 * 2);
  const resources = [];
  fields[kCheck] = 1;
  ids[kDefaultTriggerAsyncId] = -1;
  ids[kAsyncIdCounter] = 1;
  // The main script runs inside InternalCallbackScope {1, 0}.
  ids[kExecutionAsyncId] = 1;
  ids[kTriggerAsyncId] = 0;
  const hooks = { promiseHooks: [undefined, undefined, undefined, undefined] };
  const destroyed = [];
  const providers = [
    'NONE', 'DIRHANDLE', 'DNSCHANNEL', 'ELDHISTOGRAM', 'FILEHANDLE', 'FILEHANDLECLOSEREQ', 'BLOBREADER', 'FSEVENTWRAP',
    'FSREQCALLBACK', 'FSREQPROMISE', 'GETADDRINFOREQWRAP', 'GETNAMEINFOREQWRAP', 'HEAPSNAPSHOT', 'HTTP2SESSION',
    'HTTP2STREAM', 'HTTP2PING', 'HTTP2SETTINGS', 'HTTPINCOMINGMESSAGE', 'HTTPCLIENTREQUEST', 'LOCKS', 'DTLS_ENDPOINT',
    'DTLS_SESSION', 'JSSTREAM', 'MESSAGEPORT', 'PIPECONNECTWRAP', 'PIPESERVERWRAP', 'PIPEWRAP', 'PROCESSWRAP', 'PROMISE',
    'QUERYWRAP', 'QUIC_ENDPOINT', 'QUIC_LOGSTREAM', 'QUIC_SESSION', 'QUIC_STREAM', 'QUIC_UDP', 'SHUTDOWNWRAP', 'SIGNALWRAP',
    'STATWATCHER', 'STREAMPIPE', 'TCPCONNECTWRAP', 'TCPSERVERWRAP', 'TCPWRAP', 'TTYWRAP', 'UDPSENDWRAP', 'UDPWRAP',
    'SIGINTWATCHDOG', 'WORKER', 'WORKERCPUPROFILE', 'WORKERCPUUSAGE', 'WORKERHEAPPROFILE', 'WORKERHEAPSNAPSHOT',
    'WORKERHEAPSTATISTICS', 'WRITEWRAP', 'ZLIB',
  ];
  const Providers = Object.create(null);
  providers.forEach((name, index) => { Providers[name] = index; });
  return {
    // The stack JavaScript pushes onto directly; native pushes grow it.
    get async_ids_stack() { return stack; },
    async_hook_fields: fields,
    async_id_fields: ids,
    execution_async_resources: resources,
    constants: {
      kInit, kBefore, kAfter, kDestroy, kPromiseResolve, kTotals, kCheck, kStackLength, kUsesExecutionAsyncResource,
      kExecutionAsyncId, kTriggerAsyncId, kAsyncIdCounter, kDefaultTriggerAsyncId,
    },
    Providers,
    setupHooks(nativeHooks) { hooks.native = nativeHooks; },
    setCallbackTrampoline(callback) { hooks.trampoline = callback; },
    pushAsyncContext(asyncId, triggerAsyncId) {
      const offset = fields[kStackLength];
      if (offset * 2 >= stack.length) {
        const grown = new Float64Array(stack.length * 3);
        grown.set(stack);
        stack = grown;
      }
      stack[2 * offset] = ids[kExecutionAsyncId];
      stack[2 * offset + 1] = ids[kTriggerAsyncId];
      fields[kStackLength] += 1;
      ids[kExecutionAsyncId] = asyncId;
      ids[kTriggerAsyncId] = triggerAsyncId;
    },
    popAsyncContext(asyncId) {
      if (fields[kStackLength] === 0) return false;
      if (fields[kCheck] > 0 && ids[kExecutionAsyncId] !== asyncId) {
        throw new Error(`async hook stack has become corrupted (actual: ${ids[kExecutionAsyncId]}, expected: ${asyncId})`);
      }
      const offset = fields[kStackLength] - 1;
      ids[kExecutionAsyncId] = stack[2 * offset];
      ids[kTriggerAsyncId] = stack[2 * offset + 1];
      fields[kStackLength] = offset;
      if (resources.length > offset) resources.length = offset;
      return fields[kStackLength] > 0;
    },
    executionAsyncResource() { return undefined; },
    clearAsyncIdStack() {
      resources.length = 0;
      ids[kExecutionAsyncId] = 0;
      ids[kTriggerAsyncId] = 0;
      fields[kStackLength] = 0;
    },
    // AsyncWrap::EmitDestroy: destroy hooks run together on a later loop
    // turn (Environment's destroy_async_id_list).
    queueDestroyAsyncId(asyncId) {
      destroyed.push(asyncId);
      if (destroyed.length > 1 || typeof env.loop?.send !== 'function') return;
      env.loop.send(() => {
        const ids = destroyed.splice(0);
        for (const id of ids) hooks.native?.destroy?.(id);
      });
    },
    setPromiseHooks(init, before, after, settled) { hooks.promiseHooks = [init, before, after, settled]; },
    getPromiseHooks() { return hooks.promiseHooks; },
    registerDestroyHook() {},
    AsyncWrap: class AsyncWrap {},
  };
});
