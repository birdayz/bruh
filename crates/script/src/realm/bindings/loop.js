// The event loop Node's timers and task queues expect (src/timers.cc,
// src/node_task_queue.cc, src/env.cc RunTimers/CheckImmediate,
// src/api/callback.cc InternalCallbackScope::Close), driven by the
// interpreter loop in lib.rs through `env.loop`: one timer handle with a ref
// flag, the immediate queue's counters, and the tick callback run after every
// callback into JavaScript. The interpreter reads `handle`, `immediateInfo`
// and `tickInfo` directly, so a loop iteration with nothing due calls no
// JavaScript.
{
  const kCount = 0, kRefCount = 1, kHasOutstanding = 2;
  const kHasTickScheduled = 0, kHasRejectionToWarn = 1;
  // The timer handle: [deadline on natives.now()'s clock in ms, or -1;
  // whether it is referenced; whether the immediate idle handle is active;
  // how many host handles (child processes) keep the loop alive, counted by
  // their owners; how many other handles are active and referenced; how
  // many async and close callbacks are pending].
  const handle = new Float64Array([-1, 1, 0, 0, 0, 0]);
  const kDeadline = 0, kTimerRef = 1, kImmediateRef = 2, kHandles = 4, kPending = 5;
  // Handles other than the timer and the immediate check handle (a
  // MessagePort's uv_async_t): `{ name, owner, refed, active }`, and the
  // callbacks libuv's poll and close phases would run for them.
  const handles = new Set();
  const requests = new Set();
  const pending = [];
  const closing = [];
  const recount = () => {
    let refed = 0;
    for (const h of handles) if (h.refed && h.active) refed++;
    handle[kHandles] = refed;
    handle[kPending] = pending.length + closing.length;
  };
  const state = {
    processTimers: null,
    processImmediate: null,
    tickCallback: null,
    immediateInfo: new Uint32Array(3),
    timeoutInfo: new Int32Array(1),
    tickInfo: new Int32Array(2),
  };
  const natives = env.natives;
  // Loop time is milliseconds since this origin, as env->timer_base().
  const base = Math.floor(natives.now());
  const now = () => Math.floor(natives.now()) - base;
  const scheduleTimer = (duration) => {
    handle[kDeadline] = base + now() + Math.max(1, Math.trunc(Number(duration)) || 1);
  };
  // InternalCallbackScope::Close: microtasks, then the tick callback when
  // nextTick work or a rejection to warn about is pending. Whether the tick
  // callback ran.
  // An exception that reaches the loop goes where V8's message listener
  // sends it in Node (node::errors::TriggerUncaughtException):
  // process._fatalException. Unhandled, it ends the script.
  const fatal = (error) => env.triggerUncaughtException(error, false);
  // PromiseRejectCallback (src/node_task_queue.cc), for the events the
  // runtime's rejection tracker recorded since the last delivery.
  const deliverRejections = () => {
    const events = natives.takeRejections();
    for (let i = 0; i < events.length; i += 3) {
      if (loop.promiseRejectCallback) loop.promiseRejectCallback(events[i], events[i + 1], events[i + 2]);
    }
  };
  // A tick callback that threw leaves its queue for the next callback
  // boundary (InternalCallbackScope::Close failed): Node does not retry it
  // until the loop calls into JavaScript again.
  let ticksBlocked = false;
  const afterCallback = () => {
    try {
      if (!state.tickInfo[kHasTickScheduled]) natives.runMicrotasks();
      deliverRejections();
      if (ticksBlocked) return false;
      if (state.tickCallback && (state.tickInfo[kHasTickScheduled] || state.tickInfo[kHasRejectionToWarn])) {
        state.tickCallback.call(globalThis.process);
        return true;
      }
    } catch (error) {
      ticksBlocked = true;
      fatal(error);
      return true;
    }
    return false;
  };
  // MakeCallback from the loop: the callback, then the tick queue.
  const makeCallback = (callback) => {
    ticksBlocked = false;
    try {
      callback();
    } catch (error) {
      fatal(error);
      return;
    }
    afterCallback();
  };
  const loop = {
    handle,
    immediateInfo: state.immediateInfo,
    tickInfo: state.tickInfo,
    // One iteration: due timers, then immediates (libuv's timer and check
    // phases). Whether anything ran.
    turn() {
      let ran = false;
      if (handle[kDeadline] >= 0 && base + now() >= handle[kDeadline] && state.processTimers) {
        handle[kDeadline] = -1;
        ticksBlocked = false;
        // RunTimers calls processTimers again after an exception it reported.
        let expiry;
        for (;;) {
          try {
            expiry = state.processTimers.call(globalThis.process, now());
            break;
          } catch (error) {
            fatal(error);
          }
        }
        if (expiry !== 0) {
          const duration = Math.abs(expiry) - now();
          handle[kDeadline] = base + now() + (duration > 0 ? duration : 1);
          handle[kTimerRef] = expiry > 0 ? 1 : 0;
        } else {
          handle[kTimerRef] = 0;
        }
        afterCallback();
        ran = true;
      }
      // The poll phase: async callbacks queued before it began.
      for (let count = pending.length; count > 0 && pending.length; count--) {
        const callback = pending.shift();
        recount();
        makeCallback(callback);
        ran = true;
      }
      if (state.immediateInfo[kCount] > 0 && state.processImmediate) {
        do {
          makeCallback(() => state.processImmediate.call(globalThis.process));
        } while (state.immediateInfo[kHasOutstanding]);
        ran = true;
        if (state.immediateInfo[kRefCount] === 0) handle[kImmediateRef] = 0;
      }
      // The close phase: one callback per closed handle.
      for (let count = closing.length; count > 0 && closing.length; count--) {
        const callback = closing.shift();
        recount();
        makeCallback(callback);
        ran = true;
      }
      return ran;
    },
    afterCallback,
    makeCallback,
    // The main module's evaluation promise: its rejection is an uncaught
    // exception from a promise (run_main's handling of the entry point's
    // module job), not an 'unhandledRejection'.
    watchMain(promise) {
      promise.then(undefined, (error) => env.triggerUncaughtException(error, true));
    },
    // A handle: active until closed, referenced until unref().
    open(name, owner) {
      const h = { name, owner, refed: true, active: true };
      handles.add(h);
      recount();
      return h;
    },
    ref(h, refed) { h.refed = refed; recount(); },
    // uv_close: inactive now, `callback` in the close phase.
    close(h, callback) {
      if (!h.active) return;
      h.active = false;
      handles.delete(h);
      if (callback) closing.push(callback);
      recount();
    },
    // uv_async_send: `callback` runs in the next poll phase.
    send(callback) {
      pending.push(callback);
      recount();
    },
    openRequest(name, owner) {
      const r = { name, owner };
      requests.add(r);
      return r;
    },
    closeRequest(r) {
      if (r) requests.delete(r);
    },
    activeRequests() {
      const out = [];
      for (const r of requests) if (r.owner) out.push(r.owner);
      return out;
    },
    activeHandles() {
      const out = [];
      for (const h of handles) if (h.refed && h.active && h.owner) out.push(h.owner);
      return out;
    },
    // GetActiveResourcesInfo: handles, requests, then a 'Timeout' per active
    // timer and an 'Immediate' per referenced immediate.
    activeResources() {
      const out = [];
      for (const h of handles) if (h.refed && h.active) out.push(h.name);
      for (const r of requests) out.push(r.name);
      for (let i = 0; i < state.timeoutInfo[0]; i++) out.push('Timeout');
      for (let i = 0; i < state.immediateInfo[kRefCount]; i++) out.push('Immediate');
      return out;
    },
  };
  define('timers', () => ({
    setupTimers(processImmediate, processTimers) {
      state.processImmediate = processImmediate;
      state.processTimers = processTimers;
    },
    getLibuvNow() { return now(); },
    scheduleTimer,
    toggleTimerRef(ref) { handle[kTimerRef] = ref ? 1 : 0; },
    toggleImmediateRef(ref) { handle[kImmediateRef] = ref ? 1 : 0; },
    immediateInfo: state.immediateInfo,
    timeoutInfo: state.timeoutInfo,
  }));
  define('task_queue', () => ({
    // V8 reports an exception from a microtask to the message listener,
    // which Node turns into an uncaught exception.
    enqueueMicrotask(callback) {
      Promise.resolve().then(() => {
        try {
          callback();
        } catch (error) {
          fatal(error);
        }
      });
    },
    setTickCallback(callback) { state.tickCallback = callback; },
    // The tick callback runs microtasks through this; the rejections they
    // caused are reported before it looks at them, as V8 reports them
    // during the checkpoint.
    runMicrotasks() { natives.runMicrotasks(); deliverRejections(); },
    tickInfo: state.tickInfo,
    promiseRejectEvents: {
      kPromiseRejectWithNoHandler: 0,
      kPromiseHandlerAddedAfterReject: 1,
      kPromiseResolveAfterResolved: 2,
      kPromiseRejectAfterResolved: 3,
    },
    setPromiseRejectCallback(callback) { loop.promiseRejectCallback = callback; },
  }));
  env.loop = loop;
}
