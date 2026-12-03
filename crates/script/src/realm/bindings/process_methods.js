// src/node_process_methods.cc and src/node_process_object.cc
// (PatchProcessObject) over realm/process.rs (natives.process). Queries are
// Node's: clocks, resource usage, memory, the working directory and the
// umask. Nothing here changes bruh's process: `umask(mask)`, `chdir`,
// `kill`, `execve`, `dlopen` and `loadEnvFile` refuse with Node's
// ERR_ACCESS_DENIED, as the permission model does; `reallyExit` ends the
// script (natives.exit), not the process; `_rawDebug` writes to the
// script's stderr.
{
  // node::permission::CreateAccessDeniedError without a flag to suggest:
  // bruh's gates decide, not a command-line option.
  env.accessDenied = (permission, resource) => {
    const error = new Error('Access to this API has been restricted');
    error.code = 'ERR_ACCESS_DENIED';
    error.permission = permission;
    error.resource = resource;
    return error;
  };
}
define('process_methods', (env, loaders) => {
  const n = env.natives.process;
  const { natives, accessDenied } = env;
  const check = (ok, what) => {
    if (!ok) throw new Error(`Assertion failed: ${what}`);
  };
  const isUint32 = (value) => typeof value === 'number' && value >>> 0 === value && !Object.is(value, -0);
  // Environment::ThrowUVException(err, syscall).
  const uvException = (err, syscall) => {
    const code = natives.os.errName(err);
    const error = new Error(`${code}: ${natives.os.errMessage(err)}, ${syscall}`);
    error.errno = err;
    error.code = code;
    error.syscall = syscall;
    return error;
  };
  // get_fields_array_buffer: a Float64Array of `length` at offset 0.
  const fields = (array, length) => {
    check(array instanceof Float64Array, 'args[index]->IsFloat64Array()');
    check(array.length === length, `(arr->Length()) == (${length})`);
    check(array.byteOffset === 0, '(arr->ByteOffset()) == (0)');
    return array;
  };
  const rusage = (thread) => {
    const values = thread ? n.threadRusage() : n.rusage();
    if (values.length === 1) throw uvException(values[0], thread ? 'uv_getrusage_thread' : 'uv_getrusage');
    return values;
  };
  const hrtimeBuffer = new Uint32Array(3);
  const hrtimeBigIntView = new BigUint64Array(hrtimeBuffer.buffer, 0, 1);
  const rss = () => {
    const value = n.rss();
    if (value < 0) throw uvException(value, 'uv_resident_set_memory');
    return value;
  };
  let emitWarningSync;
  const binding = {
    hrtimeBuffer,
    hrtime() {
      const [sec, nsec] = n.hrtime();
      hrtimeBuffer[0] = Math.floor(sec / 0x100000000);
      hrtimeBuffer[1] = sec >>> 0;
      hrtimeBuffer[2] = nsec;
    },
    hrtimeBigInt() {
      const [sec, nsec] = n.hrtime();
      hrtimeBigIntView[0] = BigInt(sec) * 1000000000n + BigInt(nsec);
    },
    uptime() { return n.uptime(); },
    cpuUsage(array) {
      const values = rusage(false);
      const out = fields(array, 2);
      out[0] = values[0];
      out[1] = values[1];
    },
    threadCpuUsage(array) {
      const values = rusage(true);
      const out = fields(array, 2);
      out[0] = values[0];
      out[1] = values[1];
    },
    resourceUsage(array) {
      const values = rusage(false);
      const out = fields(array, 16);
      for (let i = 0; i < 16; i++) out[i] = values[i];
    },
    rss,
    memoryUsage(array) {
      const out = fields(array, 5);
      const [total, used, external, arrayBuffers] = n.heap();
      out[0] = rss();
      out[1] = total;
      out[2] = used;
      out[3] = external;
      out[4] = arrayBuffers;
    },
    // The script's heap limit is its memory constraint; available is what
    // is left of it, or the system's free memory without a limit.
    constrainedMemory() { return n.heap()[4]; },
    availableMemory() {
      const [, used, , , limit] = n.heap();
      return limit > 0 ? Math.max(0, limit - used) : natives.os.freemem();
    },
    umask(mask) {
      check(mask === undefined || isUint32(mask), 'args[0]->IsUndefined() || args[0]->IsUint32()');
      const current = n.umask();
      if (mask !== undefined && mask !== current) throw accessDenied('Umask', String(mask));
      if (current === undefined) throw uvException(natives.os.errCode('ENOSYS'), 'umask');
      return current;
    },
    // The working directory of bruh when the script started. chdir would
    // need the filesystem (uv_chdir checks the directory), which a script
    // reaches only through the gated fs operations.
    // The host's working directory (natives.cwd, set by the fs effort when
    // the host has one), else bruh's.
    cwd() { return env.scriptCwd ?? natives.cwd ?? n.cwd; },
    chdir(directory) {
      check(typeof directory === 'string', 'args[0]->IsString()');
      if (typeof env.chdir === 'function') return env.chdir(directory);
      throw accessDenied('FileSystemRead', directory);
    },
    _rawDebug(message) {
      check(typeof message === 'string', 'must be called with a single string');
      natives.write(2, `${message}\n`);
    },
    reallyExit(code) {
      code = Number(code) | 0;
      natives.exit(code);
    },
    _kill(pid, sig) {
      if (arguments.length < 2) {
        const error = new TypeError('Bad argument.');
        error.code = 'ERR_MISSING_ARGS';
        throw error;
      }
      const p = pid | 0;
      const s = sig | 0;
      if (s < 0 || s >= 65) return natives.os.errCode('EINVAL');
      const child = env.childPids?.get(p);
      if (child !== undefined) {
        return s === 0 ? 0 : child.kill(s);
      }
      if (env.exitedChildPids?.has(p)) {
        return natives.os.errCode('ESRCH');
      }
      throw accessDenied('ChildProcess', `kill ${p} ${s}`);
    },
    execve(path) { throw accessDenied('ChildProcess', String(path)); },
    dlopen(module, filename) { throw accessDenied('Addon', String(filename)); },
    dlopenBinary() { throw accessDenied('Addon', ''); },
    loadEnvFile(path) {
      const target = path === undefined ? '.env' : String(path);
      const content = loaders.require('fs').readFileSync(target, 'utf8');
      const parsed = loaders.require('util').parseEnv(content);
      for (const [k, v] of Object.entries(parsed)) {
        if (!(k in env.process.env)) env.process.env[k] = v;
      }
    },
    abort() { natives.exit(134); },
    causeSegfault() { natives.exit(139); },
    _debugProcess() { throw accessDenied('Inspector', ''); },
    _debugEnd() {},
    _getActiveRequests() { return env.loop.activeRequests(); },
    _getActiveHandles() { return env.loop.activeHandles(); },
    getActiveResourcesInfo() { return env.loop.activeResources(); },
    patchProcessObject(process) {
      check(process !== null && typeof process === 'object', 'args[0]->IsObject()');
      let title = env.process.title ?? 'bruh';
      Object.defineProperty(process, 'title', {
        __proto__: null, get() { return title; }, set(value) { title = `${value}`; }, enumerable: true, configurable: true,
      });
      process.argv = ['bruh', 'script'];
      process.execArgv = [];
      Object.defineProperty(process, 'pid', { __proto__: null, value: natives.pid, enumerable: true, writable: false, configurable: true });
      Object.defineProperty(process, 'ppid', {
        __proto__: null, get() { return n.ppid(); }, enumerable: true, configurable: true,
      });
      process.execPath = 'bruh';
      let debugPort = 9229;
      Object.defineProperty(process, 'debugPort', {
        __proto__: null, get() { return debugPort; }, set(value) { debugPort = value; }, enumerable: true, configurable: true,
      });
      Object.defineProperty(process, 'versions', { __proto__: null, value: env.process.versions, enumerable: true, writable: false, configurable: true });
    },
    setEmitWarningSync(fn) {
      check(typeof fn === 'function', 'args[0]->IsFunction()');
      emitWarningSync = fn;
    },
  };
  env.emitWarningSync = (...args) => emitWarningSync && emitWarningSync(...args);
  return binding;
});
