// src/node_perf.cc and src/node_diagnostics_channel.cc.
//
// performance: the milestones are nanoseconds on uv_hrtime's clock
// (natives.process.hrtime), the time origin is when this realm booted, and
// `now` is milliseconds since then. No garbage-collection entries exist
// (QuickJS reports no GC events) and the histograms (HDR in Node) are not
// here yet.
//
// diagnostics_channel: the subscriber counts native channels read. No
// native code publishes to a channel here, so linking resolves nothing.
{
  const hrtime = () => {
    const [sec, nsec] = env.natives.process.hrtime();
    return sec * 1e9 + nsec;
  };
  const timeOrigin = hrtime();
  const timeOriginTimestamp = Date.now() * 1e3;
  // NODE_PERFORMANCE_MILESTONES, in order.
  const milestoneNames = ['TIME_ORIGIN_TIMESTAMP', 'TIME_ORIGIN', 'ENVIRONMENT', 'NODE_START', 'V8_START', 'LOOP_START', 'LOOP_EXIT', 'BOOTSTRAP_COMPLETE'];
  const entryTypes = ['GC', 'HTTP', 'HTTP2', 'NET', 'DNS', 'QUIC'];
  const milestones = new Float64Array(milestoneNames.length).fill(-1);
  milestones[0] = timeOriginTimestamp;
  milestones[1] = timeOrigin;
  milestones[2] = milestones[3] = milestones[4] = timeOrigin;
  const observerCounts = new Uint32Array(entryTypes.length);
  define('performance', () => {
    let entryCallback;
    const constants = {
      NODE_PERFORMANCE_GC_MAJOR: 4, NODE_PERFORMANCE_GC_MINOR: 1, NODE_PERFORMANCE_GC_MINOR_MARK_SWEEP: 2,
      NODE_PERFORMANCE_GC_INCREMENTAL: 8, NODE_PERFORMANCE_GC_WEAKCB: 16,
      NODE_PERFORMANCE_GC_FLAGS_NO: 0, NODE_PERFORMANCE_GC_FLAGS_CONSTRUCT_RETAINED: 2, NODE_PERFORMANCE_GC_FLAGS_FORCED: 4,
      NODE_PERFORMANCE_GC_FLAGS_SYNCHRONOUS_PHANTOM_PROCESSING: 8, NODE_PERFORMANCE_GC_FLAGS_ALL_AVAILABLE_GARBAGE: 16,
      NODE_PERFORMANCE_GC_FLAGS_ALL_EXTERNAL_MEMORY: 32, NODE_PERFORMANCE_GC_FLAGS_SCHEDULE_IDLE: 64,
    };
    // NODE_DEFINE_HIDDEN_CONSTANT: present, not enumerable.
    const hidden = (name, value) => Object.defineProperty(constants, name, { __proto__: null, value, enumerable: false, writable: false, configurable: false });
    entryTypes.forEach((name, i) => hidden(`NODE_PERFORMANCE_ENTRY_TYPE_${name}`, i));
    milestoneNames.forEach((name, i) => hidden(`NODE_PERFORMANCE_MILESTONE_${name}`, i));
    const binding = {
      setupObservers(callback) {
        if (typeof callback !== 'function') throw new Error('Assertion failed: args[0]->IsFunction()');
        entryCallback = callback;
      },
      updateGarbageCollectionTracking() {},
      notify(type, entry) {
        const index = entryTypes.indexOf(String(type).toUpperCase());
        if (index !== -1 && observerCounts[index] && entryCallback) entryCallback(entry);
      },
      loopIdleTime() { return 0; },
      markBootstrapComplete() { milestones[7] = hrtime(); },
      uvMetricsInfo() {},
      now() { return (hrtime() - timeOrigin) / 1e6; },
      observerCounts,
      milestones,
      uvMetricsBuffer: new Float64Array(3),
      uvMetricsBigIntBuffer: new BigUint64Array(3),
    };
    Object.defineProperty(binding, 'constants', { __proto__: null, value: constants, enumerable: true, writable: false, configurable: false });
    return binding;
  });
}

define('diagnostics_channel', () => {
  // BindingData::kInitialChannelCapacity.
  const subscribers = new Uint32Array(1024);
  return {
    subscribers,
    linkNativeChannel(callback) {
      if (typeof callback !== 'function') throw new Error('Assertion failed: args[0]->IsFunction()');
    },
    notifyChannelActive() {},
    notifyChannelInactive() {},
  };
});
