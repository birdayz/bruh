// A stand-in for src/node_file.cc until the gated fs operations exist
// (RFC 0024 §2): the module loads, and every operation refuses as Node's
// permission model does (CreateAccessDeniedError): a sync call throws
// ERR_ACCESS_DENIED, a callback call rejects its FSReqCallback, a promise
// call rejects. Listed first in BINDING_FILES so the real `fs` binding,
// defined later, replaces it.
define('fs', (env) => {
  const kUsePromises = env.perIsolateSymbols.fs_use_promises_symbol;
  function FSReqCallback(bigint) { this.bigint = bigint; }
  const reads = new Set(['access', 'existsSync', 'open', 'openFileHandle', 'read', 'readFileUtf8', 'readBuffers',
    'readdir', 'readdirRecursive', 'internalModuleStat', 'stat', 'lstat', 'fstat', 'statfs', 'readlink', 'realpath',
    'getFormatOfExtensionlessFile', 'legacyMainResolve', 'cpSyncCheckPaths']);
  const operation = (name) => function (...args) {
    const path = typeof args[0] === 'string' ? args[0] : args[0] instanceof Uint8Array ? String.fromCharCode(...args[0]) : `${args[0]}`;
    const error = env.accessDenied(reads.has(name) ? 'FileSystemRead' : 'FileSystemWrite', path);
    const last = args[args.length - 1];
    if (last === kUsePromises) return Promise.reject(error);
    if (last instanceof FSReqCallback) {
      if (typeof last.oncomplete === 'function') last.oncomplete(error);
      return undefined;
    }
    if (name === 'existsSync') return false;
    throw error;
  };
  const binding = {
    FSReqCallback,
    kUsePromises,
    kFsStatsFieldsNumber: 18,
    statValues: new Float64Array(36),
    bigintStatValues: new BigInt64Array(36),
    statFsValues: new Float64Array(7),
    bigintStatFsValues: new BigInt64Array(7),
  };
  for (const name of ['getFormatOfExtensionlessFile', 'access', 'close', 'existsSync', 'open', 'openFileHandle', 'read',
    'readFileUtf8', 'readBuffers', 'fdatasync', 'fsync', 'rename', 'ftruncate', 'rmdir', 'rmSync', 'mkdir', 'readdir',
    'readdirRecursive', 'internalModuleStat', 'stat', 'lstat', 'fstat', 'statfs', 'link', 'symlink', 'readlink', 'unlink',
    'writeBuffer', 'writeBuffers', 'writeString', 'writeFileUtf8', 'realpath', 'copyFile', 'chmod', 'fchmod', 'chown',
    'fchown', 'lchown', 'utimes', 'futimes', 'lutimes', 'mkdtemp', 'cpSyncCheckPaths', 'cpSyncOverrideFile',
    'cpSyncCopyDir', 'legacyMainResolve']) {
    binding[name] = operation(name);
  }
  for (const name of ['CpDirJob', 'StatWatcher', 'ReadFileJob', 'WriteFileJob', 'FileHandle']) {
    binding[name] = { [name]: function () { throw env.accessDenied('FileSystemRead', name); } }[name];
  }
  return binding;
});

// src/fs_event_wrap.cc and src/node_dir.cc, the same way: watching and
// opening directories refuse.
define('fs_event_wrap', (env) => ({
  FSEvent: function FSEvent() { throw env.accessDenied('FileSystemRead', 'FSEvent'); },
}));
define('fs_dir', (env) => ({
  opendir(path) { throw env.accessDenied('FileSystemRead', `${path}`); },
  opendirSync(path) { throw env.accessDenied('FileSystemRead', `${path}`); },
  DirHandle: function DirHandle() { throw env.accessDenied('FileSystemRead', 'DirHandle'); },
}));
