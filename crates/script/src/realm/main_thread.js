// lib/internal/bootstrap/switches/is_main_thread.js, the parts that apply to
// a script: the stdio streams and the debug and profiler stubs. A script's
// stdout and stderr are its logs (natives.write, which keeps lines whole);
// its stdin is empty. Signal listeners are not installed: no signal reaches
// a script. The module loaders it preloads are bruh's own.
(process, require, internalBinding, primordials, natives) => {
  'use strict';
  const { ObjectDefineProperty } = primordials;
  const rawMethods = internalBinding('process_methods');
  process._debugProcess = rawMethods._debugProcess;
  process._debugEnd = rawMethods._debugEnd;
  process._startProfilerIdleNotifier = () => {};
  process._stopProfilerIdleNotifier = () => {};

  function defineStream(name, getter) {
    ObjectDefineProperty(process, name, { __proto__: null, configurable: true, enumerable: true, get: getter });
  }
  defineStream('stdout', getStdout);
  defineStream('stdin', getStdin);
  defineStream('stderr', getStderr);

  // createWritableStdioStream for a stream bound to the script's logs.
  function createWritableStdioStream(fd) {
    const { Writable } = require('stream');
    const { Buffer } = require('buffer');
    const stream = new Writable({
      decodeStrings: false,
      write(chunk, encoding, cb) {
        const text = typeof chunk === 'string' ?
          (encoding === 'utf8' || encoding === 'utf-8' || encoding === 'buffer' ? chunk : Buffer.from(chunk, encoding).toString('utf8')) :
          Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength).toString('utf8');
        natives.write(fd, text);
        cb();
      },
    });
    stream._type = 'pipe';
    stream.fd = fd;
    stream._isStdio = true;
    return stream;
  }

  function dummyDestroy(err, cb) {
    cb(err);
    this._undestroy();
    if (!this._writableState.emitClose) {
      process.nextTick(() => {
        this.emit('close');
      });
    }
  }

  let stdin;
  let stdout;
  let stderr;
  function getStdout() {
    if (stdout) return stdout;
    stdout = createWritableStdioStream(1);
    stdout.destroySoon = stdout.destroy;
    stdout._destroy = dummyDestroy;
    return stdout;
  }
  function getStderr() {
    if (stderr) return stderr;
    stderr = createWritableStdioStream(2);
    stderr.destroySoon = stderr.destroy;
    stderr._destroy = dummyDestroy;
    return stderr;
  }
  function getStdin() {
    if (stdin) return stdin;
    const { Readable } = require('stream');
    stdin = new Readable({ read() { this.push(null); } });
    stdin.fd = 0;
    return stdin;
  }
  rawMethods.resetStdioForTesting = function() {
    stdin = undefined;
    stdout = undefined;
    stderr = undefined;
  };

  // Needed to refresh the time origin, and to detect the main thread.
  require('internal/perf/utils');
  internalBinding('worker');
}
