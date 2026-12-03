// The process and stream bindings lib/child_process.js and
// lib/internal/child_process.js run on (src/process_wrap.cc,
// src/pipe_wrap.cc, src/stream_wrap.cc, src/stream_base.cc,
// src/handle_wrap.cc, src/spawn_sync.cc, src/tty_wrap.cc), over the host's
// gated child processes. Every spawn is admitted as the agent's `bash` tool
// with the rendered command line; a refusal starts nothing and reaches the
// script as ERR_ACCESS_DENIED (thrown by the sync forms, an 'error' event
// otherwise).
//
// A child's pipes are the host's: stdin takes writes and an end, stdout and
// stderr deliver chunks and then end when the child exits. Inherited stdout
// and stderr ('inherit', 1, 2, process.stdout) are piped into the script's
// own process.stdout and process.stderr; an inherited stdin is empty. The
// first three streams may also use an open file descriptor or a compatible
// child's pipe. Forwarded file output owns a retained handle until exit, so
// closing the parent's descriptor cannot discard the child's output. Other
// streams and IPC are refused (ENOTSUP). Nothing changes credentials or leaves
// the execution's ownership: different `uid`/`gid` values and `detached` fail
// with EPERM. `kill()` signals the child's whole process group, which the host
// owns.
{
  const { natives } = env;
  env.childPids ??= new Map();
  env.exitedChildPids ??= new Set();
  const { owner_symbol, handle_onclose_symbol } = env.perIsolateSymbols;
  const uvCode = (name) => natives.os.errCode(name);
  const UV_EOF = uvCode('EOF');
  const lazy = (make) => { let value; return () => (value ??= make()); };
  // The internal loaders, from the first factory that runs.
  let loaders = null;
  const provide = (name, factory) => define(name, (e, l) => { loaders = l; return factory(); });
  const bufferModule = lazy(() => loaders.require('buffer'));
  const toBuffer = (bytes) => bufferModule().Buffer.from(bytes);
  const asyncIds = lazy(() => loaders.internalBinding('async_wrap').async_id_fields);
  const newAsyncId = () => ++asyncIds()[2];

  // Which public child_process function this call came from, for the
  // host's trace: the outermost frame in node:child_process.
  const PUBLIC = new Set(['spawn', 'exec', 'execFile', 'fork', 'spawnSync', 'execSync', 'execFileSync']);
  const apiName = (fallback) => {
    const E = Error;
    const limit = Object.getOwnPropertyDescriptor(E, 'stackTraceLimit');
    const prepare = Object.getOwnPropertyDescriptor(E, 'prepareStackTrace');
    let stack = '';
    try {
      E.stackTraceLimit = 64;
      if (prepare) E.prepareStackTrace = undefined;
      stack = `${new E().stack}`;
    } catch {
      // No stack: the fallback names it.
    } finally {
      if (limit) Object.defineProperty(E, 'stackTraceLimit', limit); else delete E.stackTraceLimit;
      if (prepare) Object.defineProperty(E, 'prepareStackTrace', prepare);
    }
    let name = fallback;
    for (const match of stack.matchAll(/at (?:\S+\.)?([A-Za-z]+) \(node:child_process:/g)) {
      if (PUBLIC.has(match[1])) name = match[1];
    }
    return `child_process.${name}`;
  };

  // The environment a child inherits unchanged is left to the host, so the
  // rendered command shows only what the script chose.
  const baseline = new Set(natives.env.map(([key, value]) => `${key}=${value}`));
  const envFor = (pairs) => {
    if (!Array.isArray(pairs)) return null;
    const strings = pairs.map((pair) => `${pair}`);
    if (strings.length === baseline.size && strings.every((pair) => baseline.has(pair))) return null;
    const out = [];
    for (const pair of strings) {
      const at = pair.indexOf('=');
      if (at > 0) out.push([pair.slice(0, at), pair.slice(at + 1)]);
    }
    return out;
  };

  const denied = (reason, file) => {
    const error = env.accessDenied('ChildProcess', file);
    error.message = reason;
    return error;
  };

  // A libuv handle in the loop: active while it has work, referenced until
  // unref(); close(callback) runs the callback in the close phase.
  class UvHandle {
    constructor(name, owner) {
      this.h = env.loop.open(name, owner);
      this.closed = false;
      this.setActive(false);
    }
    setActive(active) {
      if (this.closed) return;
      this.h.active = active;
      env.loop.ref(this.h, this.h.refed);
    }
    ref(refed) { if (!this.closed) env.loop.ref(this.h, refed); }
    hasRef() { return !this.closed && this.h.refed; }
    close(callback) {
      if (this.closed) return false;
      this.closed = true;
      this.h.active = true;
      env.loop.close(this.h, callback);
      return true;
    }
  }
  // HandleWrap::Close: the callback, if any, runs once the handle closed.
  const closeHandle = (object, uv, callback) => {
    if (typeof callback === 'function') object[handle_onclose_symbol] = callback;
    uv.close(() => {
      const onclose = object[handle_onclose_symbol];
      if (typeof onclose === 'function') onclose.call(object);
    });
  };
  const handleMethods = (Class, state) => {
    Object.assign(Class.prototype, {
      close(callback) { const s = state(this); if (!s.uv.closed) { s.onClose?.(); closeHandle(this, s.uv, callback); } },
      ref() { state(this).uv.ref(true); },
      unref() { state(this).uv.ref(false); },
      hasRef() { return state(this).uv.hasRef(); },
      getAsyncId() { return state(this).asyncId; },
      getProviderType() { return state(this).provider; },
    });
  };

  const kState = Symbol('kState');

  // stream_wrap's request objects.
  function WriteWrap() {
    if (!new.target) throw new TypeError("Class constructor WriteWrap cannot be invoked without 'new'");
    this.writeStatus = null;
  }
  function ShutdownWrap() {
    if (!new.target) throw new TypeError("Class constructor ShutdownWrap cannot be invoked without 'new'");
  }
  const streamBaseState = new Int32Array(5);
  const kReadBytesOrError = 0, kArrayBufferOffset = 1, kBytesWritten = 2, kLastWriteWasAsync = 3, kLastWriteErr = 4;
  // MakeCallback on a request: `oncomplete(status, handle, error)`.
  const complete = (req, status, handle) => {
    if (typeof req.oncomplete === 'function') req.oncomplete(status, handle, undefined);
    else req.writeStatus = status;
  };

  function LibuvStreamWrap() {
    throw new TypeError('Illegal constructor');
  }

  // A child's end of one standard stream: fd 0 is written, 1 and 2 are read.
  function Pipe(type) {
    if (!new.target) throw new TypeError("Class constructor Pipe cannot be invoked without 'new'");
    this[kState] = {
      type, owner: this, sink: null, uv: new UvHandle('PIPEWRAP', this), asyncId: newAsyncId(), provider: 26,
      child: null, fd: -1, reading: false, queue: [], ended: false, shut: false,
      bytesRead: 0, bytesWritten: 0, writeQueueSize: 0, userBuffer: null,
      onClose: () => {
        const s = this[kState];
        // Closing our end of a child's stdin is its EOF.
        if (s.child && s.fd === 0 && !s.shut) {
          s.shut = true;
          s.child.send('end', undefined, () => {});
        }
        s.child = null;
        s.queue.length = 0;
      },
    };
  }
  Object.setPrototypeOf(Pipe.prototype, LibuvStreamWrap.prototype);
  handleMethods(Pipe, (pipe) => pipe[kState]);
  const pipeState = (pipe) => pipe[kState];
  const readable = (s) => s.reading && !s.ended && !s.uv.closed;
  // Hand the next chunk (an ArrayBuffer) or EOF (null) to onread.
  const emitRead = (pipe, chunk) => {
    const s = pipe[kState];
    if (chunk === null) {
      s.ended = true;
      s.uv.setActive(false);
      streamBaseState[kReadBytesOrError] = UV_EOF;
      streamBaseState[kArrayBufferOffset] = 0;
      pipe.onread(undefined);
      return;
    }
    s.bytesRead += chunk.byteLength;
    if (s.userBuffer) {
      const bytes = new Uint8Array(chunk);
      for (let at = 0; at < bytes.length && !s.uv.closed;) {
        const n = Math.min(s.userBuffer.length, bytes.length - at);
        s.userBuffer.set(bytes.subarray(at, at + n));
        at += n;
        streamBaseState[kReadBytesOrError] = n;
        streamBaseState[kArrayBufferOffset] = 0;
        const next = pipe.onread(undefined);
        if (next instanceof Uint8Array) s.userBuffer = next;
      }
      return;
    }
    streamBaseState[kReadBytesOrError] = chunk.byteLength;
    streamBaseState[kArrayBufferOffset] = 0;
    pipe.onread(chunk);
  };
  const drain = (pipe) => {
    const s = pipe[kState];
    while (readable(s) && s.queue.length) emitRead(pipe, s.queue.shift());
  };
  // What the host delivered for this pipe; queued while reading is stopped.
  const deliver = (pipe, chunk) => {
    const s = pipe[kState];
    if (s.sink) {
      if (!s.ended) s.sink(chunk);
      if (chunk === null) s.ended = true;
      return;
    }
    if (s.uv.closed || s.ended) return;
    if (readable(s) && s.queue.length === 0) emitRead(pipe, chunk);
    else s.queue.push(chunk);
  };
  const concat = (parts) => {
    let length = 0;
    for (const part of parts) length += part.byteLength;
    const out = new Uint8Array(length);
    let at = 0;
    for (const part of parts) {
      out.set(new Uint8Array(part.buffer, part.byteOffset, part.byteLength), at);
      at += part.byteLength;
    }
    return out;
  };
  // StreamBase::Write: always asynchronous here. Without a request object
  // (`req` not an object), one is made and returned for JS to complete.
  const write = (pipe, req, parts) => {
    const s = pipe[kState];
    const bytes = concat(parts);
    streamBaseState[kBytesWritten] = bytes.length;
    streamBaseState[kLastWriteWasAsync] = 0;
    streamBaseState[kLastWriteErr] = 0;
    if (!s.child || s.fd !== 0 || s.shut) {
      const error = s.fd > 0 ? uvCode('ENOTSUP') : uvCode('EBADF');
      streamBaseState[kLastWriteErr] = error;
      return error;
    }
    const lazyReq = req === null || typeof req !== 'object';
    if (lazyReq) req = new WriteWrap();
    streamBaseState[kLastWriteWasAsync] = 1;
    s.writeQueueSize += bytes.length;
    s.child.send('write', bytes, (ok, meta) => {
      s.writeQueueSize -= bytes.length;
      if (ok) s.bytesWritten += bytes.length;
      if (!ok && meta.denied !== undefined) {
        const error = denied(meta.denied, 'stdin');
        if (typeof req.callback === 'function') return req.callback(error);
        const stream = pipe[owner_symbol];
        if (stream) return stream.destroy(error);
      }
      complete(req, ok ? 0 : meta.errno, pipe);
    });
    return lazyReq ? req : 0;
  };
  const encoded = (string, encoding) => bufferModule().Buffer.from(`${string}`, encoding);
  Object.assign(Pipe.prototype, {
    readStart() {
      const s = this[kState];
      s.reading = true;
      if (s.child && !s.ended) s.uv.setActive(true);
      if (s.queue.length) env.loop.send(() => drain(this));
      return 0;
    },
    readStop() {
      const s = this[kState];
      s.reading = false;
      s.uv.setActive(false);
      return 0;
    },
    useUserBuffer(buffer) { this[kState].userBuffer = buffer; return 0; },
    shutdown(req) {
      const s = this[kState];
      if (!s.child || s.fd !== 0) return uvCode('ENOTCONN');
      if (s.shut) return uvCode('ENOTCONN');
      s.shut = true;
      s.child.send('end', undefined, (ok, meta) => complete(req, ok ? 0 : meta.errno, this));
      return 0;
    },
    writeBuffer(req, data) { return write(this, req, [data]); },
    writeUtf8String(req, string) { return write(this, req, [encoded(string, 'utf8')]); },
    writeLatin1String(req, string) { return write(this, req, [encoded(string, 'latin1')]); },
    writeAsciiString(req, string) { return write(this, req, [encoded(string, 'ascii')]); },
    writeUcs2String(req, string) { return write(this, req, [encoded(string, 'utf16le')]); },
    writev(req, chunks, allBuffers) {
      const parts = [];
      if (allBuffers) {
        for (let i = 0; i < chunks.length; i++) parts.push(chunks[i]);
      } else {
        for (let i = 0; i < chunks.length; i += 2) {
          const chunk = chunks[i];
          parts.push(chunk instanceof Uint8Array ? chunk : encoded(chunk, chunks[i + 1]));
        }
      }
      return write(this, req, parts);
    },
    setBlocking() { return 0; },
    // A script has no pipes of its own to open, bind or connect.
    open() { return uvCode('ENOTSUP'); },
    bind() { return uvCode('ENOTSUP'); },
    listen() { return uvCode('ENOTSUP'); },
    connect() { return uvCode('ENOTSUP'); },
    fchmod() { return uvCode('ENOTSUP'); },
    setPendingInstances() {},
  });
  for (const [name, get] of [
    ['bytesRead', (s) => s.bytesRead],
    ['bytesWritten', (s) => s.bytesWritten],
    ['writeQueueSize', (s) => s.writeQueueSize],
    ['fd', () => -1],
    ['_externalStream', () => undefined],
  ]) {
    Object.defineProperty(Pipe.prototype, name, {
      __proto__: null, configurable: true, enumerable: false,
      get() { return get(this[kState]); },
    });
  }
  function PipeConnectWrap() {}

  // Decodes an inherited stream's bytes into the script's own stdout or
  // stderr, never splitting a character, or writes to an open file handle.
  const forwarder = (fd) => {
    if (fd >= 3) {
      const fs = loaders.require('fs');
      return {
        data(bytes) {
          const buf = toBuffer(bytes);
          if (buf.length > 0) {
            try { fs.writeSync(fd, buf); } catch {}
          }
        },
        end() {},
      };
    }
    const { StringDecoder } = loaders.require('string_decoder');
    const decoder = new StringDecoder('utf8');
    const stream = () => (fd === 2 ? env.process.stderr : env.process.stdout);
    return {
      data(bytes) { const text = decoder.write(toBuffer(bytes)); if (text) stream().write(text); },
      end() { const text = decoder.end(); if (text) stream().write(text); },
    };
  };
  const readFdBytes = (fd) => {
    const fs = loaders.require('fs');
    const chunks = [];
    const buf = bufferModule().Buffer.allocUnsafe(65536);
    for (;;) {
      let n = 0;
      try { n = fs.readSync(fd, buf, 0, buf.length, null); } catch { break; }
      if (n <= 0) break;
      chunks.push(Uint8Array.prototype.slice.call(buf, 0, n));
    }
    return concat(chunks);
  };

  // Map Node's stdio containers to the host's: `{modes, pipes, forward}` or
  // a libuv error code.
  const hostStdio = (stdio, sync) => {
    const modes = ['ignore', 'ignore', 'ignore'];
    const pipes = [null, null, null];
    const forward = [null, null, null];
    const wraps = [null, null, null];
    if (!Array.isArray(stdio)) return uvCode('EINVAL');
    for (let i = 0; i < stdio.length; i++) {
      const entry = stdio[i] ?? { type: 'ignore' };
      const type = entry.type;
      if (type === 'ignore') continue;
      if (entry.ipc) return uvCode('ENOTSUP');
      if (type === 'pipe' || type === 'overlapped') {
        if (i > 2) return uvCode('ENOTSUP');
        modes[i] = 'pipe';
        pipes[i] = sync ? true : entry.handle;
        continue;
      }
      if (type === 'inherit' || type === 'fd') {
        const fd = entry.fd;
        if (i === 0 && fd === 0) continue;
        if ((i === 1 || i === 2) && (fd === 1 || fd === 2)) {
          modes[i] = 'pipe';
          forward[i] = fd;
          continue;
        }
        if (i < 3 && typeof fd === 'number' && fd >= 3) {
          let ok = false;
          try { loaders.require('fs').fstatSync(fd); ok = true; } catch {}
          if (ok) {
            modes[i] = 'pipe';
            forward[i] = fd;
            continue;
          }
        }
        return uvCode(i > 2 || typeof fd !== 'number' || fd < 0 ? 'EBADF' : 'ENOTSUP');
      }
      // Another child's pipe: its output as this child's stdin, or this
      // child's output into its stdin. Nothing else can be passed.
      if (type === 'wrap' && !sync && entry.handle instanceof Pipe && i < 3) {
        const other = pipeState(entry.handle);
        if (other.child && (i === 0 ? other.fd > 0 : other.fd === 0)) {
          modes[i] = 'pipe';
          wraps[i] = other;
          continue;
        }
      }
      return uvCode('ENOTSUP');
    }
    return { modes, pipes, forward, wraps };
  };
  const refusesCredentials = (uid, gid, detached) =>
    (uid != null && uid !== env.process.getuid?.()) ||
    (gid != null && gid !== env.process.getgid?.()) ||
    detached;

  // ProcessWrap.
  const kOnexit = Symbol('kOnexit');
  function Process() {
    if (!new.target) throw new TypeError("Class constructor Process cannot be invoked without 'new'");
    this[kState] = {
      uv: new UvHandle('PROCESSWRAP', this), asyncId: newAsyncId(), provider: 27,
      handle: null, exited: false, denied: null,
    };
  }
  handleMethods(Process, (process) => process[kState]);
  Object.defineProperty(Process.prototype, 'onexit', {
    __proto__: null, configurable: true, enumerable: false,
    set(callback) { this[kOnexit] = callback; },
    get() {
      const callback = this[kOnexit];
      const denial = this[kState]?.denied;
      if (!denial || typeof callback !== 'function') return callback;
      // A refused spawn reports UV_EACCES; ChildProcess turns it into an
      // ErrnoException, which is replaced by the refusal itself.
      return (...args) => {
        this[kState].denied = null;
        const owner = this[owner_symbol];
        if (!owner || typeof owner.emit !== 'function') return callback.apply(this, args);
        const own = Object.getOwnPropertyDescriptor(owner, 'emit');
        const emit = owner.emit;
        owner.emit = function (name, ...rest) {
          if (name === 'error') {
            restore();
            return emit.call(this, name, denial);
          }
          return emit.call(this, name, ...rest);
        };
        const restore = () => {
          if (own) Object.defineProperty(owner, 'emit', own); else delete owner.emit;
        };
        try {
          return callback.apply(this, args);
        } finally {
          if (Object.prototype.hasOwnProperty.call(owner, 'emit') && owner.emit !== emit) restore();
        }
      };
    },
  });
  Process.prototype.spawn = function spawn(file, args, cwd, envPairs, stdio, flags, uid, gid) {
    const state = this[kState];
    file = `${file}`;
    const argv = Array.isArray(args) ? args.map((arg) => `${arg}`) : [file];
    const mapped = hostStdio(stdio, false);
    if (typeof mapped === 'number') return mapped;
    if (refusesCredentials(uid, gid, (flags & 1) !== 0)) return uvCode('EPERM');
    // As after libuv's failed exec: output pipes read EOF, so their streams
    // end and 'close' follows 'error' even when no child was started.
    const endOutputPipes = () => {
      for (let i = 1; i < 3; i++) {
        if (mapped.pipes[i] instanceof Pipe) deliver(mapped.pipes[i], null);
      }
    };
    if (typeof natives.childSync !== 'function') {
      state.denied = denied('child processes are not available here', file);
      endOutputPipes();
      return uvCode('EACCES');
    }
    const request = {
      op: 'spawn', api: apiName('spawn'), file, args: argv.slice(1),
      cwd: typeof cwd === 'string' && cwd.length > 0 ? cwd : null, env: envFor(envPairs), stdio: mapped.modes,
    };
    // Native spawn duplicates inherited descriptors before returning. Keep
    // equivalent execution-owned handles, never reopen a path or borrow the
    // parent's descriptor while asynchronous output is still arriving.
    const retained = [];
    const releaseFiles = () => {
      while (retained.length) {
        const fd = retained.pop();
        try { natives.fsSync(JSON.stringify({ op: 'close', fd })); } catch {}
      }
    };
    let ok, meta;
    try {
      for (let i = 1; i < 3; i++) {
        if (mapped.forward[i] == null || mapped.forward[i] < 3) continue;
        const [kept, json] = natives.fsSync(JSON.stringify({ op: 'dup', fd: mapped.forward[i] }));
        const result = JSON.parse(json);
        if (!kept) {
          releaseFiles();
          endOutputPipes();
          if (result.denied !== undefined) state.denied = denied(result.denied, file);
          return result.errno ?? uvCode('EACCES');
        }
        mapped.forward[i] = result.fd;
        retained.push(result.fd);
      }
      const response = natives.childSync(JSON.stringify(request));
      ok = response[0];
      meta = JSON.parse(response[1]);
    } catch (error) {
      releaseFiles();
      endOutputPipes();
      throw error;
    }
    if (!ok) {
      releaseFiles();
      endOutputPipes();
      if (meta.denied !== undefined) {
        state.denied = denied(meta.denied, file);
        return uvCode('EACCES');
      }
      return meta.errno;
    }
    const handle = meta.handle;
    state.handle = handle;
    this.pid = meta.pid ?? 0;
    if (this.pid > 0) env.childPids.set(this.pid, this);
    const child = {
      // An answer always comes asynchronously; once the child has exited,
      // or the host admits no more calls, it is a failure (EPIPE).
      request(op, data, callback) {
        const fail = () => env.loop.send(() => callback(false, { errno: uvCode('EPIPE') }));
        if (state.exited) return fail();
        let id;
        try {
          id = natives.child(JSON.stringify({ op, handle }), data);
        } catch {
          return fail();
        }
        env.pending.set(id, callback);
      },
      // Writes and the end in order, each after the last was answered.
      send(op, data, callback) {
        queue.push([op, data, callback]);
        pump();
      },
    };
    const queue = [];
    let writing = false;
    const pump = () => {
      if (writing || queue.length === 0) return;
      const [op, data, callback] = queue.shift();
      writing = true;
      child.request(op, data, (ok, meta) => {
        writing = false;
        pump();
        callback?.(ok, meta);
      });
    };
    const readers = [null, null, null];
    if (mapped.wraps[0]) {
      const source = mapped.wraps[0];
      source.sink = (chunk) => (chunk === null ? child.send('end') : child.send('write', new Uint8Array(chunk)));
      while (source.queue.length && !source.ended) deliver(source.owner, source.queue.shift());
    }
    for (let i = 1; i < 3; i++) {
      const target = mapped.wraps[i];
      if (target) readers[i] = { data: (bytes) => target.child?.send('write', new Uint8Array(bytes)), end() {} };
    }
    for (let i = 0; i < 3; i++) {
      const pipe = mapped.pipes[i];
      if (pipe instanceof Pipe) {
        const s = pipeState(pipe);
        s.child = child;
        s.fd = i;
        if (i > 0) {
          if (s.reading) s.uv.setActive(true);
          readers[i] = { data: (bytes) => deliver(pipe, bytes), end: () => deliver(pipe, null) };
        }
      } else if (mapped.forward[i] != null) {
        if (i === 0) {
          const data = readFdBytes(mapped.forward[0]);
          if (data.byteLength > 0) child.send('write', data);
          child.send('end');
        } else {
          readers[i] = forwarder(mapped.forward[i]);
        }
      }
    }
    state.uv.setActive(true);
    env.handles.set(handle, (kind, meta, bytes) => {
      if (kind === 'stdout' || kind === 'stderr') {
        readers[kind === 'stdout' ? 1 : 2]?.data(bytes);
        return;
      }
      if (kind !== 'exit') return;
      env.handles.delete(handle);
      if (this.pid > 0) {
        env.childPids.delete(this.pid);
        env.exitedChildPids.add(this.pid);
      }
      if (mapped.wraps[0]) mapped.wraps[0].sink = null;
      state.exited = true;
      try {
        for (const reader of readers) reader?.end();
      } finally {
        releaseFiles();
      }
      state.uv.setActive(false);
      const callback = this.onexit;
      if (typeof callback === 'function') callback.call(this, meta.status ?? 0, meta.signal ?? '');
    });
    return 0;
  };
  Process.prototype.kill = function kill(signal) {
    const state = this[kState];
    if (state.handle === null || state.exited) return uvCode('ESRCH');
    const [ok, meta] = natives.childSync(JSON.stringify({ op: 'kill', handle: state.handle, signal: signal | 0 }));
    return ok ? 0 : JSON.parse(meta).errno;
  };

  provide('process_wrap', () => ({
    Process,
    getEnvPairs() {
      const pairs = [];
      for (const key of Object.keys(env.process.env)) pairs.push(`${key}=${env.process.env[key]}`);
      return pairs;
    },
    constants: { kProcessFlagDetached: 1, kProcessFlagWindowsHide: 2, kProcessFlagWindowsVerbatimArguments: 4 },
  }));
  provide('pipe_wrap', () => ({
    Pipe, PipeConnectWrap,
    constants: { SOCKET: 0, SERVER: 1, IPC: 2, UV_READABLE: 1, UV_WRITABLE: 2 },
  }));
  provide('stream_wrap', () => ({
    LibuvStreamWrap, ShutdownWrap, WriteWrap, streamBaseState,
    kReadBytesOrError, kArrayBufferOffset, kBytesWritten, kLastWriteWasAsync, kLastWriteErr,
  }));
  // A script has no terminal.
  provide('tty_wrap', () => ({
    TTY: function TTY() { throw env.accessDenied('Net', 'TTY'); },
    isTTY() { return false; },
  }));

  // SyncProcessRunner over the host's non-streaming process API, which
  // applies the timeout, maxBuffer and kill signal to the child's group.
  provide('spawn_sync', () => ({
    spawn(options) {
      const file = `${options.file}`;
      const failed = (error) => ({ error, status: null, signal: null, output: null, pid: 0 });
      const mapped = hostStdio(options.stdio, true);
      if (typeof mapped === 'number') return failed(mapped);
      if (refusesCredentials(options.uid, options.gid, options.detached)) return failed(uvCode('EPERM'));
      if (typeof natives.processSync !== 'function') throw denied('child processes are not available here', file);
      const input = mapped.forward[0] != null
        ? readFdBytes(mapped.forward[0])
        : (mapped.modes[0] === 'pipe' ? options.stdio[0]?.input : undefined);
      const argv = Array.isArray(options.args) ? options.args.map((arg) => `${arg}`) : [file];
      const captured = mapped.pipes[1] || mapped.pipes[2];
      const maxBuffer = options.maxBuffer;
      const request = {
        api: apiName('spawnSync'), file, args: argv.slice(1),
        cwd: typeof options.cwd === 'string' && options.cwd.length > 0 ? options.cwd : null,
        env: envFor(options.envPairs),
        timeout: options.timeout > 0 ? options.timeout : 0,
        killSignal: typeof options.killSignal === 'number' ? options.killSignal : 15,
        maxBuffer: captured && typeof maxBuffer === 'number' && maxBuffer > 0 && maxBuffer !== Infinity ? maxBuffer : null,
      };
      const bytes = input == null ? undefined : new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
      const [ok, metaJson, stdout, stderr] = natives.processSync(JSON.stringify(request), bytes);
      if (!ok) throw denied(metaJson, file);
      const meta = JSON.parse(metaJson);
      if (meta.errno != null) return failed(-meta.errno);
      const result = {};
      if (meta.timedOut) result.error = uvCode('ETIMEDOUT');
      else if (meta.overflow) result.error = uvCode('ENOBUFS');
      result.status = meta.signal ? null : meta.status;
      result.signal = meta.signal ?? null;
      const streams = [null, stdout, stderr];
      result.output = [null, null, null];
      for (let i = 1; i < 3; i++) {
        if (mapped.pipes[i]) {
          result.output[i] = toBuffer(streams[i]);
        } else if (mapped.forward[i] != null) {
          const forward = forwarder(mapped.forward[i]);
          forward.data(streams[i]);
          forward.end();
        }
      }
      result.pid = meta.pid ?? 0;
      return result;
    },
  }));
}
