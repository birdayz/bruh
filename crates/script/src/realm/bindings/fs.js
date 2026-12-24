// src/node_file.cc, src/node_dir.cc and src/fs_event_wrap.cc over the host's
// gated filesystem (bruh_core::fs_op, bridged by src/fs.rs). Scripts never
// touch the filesystem themselves: every operation is a host request, admitted
// per path as the agent's `read` or `write` tool. `natives.fsSync(json, data)`
// blocks for `[ok, meta, bytes]`; `natives.fs(json, data)` returns a call id
// whose answer arrives through `env.pending`.
//
// An operation is a generator that yields `[request, data, options]` and gets
// `{meta, bytes}` back, or the Node error thrown in. The same generator runs
// synchronously (the binding's sync form throws), with an FSReqCallback
// (`oncomplete(err, value)` on a later turn) or with kUsePromises (a promise).
// Composite operations (readFileUtf8, cpSyncCopyDir, recursive readdir) are
// sequences of host requests, so each step is admitted on its own.
{
  const fsShared = (env, loaders) => {
    if (env.fsShared) return env.fsShared;
    const n = env.natives;
    const { JSONParse, JSONStringify, Promise: PrimordialPromise, ObjectFreeze } = env.primordials;
    const constants = () => loaders.internalBinding('constants');
    let BufferCtor;
    const Buffer = () => BufferCtor ??= loaders.require('buffer').Buffer;
    let pathModule;
    const path = () => pathModule ??= loaders.require('path');

    // BufferValue: a path is a string or the bytes of one. After
    // process.chdir a relative path resolves against the script's directory;
    // the host resolves the rest against the agent's.
    // Errors and returned paths name the path as the script gave it.
    const given = new Map();
    const pathOf = (value) => {
      let text;
      if (typeof value === 'string') text = value;
      else if (value instanceof Uint8Array) {
        const bytes = Buffer().from(value.buffer, value.byteOffset, value.byteLength);
        text = bytes.toString('utf8');
        // Bytes that are not UTF-8 travel as bytes.
        if (Buffer().byteLength(text, 'utf8') !== bytes.length || !Buffer().from(text, 'utf8').equals(bytes)) {
          return { base64: bytes.toString('base64') };
        }
      } else text = `${value}`;
      if (env.scriptCwd !== undefined && !text.startsWith('/')) {
        const resolved = path().join(env.scriptCwd, text);
        if (given.size > 256) given.clear();
        given.set(resolved, text);
        return resolved;
      }
      return text;
    };
    // `result` (a path under `sent`, as the host returned it) as the script
    // would name it.
    const asGiven = (result, sent) => {
      if (typeof result !== 'string') return result;
      if (given.has(result)) return given.get(result);
      const original = given.get(sent);
      if (original !== undefined && result.startsWith(sent)) return original + result.slice(sent.length);
      if (original !== undefined && result.startsWith(`${env.scriptCwd}/`)) return result.slice(env.scriptCwd.length + 1);
      return result;
    };
    // StringBytes::Encode with ParseEncoding's default of UTF-8.
    // A name the host returned is text, or `{base64}` when not UTF-8.
    const encode = (text, encoding) => {
      const raw = text !== null && typeof text === 'object' ? Buffer().from(text.base64, 'base64') : null;
      const lower = encoding == null || typeof encoding !== 'string' ? 'utf8' : encoding.toLowerCase();
      if (lower === 'utf8' || lower === 'utf-8') return raw ? raw.toString('utf8') : text;
      const bytes = raw ?? Buffer().from(text, 'utf8');
      if (lower === 'buffer') return bytes;
      try { return bytes.toString(lower); } catch { return text; }
    };

    // UVException (src/api/exceptions.cc).
    const uvException = (errno, syscall, filePath, dest) => {
      const code = n.os.errName(errno);
      let message = `${code}: ${n.os.errMessage(errno)}, ${syscall}`;
      if (filePath != null) message += ` '${filePath}'`;
      if (dest != null) message += ` -> '${dest}'`;
      const error = new Error(message);
      error.errno = errno;
      error.code = code;
      error.syscall = syscall;
      if (filePath != null) error.path = filePath;
      if (dest != null) error.dest = dest;
      return error;
    };
    // ErrnoException: a positive errno and a strerror()-style message.
    const errnoException = (errno, syscall, message, filePath) => {
      const code = n.os.errName(-errno);
      let text = `${code}, ${message || n.strerror(errno)}`;
      if (filePath != null) text += ` '${filePath}'`;
      const error = new Error(text);
      error.errno = errno;
      error.code = code;
      if (filePath != null) error.path = filePath;
      if (syscall != null) error.syscall = syscall;
      return error;
    };
    // THROW_ERR_* from C++: a plain Error with a code.
    const codeError = (code, message) => {
      const error = new Error(message);
      error.code = code;
      return error;
    };

    // THROW_ERR_* with a constructor other than Error.
    const typedError = (Ctor, code, message) => {
      const error = new Ctor(message);
      error.code = code;
      return error;
    };
    // DetermineSpecificErrorType (src/util.cc).
    const describe = (input) => {
      if (typeof input === 'function') return 'function';
      if (typeof input === 'string') {
        const value = input.length > 28 ? `${input.slice(0, 25)}...` : input;
        return value.includes("'") ? `type string (${JSONStringify(value)})` : `type string ('${value}')`;
      }
      if (input !== null && typeof input === 'object') return `an instance of ${input.constructor?.name ?? 'Object'}`;
      if (typeof input === 'symbol') return input.toString();
      if (typeof input === 'number') return Number.isNaN(input) ? 'type number (NaN)' : `type number (${input})`;
      if (typeof input === 'bigint' || typeof input === 'boolean') return `type ${typeof input} (${input})`;
      return `${input}`;
    };
    // GetValidatedFd (src/util.cc).
    const validFd = (input) => {
      if (typeof input !== 'number') {
        throw typedError(TypeError, 'ERR_INVALID_ARG_TYPE', `The "fd" argument must be of type number. Received ${describe(input)}`);
      }
      const outOfRange = input < 0 || input > 2147483647;
      if (outOfRange || !Number.isSafeInteger(input)) {
        throw typedError(RangeError, 'ERR_OUT_OF_RANGE', outOfRange && Number.isFinite(input)
          ? `The value of "fd" is out of range. It must be >= 0 && <= 2147483647. Received ${input}`
          : `The value of "fd" is out of range. It must be an integer. Received ${input}`);
      }
      return input;
    };
    // GetValidFileMode (src/util.cc): access modes and copyFile flags, 0..7.
    const validMode = (input, fallback) => {
      if (typeof input === 'number') {
        if (!Number.isFinite(input)) throw typedError(RangeError, 'ERR_OUT_OF_RANGE', 'mode is out of range');
      } else if (input != null) {
        throw typedError(TypeError, 'ERR_INVALID_ARG_TYPE', 'mode must be int32 or null/undefined');
      }
      if (input == null) return fallback;
      const mode = input | 0;
      if (mode < 0 || mode > 7) throw typedError(RangeError, 'ERR_OUT_OF_RANGE', 'mode is out of range: >= 0 && <= 7');
      return mode;
    };

    // What a request changes, as core admits it.
    const writeOps = new Set(['writeFile', 'mkdir', 'mkdtemp', 'rmdir', 'unlink', 'rm', 'rename', 'link', 'symlink',
      'chmod', 'chown', 'utimes']);
    const writes = (request) => {
      if (request.op === 'open') {
        const { O_ACCMODE = 3, O_RDONLY, O_CREAT, O_TRUNC, O_APPEND } = constants().fs;
        return (request.flags & O_ACCMODE) !== O_RDONLY || (request.flags & (O_CREAT | O_TRUNC | O_APPEND)) !== 0;
      }
      return writeOps.has(request.op) || request.op === 'copyFile';
    };
    // A refusal is Node's permission-model error (src/permission/permission.cc
    // CreateAccessDeniedError), naming the scope and the path refused.
    const accessDenied = (reason, request) => {
      const reads = /^reading |\bread tool\b/.test(reason) || !writes(request);
      let resource;
      if (request.op === 'copyFile') resource = reads ? request.from : request.to;
      else if (request.op === 'rename' || request.op === 'link') resource = request.from;
      else if (request.op === 'mkdtemp') resource = request.prefix;
      else resource = request.path;
      const error = new Error(`Access to this API has been restricted. ${reason}`);
      error.code = 'ERR_ACCESS_DENIED';
      error.permission = reads ? 'FileSystemRead' : 'FileSystemWrite';
      error.resource = resource;
      return error;
    };
    const unavailable = { denied: 'the filesystem is not available from this host' };
    // The Node error for a failed request. `options` adjusts what Node
    // reports: `syscall`, `path` (null for none), `dest`.
    const failure = (meta, request, options = {}) => {
      if (meta.denied !== undefined) return accessDenied(meta.denied, request);
      const syscall = options.syscall ?? meta.syscall;
      const filePath = asGiven('path' in options ? options.path : meta.path, null);
      const dest = asGiven('dest' in options ? options.dest : meta.dest, null);
      return uvException(meta.errno, syscall, filePath ?? undefined, dest ?? undefined);
    };

    // fds 0, 1 and 2 are the script's stdio, never host files: stdin is
    // empty, stdout and stderr are its logs (as process.stdout writes them),
    // and each stats as a character device.
    const stdio = (request, data) => {
      const fail = (name) => [false, { errno: -constants().os.errno[name], syscall: request.op }, undefined];
      const zero = [0, 0];
      switch (request.op) {
        case 'write':
          if (request.fd === 0) return fail('EBADF');
          if (typeof n.write === 'function') {
            n.write(request.fd, Buffer().from(data.buffer, data.byteOffset, data.byteLength).toString('utf8'));
          }
          return [true, { count: data.byteLength }, undefined];
        case 'read':
          return request.fd === 0 ? [true, { bytes: 0 }, undefined] : fail('EBADF');
        case 'fstat':
          return [true, { stat: {
            dev: '0', mode: 0o20620, nlink: '1', uid: 0, gid: 0, rdev: '0', blksize: '1024', ino: '0', size: '0', blocks: '0',
            atime: zero, mtime: zero, ctime: zero, birthtime: zero, atimeMs: 0, mtimeMs: 0, ctimeMs: 0, birthtimeMs: 0,
          } }, undefined];
        case 'close': case 'fsync':
          return [true, {}, undefined];
        default:
          return fail('EINVAL');
      }
    };
    const isStdio = (request) => typeof request.fd === 'number' && request.fd >= 0 && request.fd <= 2;
    const hostSync = (request, data) => {
      if (isStdio(request)) return stdio(request, data);
      if (typeof n.fsSync !== 'function') return [false, unavailable, undefined];
      const { 0: ok, 1: meta, 2: bytes } = n.fsSync(JSONStringify(request), data);
      return [ok, JSONParse(meta), bytes];
    };
    const hostAsync = (request, data, callback) => {
      if (isStdio(request)) {
        const { 0: ok, 1: meta, 2: bytes } = stdio(request, data);
        PrimordialPromise.resolve().then(() => callback(ok, meta, bytes));
        return;
      }
      if (typeof n.fs !== 'function') {
        PrimordialPromise.resolve().then(() => callback(false, unavailable, undefined));
        return;
      }
      env.pending.set(n.fs(JSONStringify(request), data), callback);
    };

    const runSync = (operation) => {
      let step = operation.next();
      while (!step.done) {
        const { 0: request, 1: data, 2: options } = step.value;
        const { 0: ok, 1: meta, 2: bytes } = hostSync(request, data);
        step = ok ? operation.next({ meta, bytes }) : operation.throw(failure(meta, request, options));
      }
      return step.value;
    };
    // `done(err, value)` runs on a later turn, never synchronously.
    const runAsync = (operation, done) => {
      let first = true;
      const finish = (error, value) => {
        // An answer without a host request arrives as one would: from the
        // loop, ticks and microtasks after it (MakeCallback).
        if (!first) done(error, value);
        else if (typeof env.loop?.send === 'function') env.loop.send(() => done(error, value));
        else PrimordialPromise.resolve().then(() => done(error, value));
      };
      const advance = (method, argument) => {
        let step;
        try {
          step = operation[method](argument);
        } catch (error) {
          return finish(error);
        }
        if (step.done) return finish(null, step.value);
        first = false;
        const { 0: request, 1: data, 2: options } = step.value;
        hostAsync(request, data, (ok, meta, bytes) => {
          if (ok) advance('next', { meta, bytes });
          else advance('throw', failure(meta, request, options));
        });
      };
      advance('next');
    };

    // Stats travel as the arrays lib/internal/fs/utils.js reads
    // (FillStatsArray, FillStatFsArray).
    const kFsStatsFieldsNumber = 18;
    const statValues = new Float64Array(kFsStatsFieldsNumber * 2);
    const bigintStatValues = new BigInt64Array(kFsStatsFieldsNumber * 2);
    const statFsValues = new Float64Array(8);
    const bigintStatFsValues = new BigInt64Array(8);
    class StatResult { constructor(stat) { this.stat = stat; } }
    class StatFsResult { constructor(statfs) { this.statfs = statfs; } }
    const fillStat = (array, s, offset = 0) => {
      const big = array instanceof BigInt64Array;
      const values = [s.dev, s.mode, s.nlink, s.uid, s.gid, s.rdev, s.blksize, s.ino, s.size, s.blocks,
        s.atime[0], s.atime[1], s.mtime[0], s.mtime[1], s.ctime[0], s.ctime[1], s.birthtime[0], s.birthtime[1]];
      // 64-bit fields arrive as decimal text, exact for BigInt stats.
      for (let i = 0; i < values.length; i++) array[offset + i] = big ? BigInt(values[i]) : Number(values[i]);
      return array;
    };
    const fillStatFs = (array, s) => {
      const big = array instanceof BigInt64Array;
      const values = [s.type, s.bsize, s.frsize, s.blocks, s.bfree, s.bavail, s.files, s.ffree];
      for (let i = 0; i < values.length; i++) array[i] = big ? BigInt(values[i]) : values[i];
      return array;
    };
    // A result as the request kind delivers it: global arrays for sync and
    // callback requests, fresh ones for each promise (FSReqPromise).
    const deliver = (value, bigint, fresh) => {
      if (value instanceof StatResult) {
        const array = fresh ? (bigint ? new BigInt64Array(kFsStatsFieldsNumber) : new Float64Array(kFsStatsFieldsNumber))
          : (bigint ? bigintStatValues : statValues);
        return fillStat(array, value.stat);
      }
      if (value instanceof StatFsResult) {
        const array = fresh ? (bigint ? new BigInt64Array(8) : new Float64Array(8))
          : (bigint ? bigintStatFsValues : statFsValues);
        return fillStatFs(array, value.statfs);
      }
      return value;
    };

    const kUsePromises = env.perIsolateSymbols.fs_use_promises_symbol;
    // FSReqCallback: `oncomplete(err)` or `oncomplete(null, value)`.
    // An AsyncWrap's life as async_hooks see it: init when made, before and
    // after around its callback (MakeCallback), destroy once done.
    let asyncHooks;
    const hooksModule = () => asyncHooks ??= loaders.require('internal/async_hooks');
    const asyncResource = (resource, type) => {
      const h = hooksModule();
      resource.asyncId = h.newAsyncId();
      resource.triggerAsyncId = h.getDefaultTriggerAsyncId();
      h.emitInit(resource.asyncId, type, resource.triggerAsyncId, resource);
    };
    const callIn = (resource, callback) => {
      const h = hooksModule();
      h.emitBefore(resource.asyncId, resource.triggerAsyncId, resource);
      try {
        callback();
      } finally {
        h.emitAfter(resource.asyncId);
        h.emitDestroy(resource.asyncId);
      }
    };
    class FSReqCallback {
      constructor(bigint) {
        this.bigint = bigint === true;
        asyncResource(this, 'FSREQCALLBACK');
      }
      getAsyncId() { return this.asyncId; }
      cancel() {}
    }
    // Run `operation` as `req` asks: undefined is sync, kUsePromises a
    // promise, anything else an FSReqCallback.
    const complete = (req, operation, bigint = false) => {
      if (req === undefined || req === null) return deliver(runSync(operation), bigint, false);
      if (req === kUsePromises) {
        const tracked = env.loop?.openRequest?.('FSReqPromise', null);
        return new PrimordialPromise((resolve, reject) => runAsync(operation, (error, value) => {
          env.loop?.closeRequest?.(tracked);
          if (error) reject(error);
          else resolve(deliver(value, bigint, true));
        }));
      }
      const tracked = env.loop?.openRequest?.('FSReqCallback', req);
      runAsync(operation, (error, value) => {
        env.loop?.closeRequest?.(tracked);
        callIn(req, () => {
          if (error) return req.oncomplete(error);
          value = deliver(value, req.bigint === true, false);
          if (value === undefined) req.oncomplete(null);
          else req.oncomplete(null, value);
        });
      });
    };
    // SyncCall's `ctx`: errors land there instead of being thrown.
    const withContext = (ctx, operation) => {
      try {
        return runSync(operation);
      } catch (error) {
        if (error && typeof error.errno === 'number' && error.code !== 'ERR_ACCESS_DENIED') {
          ctx.errno = error.errno;
          ctx.syscall = error.syscall;
        } else {
          ctx.error = error;
        }
        return undefined;
      }
    };
    // GetOffset: an integer position, -1 (the current offset) otherwise.
    // Positions travel as JSON numbers: one past 2 ** 63 - 1 after rounding
    // is kept below it (far past any end of file either way).
    const offset = (value) => {
      let position = -1;
      if (typeof value === 'bigint') position = Number(value);
      else if (typeof value === 'number' && Number.isInteger(value)) position = value;
      return position >= 2 ** 63 ? 2 ** 63 - 1024 : position;
    };
    const view = (buffer, start, length) => new Uint8Array(buffer.buffer, buffer.byteOffset + start, length);
    // Bytes from the host into `target` at `start`. How many.
    const copyInto = (bytes, target, start) => {
      if (bytes === undefined) return 0;
      const source = new Uint8Array(bytes);
      view(target, start, source.length).set(source);
      return source.length;
    };
    const concat = (chunks) => {
      let total = 0;
      for (const chunk of chunks) total += chunk.byteLength;
      const out = new Uint8Array(total);
      let at = 0;
      for (const chunk of chunks) {
        out.set(view(chunk, 0, chunk.byteLength), at);
        at += chunk.byteLength;
      }
      return out;
    };

    // One request: what it answers.
    function* one(request, data, options) {
      return yield [request, data, options];
    }
    // One request whose answer is nothing.
    function* only(request, data, options) {
      yield [request, data, options];
    }
    function* statOf(op, filePath, options) {
      const { meta } = yield [{ op, path: filePath }, undefined, options];
      return meta.stat;
    }
    const S_IFMT = 0o170000, S_IFDIR = 0o040000, S_IFREG = 0o100000, S_IFLNK = 0o120000;
    const S_IFIFO = 0o010000, S_IFSOCK = 0o140000;
    const isDir = (stat) => (stat.mode & S_IFMT) === S_IFDIR;
    const heapBytes = typeof n.heapBytes === 'number' && n.heapBytes > 0 ? Math.trunc(n.heapBytes) : 1024 * 1024 * 1024;
    const kMaxChunk = 512 * 1024;

    // The heap a read may still use: the limit less what the allocator holds
    // (QuickJS's malloc_size, the figure its limit is checked against, with
    // every allocator's rounding in it) and a reserve to report a failure in.
    // Infinity without a limit. Measuring walks the heap.
    const kReadReserve = 256 * 1024;
    const heapRoom = () => {
      const [held, , , , limit] = typeof n.process?.heap === 'function' ? n.process.heap() : [];
      return limit > 0 ? [limit - held - kReadReserve, held] : [Infinity, 0];
    };
    const tooLarge = () => codeError('ERR_FS_FILE_TOO_LARGE',
      `File size exceeds what is left of the interpreter heap (limit ${heapBytes} bytes)`);

    // fs.readFileSync(path, 'utf8') and friends: open, read to the end, close.
    //
    // A read that ran the heap out would fail where the interpreter has no
    // room left to say so (it throws null), so the read stops first, with
    // ERR_FS_FILE_TOO_LARGE. Before a chunk is read, the heap is measured
    // whenever the reads since the last measurement may have used up a
    // quarter of the room then left: a chunk is held twice while it arrives
    // (the host's bytes and their copy), its copy stays, at the allocator's
    // cost per byte (measured, at least 2), and the concatenation at the end
    // needs the total once more. Reads under 64 KiB are never measured.
    function* readAll(fd, size, pathForErrors) {
      const chunks = [];
      let total = 0;
      let want = Math.min(size > 0 ? size + 1 : 65536, kMaxChunk, heapBytes);
      let next = 65536; // the total that needs a measurement before more is read
      let cost = 2; // heap held per byte kept
      let last; // [total, held] at the last measurement
      for (;;) {
        if (total + want > next) {
          const [room, held] = heapRoom();
          if (last !== undefined && total > last[0]) {
            cost = Math.min(16, Math.max(cost, (held - last[1]) / (total - last[0])));
          }
          last = [total, held];
          // What is left once the total so far can be concatenated and this
          // chunk can arrive.
          const spare = room - total - 2 * want;
          if (spare < (cost + 1) * want) throw tooLarge();
          next = total + Math.max(want, spare / (cost + 1) / 2);
        }
        const { bytes } = yield [{ op: 'read', fd, length: want, position: null }, undefined,
          { path: pathForErrors ?? null }];
        if (bytes === undefined || bytes.byteLength === 0) break;
        total += bytes.byteLength;
        if (total > heapBytes) {
          throw codeError('ERR_FS_FILE_TOO_LARGE', `File size exceeds interpreter heap limit (${heapBytes} bytes)`);
        }
        chunks.push(new Uint8Array(bytes));
        want = Math.min(65536, heapBytes - total + 1);
      }
      // The concatenation, measured if anything was read since the last look.
      if (last !== undefined && total > last[0] && heapRoom()[0] < total) throw tooLarge();
      return concat(chunks);
    }

    // uv_fs_scandir sorts entries by name, byte by byte (alphasort in the C
    // locale); readDir answers in the directory's own order.
    const scandirOrder = (entries) => {
      const key = (name) => (typeof name === 'string' ? Buffer().from(name, 'utf8') : Buffer().from(name.base64, 'base64'));
      return entries.map((entry) => [key(entry[0]), entry]).sort((a, b) => Buffer().compare(a[0], b[0])).map((pair) => pair[1]);
    };

    const shared = {
      scandirOrder,
      n, heapBytes, Buffer, path, pathOf, asGiven, isRelativeToScriptCwd: (sent) => env.scriptCwd !== undefined && given.has(sent),
      encode, uvException, errnoException, codeError, failure, validFd, validMode,
      asyncResource, callIn, runSync, runAsync, complete, withContext, offset, view, copyInto, concat, one, only, statOf, readAll,
      StatResult, StatFsResult, FSReqCallback, kUsePromises, kFsStatsFieldsNumber,
      statValues, bigintStatValues, statFsValues, bigintStatFsValues, fillStat,
      S_IFMT, S_IFDIR, S_IFREG, S_IFLNK, S_IFIFO, S_IFSOCK, isDir, constants, ObjectFreeze,
      nextAsyncId: () => hooksModule().newAsyncId(),
    };
    // process.chdir (src/node_process_methods.cc Chdir): the script's own
    // working directory, which must be a directory the agent may read.
    // bruh's process and the agent's directory stay as they are.
    shared.chdir = (directory) => {
      const base = env.scriptCwd ?? n.cwd ?? '/';
      const target = path().resolve(base, directory);
      let real;
      try {
        const stat = runSync(statOf('stat', target));
        if (!isDir(stat)) throw uvException(-constants().os.errno.ENOTDIR, 'stat');
        real = runSync(one({ op: 'realPath', path: target })).meta.path;
      } catch (error) {
        if (error.code === 'ERR_ACCESS_DENIED') throw error;
        throw uvException(error.errno, 'chdir', base, directory);
      }
      env.scriptCwd = real === n.cwd ? undefined : real;
    };
    env.fsShared = shared;
    return shared;
  };
  env.chdir = (directory) => fsShared(env, loaders).chdir(directory);

  define('fs', (env, loaders) => {
    const s = fsShared(env, loaders);
    const { pathOf, encode, complete, one, only, offset, view, copyInto, concat, StatResult, StatFsResult, kUsePromises,
      runSync, runAsync, uvException, errnoException, codeError, readAll, isDir } = s;
    const errno = () => s.constants().os.errno;

    // FileHandle (src/node_file.cc): an fd that closes once.
    class FileHandle {
      #fd;
      #closing = null;
      constructor(fd, offset, length) {
        if (!Number.isInteger(fd)) throw new TypeError('FileHandle requires an fd');
        this.#fd = fd;
        this.asyncId = s.nextAsyncId();
        if (typeof offset === 'number') this.readOffset = offset;
        if (typeof length === 'number') this.readLength = length;
      }
      get fd() { return this.#fd; }
      getAsyncId() { return this.asyncId; }
      close() {
        if (this.#closing) return this.#closing;
        const fd = this.#fd;
        this.#closing = complete(kUsePromises, (function* () {
          yield [{ op: 'close', fd }];
        })()).finally(() => { this.#fd = -1; });
        return this.#closing;
      }
      closeSync() {
        if (this.#closing || this.#fd === -1) return;
        const fd = this.#fd;
        this.#fd = -1;
        runSync(one({ op: 'close', fd }));
      }
      releaseFD() {
        const fd = this.#fd;
        this.#fd = -1;
        return fd;
      }
      readStart() { return n_enosys(); }
      readStop() { return 0; }
      shutdown() { return n_enosys(); }
      useUserBuffer() {}
    }
    const n_enosys = () => -errno().ENOSYS;

    // The fd form of readFileUtf8/writeFileUtf8 takes an int32.
    const isFd = (value) => typeof value === 'number' && (value | 0) === value;

    // CpDirOptions and CopyDirRecursive: fs.cpSync()'s and fs.cp()'s copy of
    // a directory tree, step by step through the host.
    function* copyUtimes(src, dest) {
      const stat = yield* s.statOf('stat', src, { path: src });
      const time = (t) => t[0] + t[1] / 1e9;
      yield [{ op: 'utimes', path: dest, atime: time(stat.atime), mtime: time(stat.mtime), follow: true }, undefined, { syscall: 'utime', path: dest }];
    }
    // std::filesystem errors carry the errno and its strerror() text.
    const cpStd = (error, filePath) => errnoException(-error.errno, 'cp', s.n.strerror(-error.errno), filePath);
    const cpEexist = (dest) => codeError('ERR_FS_CP_EEXIST',
      `[ERR_FS_CP_EEXIST]: Target already exists: cp returned EEXIST (${dest} already exists)`);
    // Errors from the host, as the copy reports them.
    function* attempt(operation, onError) {
      try {
        return yield* operation;
      } catch (error) {
        if (error && error.code === 'ERR_ACCESS_DENIED') throw error;
        throw onError(error);
      }
    }
    function* exists(filePath, follow = true) {
      try {
        return yield* s.statOf(follow ? 'stat' : 'lstat', filePath);
      } catch (error) {
        if (error.code === 'ERR_ACCESS_DENIED') throw error;
        return null;
      }
    }
    const absolute = (p) => s.path().resolve(env.scriptCwd ?? s.n.cwd ?? '/', p);
    const insideDir = (src, dest) => {
      const parts = (p) => absolute(p).split('/').filter(Boolean);
      const a = parts(src), b = parts(dest);
      return a.length <= b.length && a.every((part, i) => part === b[i]);
    };
    function* weaklyCanonical(p) {
      try {
        return (yield [{ op: 'realPath', path: p }]).meta.path;
      } catch (error) {
        if (error.code === 'ERR_ACCESS_DENIED') throw error;
        const { dirname, basename, normalize } = s.path();
        if (dirname(p) === p) return normalize(p);
        return s.path().join(yield* weaklyCanonical(dirname(p)), basename(p));
      }
    }
    function* copyDirRecursive(src, dest, options) {
      const { join } = s.path();
      let destExisted = false;
      if (options.fresh) {
        yield* attempt(one({ op: 'mkdir', path: dest, mode: 0o777, recursive: false }), (e) => e);
      } else {
        destExisted = (yield* exists(dest)) !== null;
        yield* attempt(one({ op: 'mkdir', path: dest, mode: 0o777, recursive: true }), (e) => cpStd(e, dest));
      }
      const contents = function* (from, to) {
        const { meta } = yield* attempt(one({ op: 'readDir', path: from }), (e) => cpStd(e, from));
        for (const { 0: name, 1: kind } of meta.entries) {
          const entry = join(from, name);
          const target = join(to, name);
          const isSymlink = kind === 3;
          if (isSymlink && options.dereference) {
            yield* s.statOf('stat', entry, { path: entry });
          }
          if (isSymlink && !options.dereference) {
            if (options.verbatimSymlinks) {
              const { meta: link } = yield* attempt(one({ op: 'readLink', path: entry }), (e) => cpStd(e, to));
              yield* attempt(one({ op: 'symlink', target: link.path, path: target }), (e) => cpStd(e, to));
              continue;
            }
            const { meta: link } = yield* attempt(one({ op: 'readLink', path: entry }), (e) => cpStd(e, to));
            const linkTarget = link.path;
            if ((yield* exists(target)) !== null) {
              const destLink = yield* exists(target, false);
              if (destLink && (destLink.mode & s.S_IFMT) === s.S_IFLNK) {
                const { meta: current } = yield* attempt(one({ op: 'readLink', path: target }), (e) => cpStd(e, to));
                const targetStat = yield* exists(linkTarget);
                if (targetStat && isDir(targetStat) && insideDir(linkTarget, current.path)) {
                  throw codeError('ERR_FS_CP_EINVAL', `Cannot copy ${linkTarget} to a subdirectory of self ${current.path}`);
                }
                const destStat = yield* exists(target);
                if (destStat && isDir(destStat) && insideDir(current.path, linkTarget)) {
                  throw codeError('ERR_FS_CP_SYMLINK_TO_SUBDIRECTORY', `cannot overwrite ${current.path} with ${linkTarget}`);
                }
                yield* attempt(one({ op: 'unlink', path: target }), (e) => cpStd(e, to));
              } else if (destLink && (destLink.mode & s.S_IFMT) === s.S_IFREG) {
                throw errnoException(errno().EEXIST, 'cp', s.n.strerror(errno().EEXIST), target);
              }
            }
            let resolved;
            if (options.fresh) {
              resolved = s.path().isAbsolute(linkTarget) ? linkTarget : absolute(join(from, linkTarget));
            } else {
              resolved = yield* weaklyCanonical(s.path().isAbsolute(linkTarget) ? linkTarget : absolute(join(from, linkTarget)));
            }
            yield* attempt(one({ op: 'symlink', target: resolved, path: target }), (e) => cpStd(e, to));
            continue;
          }
          const stat = isSymlink ? yield* exists(entry) : null;
          const type = isSymlink ? (stat ? stat.mode & s.S_IFMT : 0) : ({ 1: s.S_IFREG, 2: s.S_IFDIR }[kind] ?? -1);
          if (type === s.S_IFDIR) {
            let created = true;
            if (options.fresh) {
              yield* attempt(one({ op: 'mkdir', path: target, mode: 0o777, recursive: false }), (e) => e);
            } else {
              const there = yield* exists(target);
              if (isSymlink && there) {
                created = false;
              } else {
                try {
                  yield* one({ op: 'mkdir', path: target, mode: 0o777, recursive: false });
                } catch (error) {
                  if (error.code === 'ERR_ACCESS_DENIED') throw error;
                  if (error.code === 'EEXIST' && there && isDir(there)) created = false;
                  else throw cpStd(error, target);
                }
              }
            }
            const subSpecial = yield* contents(entry, target);
            if (subSpecial) return subSpecial;
            if (created) {
              const mode = (yield* s.statOf('stat', entry)).mode & 0o7777;
              yield* attempt(one({ op: 'chmod', path: target, mode }), (e) => cpStd(e, target));
            }
            if (options.preserveTimestamps) yield* copyUtimes(entry, target);
          } else if (type === s.S_IFREG) {
            if (isSymlink && !options.fresh) {
              const destStat = yield* exists(target, false);
              if (destStat !== null) {
                if (!options.force) {
                  if (options.errorOnExist) throw cpEexist(target);
                  continue;
                }
                if (isDir(destStat)) {
                  yield* attempt(one({ op: 'rm', path: target, recursive: true, force: true }), (e) => cpStd(e, target));
                } else {
                  yield* attempt(one({ op: 'unlink', path: target }), (e) => cpStd(e, target));
                }
              }
            }
            let copied = true;
            if (options.fresh) {
              yield* attempt(one({ op: 'copyFile', from: entry, to: target, flags: options.mode | 1 }),
                (e) => uvException(e.errno, 'copyfile', target));
            } else {
              const there = yield* exists(target);
              if (there && !options.force) {
                if (options.errorOnExist) throw cpEexist(target);
                copied = false;
              } else {
                yield* attempt(one({ op: 'copyFile', from: entry, to: target, flags: 0 }),
                  (e) => (e.code === 'EEXIST' ? cpEexist(target) : cpStd(e, to)));
              }
            }
            if (copied && options.preserveTimestamps) yield* copyUtimes(entry, target);
            if (copied) {
              const mode = (yield* s.statOf('stat', entry)).mode & 0o7777;
              yield* attempt(one({ op: 'chmod', path: target, mode }), (e) => cpStd(e, target));
            }
          } else if (options.fresh) {
            const special = stat ? stat.mode & s.S_IFMT : kind === 5 ? s.S_IFSOCK : kind === 4 ? s.S_IFIFO : 0;
            return { special: special === s.S_IFSOCK ? 'socket' : special === s.S_IFIFO ? 'fifo' : 'unknown', path: target };
          }
        }
        return undefined;
      };
      const special = yield* contents(src, dest);
      if (special) return special;
      if (!destExisted) {
        const mode = (yield* s.statOf('stat', src)).mode & 0o7777;
        yield* attempt(one({ op: 'chmod', path: dest, mode }), (e) => cpStd(e, dest));
      }
      if (options.preserveTimestamps) yield* copyUtimes(src, dest);
      return undefined;
    }

    // ReadDirRecursive: breadth first, each directory's entries in scandir
    // order; symbolic links to directories are followed (nodejs/node#52663),
    // each linked directory once.
    function* readdirRecursive(base, encoding, withTypes) {
      const { join } = s.path();
      const names = [], types = [], counts = [], dirs = [];
      const queue = [''];
      const seen = new Set();
      while (queue.length > 0) {
        const relative = queue.shift();
        const dir = relative === '' ? base : join(base, relative);
        const { meta } = yield [{ op: 'readDir', path: dir }, undefined, { syscall: 'scandir', path: dir }];
        for (const { 0: name, 1: kind } of s.scandirOrder(meta.entries)) {
          const child = relative === '' ? name : `${relative}/${name}`;
          names.push(encode(withTypes ? name : child, encoding));
          types.push(kind);
          let descend = kind === 2;
          if (kind === 3 || kind === 0) {
            try {
              const stat = yield* s.statOf('stat', join(dir, name));
              const key = `${stat.dev}:${stat.ino}`;
              if (isDir(stat) && !seen.has(key)) {
                seen.add(key);
                descend = true;
              }
            } catch (error) {
              if (error.code === 'ERR_ACCESS_DENIED') throw error;
            }
          }
          if (descend) queue.push(child);
        }
        counts.push(meta.entries.length);
        dirs.push(encode(relative, encoding));
      }
      if (!withTypes) return names;
      return [names, Uint8Array.from(types), Uint32Array.from(counts), dirs];
    }

    // An fd's or path's whole content as UTF-8 (ReadFileUtf8).
    function* readFileUtf8(target, flags) {
      let fd = target;
      if (!isFd(target)) {
        const filePath = pathOf(target);
        // Open with O_NONBLOCK so a FIFO without a writer cannot block a
        // host worker thread forever; regular files ignore O_NONBLOCK.
        const openFlags = flags | s.constants().fs.O_NONBLOCK;
        fd = (yield [{ op: 'open', path: filePath, flags: openFlags, mode: 0o666 }, undefined, { syscall: 'open', path: filePath }]).meta.fd;
      }
      try {
        const stat = (yield [{ op: 'fstat', fd }, undefined, { path: null }]).meta.stat;
        if ((stat.mode & s.S_IFMT) === s.S_IFREG && Number(stat.size) > s.heapBytes) {
          throw codeError('ERR_FS_FILE_TOO_LARGE', `File size (${stat.size}) exceeds interpreter heap limit (${s.heapBytes} bytes)`);
        }
        const bytes = yield* readAll(fd, 0, null);
        return s.Buffer().from(bytes.buffer, bytes.byteOffset, bytes.byteLength).utf8Slice(0, bytes.byteLength);
      } finally {
        if (!isFd(target)) runSync(one({ op: 'close', fd }));
      }
    }

    function* writeAll(fd, data) {
      let written = 0;
      while (written < data.byteLength) {
        const { meta } = yield [{ op: 'write', fd, position: null }, view(data, written, data.byteLength - written), { path: null }];
        written += meta.count;
        if (meta.count === 0) break;
      }
    }

    // ReadFileJob: open, fstat, read, close in one go; a file larger than
    // `limit` comes back open, with its size.
    class ReadFileJob {
      constructor(filePath, flags, limit, trackFd) {
        this.path = pathOf(filePath);
        this.flags = flags;
        this.limit = limit < 0 ? 0 : limit;
        this.trackFd = trackFd === true;
        s.asyncResource(this, 'FSREQCALLBACK');
      }
      run() {
        const job = this;
        runAsync((function* () {
          const options = { path: job.path };
          const { meta: opened } = yield [{ op: 'open', path: job.path, flags: job.flags, mode: 0o666 }, undefined, options];
          const fd = opened.fd;
          let stat;
          try {
            stat = (yield [{ op: 'fstat', fd }, undefined, options]).meta.stat;
          } catch (error) {
            yield* closeQuietly(fd);
            throw error;
          }
          const size = (stat.mode & s.S_IFMT) === s.S_IFREG ? Number(stat.size) : 0;
          if (size > job.limit) return { fd, size };
          let data;
          try {
            data = yield* readAll(fd, size, job.path);
          } catch (error) {
            yield* closeQuietly(fd);
            throw error;
          }
          let closeError;
          try {
            yield [{ op: 'close', fd }, undefined, { path: null }];
          } catch (error) {
            closeError = error;
          }
          return { data, closeError };
        })(), (error, result) => s.callIn(job, () => {
          if (error) return job.ondone(error, undefined, -1, undefined, undefined);
          if (result.fd !== undefined) return job.ondone(null, undefined, result.fd, result.size, undefined);
          const buffer = s.Buffer().from(result.data.buffer, result.data.byteOffset, result.data.byteLength);
          job.ondone(null, buffer, -1, undefined, result.closeError);
        }));
        return undefined;
      }
    }
    function* closeQuietly(fd) {
      try { yield [{ op: 'close', fd }]; } catch {}
    }
    // WriteFileJob: open, write all, close in one go.
    class WriteFileJob {
      constructor(filePath, flags, mode, data) {
        this.path = pathOf(filePath);
        this.flags = flags;
        this.mode = mode;
        this.data = new Uint8Array(view(data, 0, data.byteLength));
        s.asyncResource(this, 'FSREQCALLBACK');
      }
      run() {
        const job = this;
        runAsync((function* () {
          const { meta } = yield [{ op: 'open', path: job.path, flags: job.flags, mode: job.mode }, undefined, { path: job.path }];
          let failed;
          try {
            yield* writeAll(meta.fd, job.data);
          } catch (error) {
            failed = error;
          }
          try {
            yield [{ op: 'close', fd: meta.fd }, undefined, { path: null }];
          } catch (error) {
            failed ??= error;
          }
          if (failed) throw failed;
        })(), (error) => s.callIn(job, () => job.ondone(error ?? null)));
        return undefined;
      }
    }
    // CpDirJob: fs.cp()'s directory copy into a fresh destination.
    class CpDirJob {
      constructor(src, dest, force, dereference, errorOnExist, verbatimSymlinks, preserveTimestamps, mode) {
        this.src = pathOf(src);
        this.dest = pathOf(dest);
        this.options = {
          force: force === true, dereference: dereference === true, errorOnExist: errorOnExist === true,
          verbatimSymlinks: verbatimSymlinks === true, preserveTimestamps: preserveTimestamps === true,
          fresh: true, mode: mode | 0,
        };
        s.asyncResource(this, 'FSREQCALLBACK');
      }
      run() {
        runAsync(copyDirRecursive(this.src, this.dest, this.options), (error, special) => s.callIn(this, () => {
          if (error) return this.ondone(error);
          if (special) return this.ondone(null, special.special, special.path);
          this.ondone(null);
        }));
      }
    }
    // StatWatcher: polling needs a timer per path and stat traffic the host
    // would admit on every tick; not provided yet.
    // StatWatcher (src/node_stat_watcher.cc over uv_fs_poll): a stat of the
    // path every `interval` ms through the gate, reporting when it changed
    // or started failing. `onchange(status, stats)` gets the current stat at
    // 0 and the previous one at kFsStatsFieldsNumber, as Node fills them.
    const zeroStat = {
      dev: '0', mode: 0, nlink: '0', uid: 0, gid: 0, rdev: '0', blksize: '0', ino: '0', size: '0', blocks: '0',
      atime: [0, 0], mtime: [0, 0], ctime: [0, 0], birthtime: [0, 0],
    };
    // statbuf_eq in libuv's fs-poll.c.
    const sameStat = (a, b) => ['ctime', 'mtime', 'birthtime'].every((k) => a[k][0] === b[k][0] && a[k][1] === b[k][1]) &&
      ['size', 'mode', 'uid', 'gid', 'ino', 'dev'].every((k) => a[k] === b[k]);
    let timers;
    class StatWatcher {
      #path; #interval = 1; #timer = null; #refed = true; #closed = false; #started = 0;
      #prev = zeroStat; #busy = 0; #first = null;
      constructor(bigint) { this.bigint = bigint === true; this.asyncId = s.nextAsyncId(); }
      getAsyncId() { return this.asyncId; }
      start(filePath, interval) {
        this.#path = pathOf(filePath);
        this.#interval = (interval >>> 0) || 1;
        this.#started = Date.now();
        // The first stat now, so a refusal throws here as Node's permission
        // check does; its outcome is reported from the loop.
        this.#first = this.#stat();
        this.#schedule(0);
        return undefined;
      }
      #stat() {
        try {
          return { status: 0, stat: runSync(s.statOf('stat', this.#path)) };
        } catch (error) {
          if (error.code === 'ERR_ACCESS_DENIED') throw error;
          return { status: typeof error.errno === 'number' ? error.errno : -errno().EIO, stat: null };
        }
      }
      #schedule(delay) {
        timers ??= loaders.require('timers');
        this.#timer = timers.setTimeout(() => this.#poll(), delay);
        if (!this.#refed) this.#timer.unref();
      }
      #emit(status, current, previous) {
        const array = this.bigint ? s.bigintStatValues : s.statValues;
        s.fillStat(array, current, 0);
        s.fillStat(array, previous, s.kFsStatsFieldsNumber);
        if (typeof this.onchange === 'function') this.onchange(status, array);
      }
      #poll() {
        if (this.#closed) return;
        let outcome;
        try {
          outcome = this.#first ?? this.#stat();
        } catch {
          outcome = { status: -errno().EACCES, stat: null };
        }
        this.#first = null;
        if (outcome.status !== 0) {
          if (this.#busy !== outcome.status) {
            this.#busy = outcome.status;
            this.#emit(outcome.status, zeroStat, this.#prev);
          }
        } else {
          const changed = this.#busy !== 0 && (this.#busy < 0 || !sameStat(this.#prev, outcome.stat));
          const previous = this.#prev;
          this.#prev = outcome.stat;
          this.#busy = 1;
          if (changed) this.#emit(0, outcome.stat, previous);
        }
        if (this.#closed) return;
        const elapsed = Date.now() - this.#started;
        this.#schedule(this.#interval - (elapsed % this.#interval));
      }
      close() {
        this.#closed = true;
        if (this.#timer) timers.clearTimeout(this.#timer);
        this.#timer = null;
      }
      ref() { this.#refed = true; this.#timer?.ref(); return this; }
      unref() { this.#refed = false; this.#timer?.unref(); return this; }
      hasRef() { return this.#refed && !this.#closed; }
    }

    const binding = {
      kUsePromises,
      kFsStatsFieldsNumber: s.kFsStatsFieldsNumber,
      statValues: s.statValues,
      bigintStatValues: s.bigintStatValues,
      statFsValues: s.statFsValues,
      bigintStatFsValues: s.bigintStatFsValues,
      FSReqCallback: s.FSReqCallback,
      FileHandle,
      ReadFileJob,
      WriteFileJob,
      CpDirJob,
      StatWatcher,

      access(filePath, mode, req) {
        return complete(req, only({ op: 'access', path: pathOf(filePath), mode: mode | 0 }));
      },
      close(fd, req) {
        return complete(req, only({ op: 'close', fd }));
      },
      existsSync(filePath) {
        try {
          runSync(one({ op: 'access', path: pathOf(filePath), mode: 0 }));
          return true;
        } catch (error) {
          if (error && error.code === 'ERR_ACCESS_DENIED') throw error;
          return false;
        }
      },
      open(filePath, flags, mode, req) {
        return complete(req, (function* () {
          return (yield [{ op: 'open', path: pathOf(filePath), flags, mode }]).meta.fd;
        })());
      },
      openFileHandle(filePath, flags, mode, req, ctx) {
        const name = pathOf(filePath);
        const operation = (function* () {
          return new FileHandle((yield [{ op: 'open', path: name, flags, mode }]).meta.fd);
        })();
        if (req === undefined) return s.withContext(ctx, operation);
        return complete(req, operation);
      },
      read(fd, buffer, start, length, position, req) {
        if (!ArrayBuffer.isView(buffer)) {
          throw new TypeError('The "buffer" argument must be an instance of ArrayBufferView');
        }
        const offsetArg = start === undefined ? 0 : start;
        const lengthArg = length === undefined ? buffer.byteLength - offsetArg : length;
        if (typeof offsetArg !== 'number' || !Number.isInteger(offsetArg) || offsetArg < 0 || offsetArg > buffer.byteLength) {
          throw Object.assign(new RangeError('The value of "offset" is out of range'), { code: 'ERR_OUT_OF_RANGE' });
        }
        if (typeof lengthArg !== 'number' || !Number.isInteger(lengthArg) || lengthArg < 0 || lengthArg > buffer.byteLength - offsetArg) {
          throw Object.assign(new RangeError('The value of "length" is out of range'), { code: 'ERR_OUT_OF_RANGE' });
        }
        const at = offset(position);
        return complete(req, (function* () {
          const { bytes } = yield [{ op: 'read', fd, length: lengthArg, position: at < 0 ? null : at }];
          return copyInto(bytes, buffer, offsetArg);
        })());
      },
      readBuffers(fd, buffers, position, req) {
        const at = offset(position);
        return complete(req, (function* () {
          let total = 0;
          for (const buffer of buffers) {
            total += buffer.byteLength;
            if (total > s.heapBytes) {
              throw Object.assign(new RangeError(`Total readBuffers length exceeds interpreter heap limit (${s.heapBytes} bytes)`), { code: 'ERR_OUT_OF_RANGE' });
            }
          }
          const { bytes } = yield [{ op: 'read', fd, length: total, position: at < 0 ? null : at }];
          if (bytes === undefined) return 0;
          const source = new Uint8Array(bytes);
          let done = 0;
          for (const buffer of buffers) {
            if (done >= source.length) break;
            const part = source.subarray(done, done + buffer.byteLength);
            view(buffer, 0, part.length).set(part);
            done += part.length;
          }
          return source.length;
        })());
      },
      readFileUtf8(target, flags) {
        return runSync(readFileUtf8(target, flags));
      },
      writeFileUtf8(target, data, flags, mode) {
        const bytes = typeof data === 'string' ? s.Buffer().from(data, 'utf8') : data;
        runSync((function* () {
          if (isFd(target)) return yield* writeAll(target, bytes);
          // One host request (open with these flags, write it all, close):
          // one admission and round trip instead of three or more. A failure
          // reports syscall 'open' with the path, as opening does; a write
          // failing after the open (ENOSPC) is reported the same way.
          const filePath = pathOf(target);
          yield [{ op: 'writeFile', path: filePath, flags, mode }, bytes, { syscall: 'open', path: filePath }];
        })());
      },
      fdatasync(fd, req) {
        return complete(req, only({ op: 'fsync', fd, dataOnly: true }));
      },
      fsync(fd, req) {
        return complete(req, only({ op: 'fsync', fd, dataOnly: false }));
      },
      rename(from, to, req) {
        return complete(req, only({ op: 'rename', from: pathOf(from), to: pathOf(to) }));
      },
      ftruncate(fd, length, req) {
        return complete(req, only({ op: 'ftruncate', fd, length }));
      },
      rmdir(filePath, req) {
        return complete(req, only({ op: 'rmdir', path: pathOf(filePath) }));
      },
      rmSync(filePath, maxRetries, recursive, retryDelay) {
        const name = pathOf(filePath);
        let stat;
        try {
          stat = runSync(s.statOf('lstat', name));
        } catch (error) {
          if (error.code === 'ENOENT') return;
          throw error;
        }
        if (isDir(stat) && !recursive) {
          throw codeError('ERR_FS_EISDIR', `Path is a directory: ${name}`);
        }
        const retryable = new Set(['EBUSY', 'EMFILE', 'ENFILE', 'ENOTEMPTY', 'EPERM']);
        for (let tries = maxRetries | 0; ; tries--) {
          try {
            runSync(one({ op: 'rm', path: name, recursive: recursive === true, force: true }));
            return;
          } catch (error) {
            if (error.code === 'ERR_ACCESS_DENIED') throw error;
            if (retryable.has(error.code) && tries > 0) continue;
            const e = errno();
            const messages = { EPERM: 'Operation not permitted:', ENOTEMPTY: 'Directory not empty:',
              ENOTDIR: 'Not a directory:', EACCES: 'Permission denied:' };
            const message = messages[error.code];
            if (message) throw errnoException(e[error.code], 'rm', message, name);
            throw errnoException(-error.errno, 'rm', `Unknown error: ${s.n.strerror(-error.errno)}`, name);
          }
        }
      },
      mkdir(filePath, mode, recursive, req) {
        return complete(req, (function* () {
          const sent = pathOf(filePath);
          if (recursive === true && s.isRelativeToScriptCwd(sent)) {
            yield [{ op: 'stat', path: env.scriptCwd }, undefined, { syscall: 'mkdir', path: sent }];
          }
          const { meta } = yield [{ op: 'mkdir', path: sent, mode, recursive: recursive === true }];
          return recursive === true && meta.path != null ? s.asGiven(meta.path, sent) : undefined;
        })());
      },
      readdir(filePath, encoding, withTypes, req) {
        return complete(req, (function* () {
          const { meta } = yield [{ op: 'readDir', path: pathOf(filePath) }];
          const entries = s.scandirOrder(meta.entries);
          const names = entries.map((entry) => encode(entry[0], encoding));
          return withTypes === true ? [names, entries.map((entry) => entry[1])] : names;
        })());
      },
      readdirRecursive(filePath, encoding, withTypes, req) {
        return complete(req, readdirRecursive(pathOf(filePath), encoding, withTypes === true));
      },
      // 0 for a file, 1 for a directory, a negative errno otherwise. Module
      // loading asks often; a refusal reads as EACCES.
      internalModuleStat(...args) {
        const filePath = pathOf(args[args.length - 1]);
        try {
          return isDir(runSync(s.statOf('stat', filePath))) ? 1 : 0;
        } catch (error) {
          return typeof error.errno === 'number' ? error.errno : -errno().EACCES;
        }
      },
      stat(filePath, bigint, req, throwIfNoEntry) {
        const quiet = throwIfNoEntry === false;
        return complete(req, (function* () {
          try {
            return new StatResult((yield [{ op: 'stat', path: pathOf(filePath) }]).meta.stat);
          } catch (error) {
            if (quiet && (error.code === 'ENOENT' || error.code === 'ENOTDIR')) return undefined;
            throw error;
          }
        })(), bigint === true);
      },
      lstat(filePath, bigint, req, throwIfNoEntry) {
        const quiet = (req === undefined || req === null) && throwIfNoEntry === false;
        return complete(req, (function* () {
          try {
            return new StatResult((yield [{ op: 'lstat', path: pathOf(filePath) }]).meta.stat);
          } catch (error) {
            if (quiet && error.code === 'ENOENT') return undefined;
            throw error;
          }
        })(), bigint === true);
      },
      fstat(fd, bigint, req) {
        return complete(req, (function* () {
          return new StatResult((yield [{ op: 'fstat', fd }]).meta.stat);
        })(), bigint === true);
      },
      statfs(filePath, bigint, req) {
        return complete(req, (function* () {
          return new StatFsResult((yield [{ op: 'statfs', path: pathOf(filePath) }]).meta.statfs);
        })(), bigint === true);
      },
      link(from, to, req) {
        return complete(req, only({ op: 'link', from: pathOf(from), to: pathOf(to) }));
      },
      symlink(target, filePath, flags, req) {
        return complete(req, only({ op: 'symlink', target: pathOf(target), path: pathOf(filePath) }));
      },
      readlink(filePath, encoding, req) {
        return complete(req, (function* () {
          return encode((yield [{ op: 'readLink', path: pathOf(filePath) }]).meta.path, encoding);
        })());
      },
      unlink(filePath, req) {
        return complete(req, only({ op: 'unlink', path: pathOf(filePath) }));
      },
      writeBuffer(fd, buffer, start, length, position, req, ctx) {
        const at = offset(position);
        const operation = (function* () {
          return (yield [{ op: 'write', fd, position: at < 0 ? null : at }, view(buffer, start, length)]).meta.count;
        })();
        if (req === undefined) return s.withContext(ctx, operation);
        return complete(req, operation);
      },
      writeBuffers(fd, chunks, position, req) {
        const at = offset(position);
        return complete(req, (function* () {
          return (yield [{ op: 'write', fd, position: at < 0 ? null : at }, concat(chunks)]).meta.count;
        })());
      },
      writeString(fd, text, position, encoding, req, ctx) {
        const at = offset(position);
        const bytes = s.Buffer().from(`${text}`, typeof encoding === 'string' ? encoding : 'utf8');
        const operation = (function* () {
          return (yield [{ op: 'write', fd, position: at < 0 ? null : at }, bytes]).meta.count;
        })();
        if (req === undefined) return s.withContext(ctx, operation);
        return complete(req, operation);
      },
      realpath(filePath, encoding, req) {
        return complete(req, (function* () {
          return encode((yield [{ op: 'realPath', path: pathOf(filePath) }]).meta.path, encoding);
        })());
      },
      copyFile(from, to, flags, req) {
        return complete(req, only({ op: 'copyFile', from: pathOf(from), to: pathOf(to), flags: flags | 0 }));
      },
      chmod(filePath, mode, req) {
        return complete(req, only({ op: 'chmod', path: pathOf(filePath), mode }));
      },
      fchmod(fd, mode, req) {
        return complete(req, only({ op: 'fchmod', fd, mode }));
      },
      chown(filePath, uid, gid, req) {
        // uid_t: -1 leaves the owner as it is.
        return complete(req, only({ op: 'chown', path: pathOf(filePath), uid: uid >>> 0, gid: gid >>> 0, follow: true }));
      },
      fchown(fd, uid, gid, req) {
        return complete(req, only({ op: 'fchown', fd, uid: uid >>> 0, gid: gid >>> 0 }));
      },
      lchown(filePath, uid, gid, req) {
        return complete(req, only({ op: 'chown', path: pathOf(filePath), uid: uid >>> 0, gid: gid >>> 0, follow: false }));
      },
      utimes(filePath, atime, mtime, req) {
        return complete(req, only({ op: 'utimes', path: pathOf(filePath), atime, mtime, follow: true }));
      },
      futimes(fd, atime, mtime, req) {
        return complete(req, only({ op: 'futimes', fd, atime, mtime }));
      },
      lutimes(filePath, atime, mtime, req) {
        return complete(req, only({ op: 'utimes', path: pathOf(filePath), atime, mtime, follow: false }));
      },
      mkdtemp(prefix, encoding, req) {
        const template = pathOf(prefix);
        return complete(req, (function* () {
          const { meta } = yield [{ op: 'mkdtemp', prefix: template }, undefined, { path: `${s.asGiven(template, null)}XXXXXX` }];
          return encode(s.asGiven(meta.path, template), encoding);
        })());
      },
      // 1 when the file starts with WebAssembly's magic number, else 0.
      getFormatOfExtensionlessFile(filePath) {
        try {
          return runSync((function* () {
            const { meta } = yield [{ op: 'open', path: pathOf(filePath), flags: 0, mode: 0 }];
            try {
              const { bytes } = yield [{ op: 'read', fd: meta.fd, length: 4, position: 0 }];
              const magic = bytes ? new Uint8Array(bytes) : new Uint8Array(0);
              return magic.length === 4 && magic[0] === 0 && magic[1] === 0x61 && magic[2] === 0x73 && magic[3] === 0x6d ? 1 : 0;
            } finally {
              runSync(one({ op: 'close', fd: meta.fd }));
            }
          })());
        } catch {
          return 0;
        }
      },
      cpSyncCheckPaths(src, dest, dereference, recursive) {
        const srcPath = pathOf(src);
        const destPath = pathOf(dest);
        runSync((function* () {
          // As node_file.cc has it: `dereference` reads the link itself.
          let srcStat;
          try {
            srcStat = yield* s.statOf(dereference ? 'lstat' : 'stat', srcPath);
          } catch (error) {
            if (error.code === 'ERR_ACCESS_DENIED') throw error;
            throw uvException(error.errno, dereference ? 'stat' : 'lstat', srcPath);
          }
          const destStat = yield* exists(destPath, dereference === true);
          const srcType = srcStat.mode & s.S_IFMT;
          const srcIsDir = srcType === s.S_IFDIR || (dereference === true && srcType === s.S_IFLNK);
          const same = function* (a, b) {
            const first = yield* exists(a), second = yield* exists(b);
            return first !== null && second !== null && first.dev === second.dev && first.ino === second.ino;
          };
          if (destStat !== null) {
            if (yield* same(srcPath, destPath)) {
              throw codeError('ERR_FS_CP_EINVAL', `src and dest cannot be the same ${destPath}`);
            }
            const destIsDir = isDir(destStat);
            if (srcIsDir && !destIsDir) {
              throw codeError('ERR_FS_CP_DIR_TO_NON_DIR', `Cannot overwrite non-directory ${destPath} with directory ${srcPath}`);
            }
            if (!srcIsDir && destIsDir) {
              throw codeError('ERR_FS_CP_NON_DIR_TO_DIR', `Cannot overwrite directory ${destPath} with non-directory ${srcPath}`);
            }
          }
          const srcSlash = srcPath.endsWith('/') ? srcPath : `${srcPath}/`;
          if (srcIsDir && destPath.startsWith(srcSlash)) {
            throw codeError('ERR_FS_CP_EINVAL', `Cannot copy ${srcSlash} to a subdirectory of self ${destPath}`);
          }
          const { dirname } = s.path();
          const destParent = dirname(destPath);
          if (dirname(srcPath) !== destParent && destParent !== '.' && dirname(destParent) !== destParent) {
            if (yield* same(srcPath, destParent)) {
              throw codeError('ERR_FS_CP_EINVAL', `Cannot copy ${srcSlash} to a subdirectory of self ${destPath}`);
            }
          }
          if (srcIsDir && recursive !== true) {
            throw codeError('ERR_FS_EISDIR', `Recursive option not enabled, cannot copy a directory: ${srcSlash}`);
          }
          if (srcType === s.S_IFSOCK) throw codeError('ERR_FS_CP_SOCKET', `Cannot copy a socket file: ${destPath}`);
          if (srcType === s.S_IFIFO) throw codeError('ERR_FS_CP_FIFO_PIPE', `Cannot copy a FIFO pipe: ${destPath}`);
          if (destStat === null || (yield* exists(destParent)) === null) {
            try {
              yield* one({ op: 'mkdir', path: destParent, mode: 0o777, recursive: true });
            } catch (error) {
              if (error.code === 'ERR_ACCESS_DENIED') throw error;
            }
          }
        })());
      },
      cpSyncOverrideFile(src, dest, mode, preserveTimestamps) {
        const srcPath = pathOf(src);
        const destPath = pathOf(dest);
        runSync((function* () {
          yield* attempt(one({ op: 'unlink', path: destPath }),
            (e) => errnoException(-e.errno, 'unlink', s.n.strerror(-e.errno), destPath));
          yield* attempt(one({ op: 'copyFile', from: srcPath, to: destPath, flags: mode | 0 }),
            (e) => uvException(e.errno, 'cp', srcPath, destPath));
          if (preserveTimestamps === true) yield* copyUtimes(srcPath, destPath);
        })());
      },
      cpSyncCopyDir(src, dest, force, dereference, errorOnExist, verbatimSymlinks, preserveTimestamps) {
        runSync(copyDirRecursive(pathOf(src), pathOf(dest), {
          force: force === true, dereference: dereference === true, errorOnExist: errorOnExist === true,
          verbatimSymlinks: verbatimSymlinks === true, preserveTimestamps: preserveTimestamps === true,
          fresh: false, mode: 0,
        }));
      },
    };
    // The fd arguments the C++ methods validate (GetValidatedFd) before
    // anything else, and the modes access and copyFile check.
    for (const name of ['close', 'read', 'readBuffers', 'fdatasync', 'fsync', 'ftruncate', 'fstat', 'writeBuffer',
      'writeBuffers', 'writeString', 'fchmod', 'fchown', 'futimes']) {
      const method = binding[name];
      binding[name] = { [name](fd, ...rest) { return method(s.validFd(fd), ...rest); } }[name];
    }
    const { access, copyFile } = binding;
    binding.access = function access_(filePath, mode, ...rest) { return access(filePath, s.validMode(mode, 0), ...rest); };
    binding.copyFile = function copyFile_(from, to, mode, ...rest) { return copyFile(from, to, s.validMode(mode, 0), ...rest); };
    return binding;
  });

  // src/node_dir.cc: a directory handle reads the listing the host returned
  // when it was opened, `bufferSize` entries at a time.
  define('fs_dir', (env, loaders) => {
    const s = fsShared(env, loaders);
    class DirHandle {
      #entries;
      #next = 0;
      constructor(entries) {
        this.#entries = entries;
        this.asyncId = s.nextAsyncId();
      }
      getAsyncId() { return this.asyncId; }
      read(encoding, bufferSize, req) {
        const handle = this;
        return s.complete(req, (function* () {
          const out = [];
          const entries = handle.#entries;
          const size = Math.max(1, Number(bufferSize) || 1);
          for (; handle.#next < entries.length && out.length < size * 2; handle.#next++) {
            out.push(s.encode(entries[handle.#next][0], encoding), entries[handle.#next][1]);
          }
          return out.length === 0 ? null : out;
        })());
      }
      close(req) {
        this.#entries = [];
        return s.complete(req, (function* () {})());
      }
    }
    function* open(filePath, options) {
      const { meta } = yield [{ op: 'readDir', path: s.pathOf(filePath) }, undefined, options];
      return new DirHandle(meta.entries);
    }
    return {
      DirHandle,
      opendir(filePath, encoding, req) {
        return s.complete(req, open(filePath, { syscall: 'opendir' }));
      },
      opendirSync(filePath) {
        return s.runSync(open(filePath, { syscall: 'opendir', path: null }));
      },
    };
  });

  // src/fs_event_wrap.cc: watching is not provided; start() fails as libuv
  // does without a backend, and lib/internal/fs/watchers.js reports it.
  define('fs_event_wrap', (env, loaders) => {
    const s = fsShared(env, loaders);
    // FSEvent (src/fs_event_wrap.cc): a host watch of the path, admitted as
    // reading it. Its events arrive as host-handle events; a referenced
    // watch keeps the loop alive (env.loop.handle[3]).
    const watch = (request) => {
      if (typeof s.n.watchSync !== 'function') {
        return [false, { errno: -s.constants().os.errno.ENOSYS, syscall: 'watch' }];
      }
      const { 0: ok, 1: meta } = s.n.watchSync(JSON.stringify(request));
      return [ok, JSON.parse(meta)];
    };
    class FSEvent {
      #handle = null; #loopHandle = null;
      constructor() { this.asyncId = s.nextAsyncId(); this.initialized = false; }
      getAsyncId() { return this.asyncId; }
      start(filePath, persistent, recursive, encoding) {
        if (this.#handle !== null) return 0;
        const name = s.pathOf(filePath);
        const { 0: ok, 1: meta } = watch({ op: 'start', path: name });
        if (!ok) {
          if (meta.denied !== undefined) throw s.failure(meta, { op: 'watch', path: name });
          return meta.errno;
        }
        this.#handle = meta.handle;
        this.initialized = true;
        this.#loopHandle = env.loop.open('FSEventWrap', this);
        if (persistent === false) env.loop.ref(this.#loopHandle, false);
        env.handles.set(this.#handle, (kind, event) => {
          if (this.#handle === null || typeof this.onchange !== 'function') return;
          const filename = event.filename == null ? null : s.encode(event.filename, encoding);
          this.onchange(0, event.event, filename);
        });
        return 0;
      }
      close() {
        if (this.#handle === null) return;
        if (this.#loopHandle) {
          env.loop.close(this.#loopHandle);
          this.#loopHandle = null;
        }
        env.handles.delete(this.#handle);
        watch({ op: 'stop', handle: this.#handle });
        this.#handle = null;
      }
      ref() {
        if (this.#loopHandle) env.loop.ref(this.#loopHandle, true);
      }
      unref() {
        if (this.#loopHandle) env.loop.ref(this.#loopHandle, false);
      }
      hasRef() { return Boolean(this.#loopHandle?.refed); }
    }
    return { FSEvent };
  });
}
