// src/node_credentials.cc over realm/os.rs (natives.credentials). The
// queries are Node's. The setters resolve their arguments exactly as Node
// does (an unknown name is Node's "unknown credential" result), then refuse
// with the error setuid(2) and friends give an unprivileged process, EPERM:
// a script never changes the process's credentials. A call that would change
// nothing (setting the ids the process already has) succeeds.
define('credentials', (env) => {
  const n = env.natives.credentials;
  const check = (ok, what) => {
    if (!ok) throw new Error(`Assertion failed: ${what}`);
  };
  // V8's Value::IsUint32.
  const isUint32 = (value) => typeof value === 'number' && value >>> 0 === value && !Object.is(value, -0);
  // node::ErrnoException(errno, syscall).
  const errnoException = (errno, syscall) => {
    const code = n.errnoName(errno);
    const error = new Error(`${code}, ${n.strerror(errno)}`);
    error.errno = errno;
    error.code = code;
    error.syscall = syscall;
    return error;
  };
  const EPERM = env.natives.os.errCode('EPERM') * -1;
  // Node reads env->env_vars(), which is what process.env shows: here the
  // script's copy (env.getenv, from boot.js).
  const getenv = (key) => (env.getenv ?? n.getenv)(key);

  function safeGetenv(key) {
    check(typeof key === 'string', 'args[0]->IsString()');
    if (n.restricted()) return undefined;
    return getenv(key);
  }
  function getTempDir() {
    let dir = '';
    const get = (key) => {
      if (!n.restricted()) {
        const value = getenv(key);
        if (value !== undefined) dir = value;
      }
      return dir !== '';
    };
    if (!get('TMPDIR') && !get('TMP') && !get('TEMP')) return undefined;
    if (dir.length > 1 && dir.endsWith('/')) dir = dir.slice(0, -1);
    return dir;
  }
  const binding = { safeGetenv, getTempDir };
  if (!n.posix) return binding;

  // ids(): [uid, euid, gid, egid, suid, sgid].
  const ids = () => n.ids();
  const uidOf = (value) => (isUint32(value) ? value : n.uidByName(String(value)));
  const gidOf = (value) => (isUint32(value) ? value : n.gidByName(String(value)));
  const idArgument = (args) => {
    check(args.length === 1, 'args.Length() == 1');
    check(isUint32(args[0]) || typeof args[0] === 'string', 'args[0]->IsUint32() || args[0]->IsString()');
  };
  // setuid/setgid set the real, effective and saved ids; seteuid/setegid
  // only the effective one. Each changes nothing when they already hold it.
  const setter = (syscall, resolve, unchanged) => function(...args) {
    idArgument(args);
    const id = resolve(args[0]);
    if (id === undefined) return 1;
    if (unchanged(id, ids())) return 0;
    throw errnoException(EPERM, syscall);
  };

  Object.defineProperty(binding, 'implementsPosixCredentials', {
    __proto__: null, value: true, writable: false, enumerable: true, configurable: false,
  });
  Object.assign(binding, {
    getuid() { return ids()[0]; },
    geteuid() { return ids()[1]; },
    getgid() { return ids()[2]; },
    getegid() { return ids()[3]; },
    getgroups() {
      const [err, groups] = n.getgroups();
      if (err !== 0) throw errnoException(err, 'getgroups');
      return groups;
    },
    initgroups(...args) {
      check(args.length === 2, 'args.Length() == 2');
      for (const arg of args) check(isUint32(arg) || typeof arg === 'string', 'args[i]->IsUint32() || args[i]->IsString()');
      const user = isUint32(args[0]) ? n.nameByUid(args[0]) : String(args[0]);
      if (user === undefined) return 1;
      if (gidOf(args[1]) === undefined) return 2;
      throw errnoException(EPERM, 'initgroups');
    },
    setegid: setter('setegid', gidOf, (gid, [, , , egid]) => gid === egid),
    seteuid: setter('seteuid', uidOf, (uid, [, euid]) => uid === euid),
    setgid: setter('setgid', gidOf, (gid, [, , g, eg, , sg]) => gid === g && gid === eg && gid === sg),
    setuid: setter('setuid', uidOf, (uid, [u, eu, , , su]) => uid === u && uid === eu && uid === su),
    setgroups(...args) {
      check(args.length === 1, 'args.Length() == 1');
      check(Array.isArray(args[0]), 'args[0]->IsArray()');
      const groups = args[0];
      for (let i = 0; i < groups.length; i++) {
        if (gidOf(groups[i]) === undefined) return i + 1;
      }
      throw errnoException(EPERM, 'setgroups');
    },
  });
  return binding;
});
