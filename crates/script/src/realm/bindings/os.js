// src/node_os.cc over the libuv queries in realm/os.rs (natives.os). A
// failing query fills the caller's context object as
// Environment::CollectUVExceptionInfo does; lib/os.js turns it into
// ERR_SYSTEM_ERROR.
define('os', (env, loaders) => {
  const n = env.natives.os;
  const isObject = (value) => value !== null && (typeof value === 'object' || typeof value === 'function');
  // CollectUVExceptionInfo: nothing unless `ctx` is an object and `err` set.
  const collect = (ctx, err, syscall) => {
    if (!isObject(ctx) || err === 0) return;
    ctx.errno = err;
    ctx.code = n.errName(err);
    ctx.message = n.errMessage(err);
    ctx.syscall = syscall;
  };
  const last = (args) => args[args.length - 1];
  const check = (ok, what) => {
    // Node CHECKs these and aborts the process; an exception is the most
    // an interpreter can do.
    if (!ok) throw new Error(`Assertion failed: ${what}`);
  };

  function getHostname(...args) {
    const [err, name] = n.hostname();
    if (err !== 0) { check(args.length >= 1, 'args.Length() >= 1'); return collect(last(args), err, 'uv_os_gethostname'); }
    return name;
  }
  function getOSInformation(...args) {
    const [err, info] = n.uname();
    if (err !== 0) { check(args.length >= 1, 'args.Length() >= 1'); return collect(last(args), err, 'uv_os_uname'); }
    return info;
  }
  function getCPUs() {
    return n.cpus();
  }
  function getFreeMem() { return n.freemem(); }
  function getTotalMem() { return n.totalmem(); }
  function getUptime(...args) {
    const [err, uptime] = n.uptime();
    if (err !== 0) return collect(last(args), err, 'uv_uptime');
    return uptime;
  }
  function getLoadAvg(array) {
    check(array instanceof Float64Array, 'args[0]->IsFloat64Array()');
    check(array.length === 3, 'array->Length() == 3');
    const values = n.loadavg();
    array[0] = values[0]; array[1] = values[1]; array[2] = values[2];
  }
  function getInterfaceAddresses(...args) {
    const result = n.interfaces();
    if (result.length === 0) return undefined; // UV_ENOSYS
    if (result[0] !== 0) {
      check(args.length >= 1, 'args.Length() >= 1');
      // Node passes errno, not libuv's code, for this one.
      return collect(last(args), result[0], 'uv_interface_addresses');
    }
    return result[1];
  }
  function getHomeDirectory(...args) {
    // uv_os_homedir: $HOME when set (into a PATH_MAX buffer), else the
    // passwd entry's directory.
    const home = (env.getenv ?? n.getenv)('HOME');
    let err = 0;
    let dir;
    if (home !== undefined) {
      if (utf8Length(home) >= 4096) err = n.errCode('ENOBUFS');
      else dir = home;
    } else {
      const [code, user] = n.passwd();
      if (code !== 0) err = code;
      else if (utf8Length(user.homedir) >= 4096) err = n.errCode('ENOBUFS');
      else dir = user.homedir;
    }
    if (err !== 0) { check(args.length >= 1, 'args.Length() >= 1'); return collect(last(args), err, 'uv_os_homedir'); }
    return dir;
  }
  const utf8Length = (string) => {
    let length = 0;
    for (const char of string) {
      const code = char.codePointAt(0);
      length += code < 0x80 ? 1 : code < 0x800 ? 2 : code < 0x10000 ? 3 : 4;
    }
    return length;
  };
  // src/api/encoding.cc ParseEncoding: the names Node accepts, any ASCII case;
  // anything else (or a non-string) is the default, UTF-8.
  const ENCODINGS = {
    __proto__: null,
    'utf8': 'utf8', 'utf-8': 'utf8', 'ucs2': 'ucs2', 'ucs-2': 'ucs2', 'utf16le': 'ucs2', 'utf-16le': 'ucs2',
    'latin1': 'latin1', 'binary': 'latin1', 'buffer': 'buffer', 'base64': 'base64', 'base64url': 'base64url',
    'ascii': 'ascii', 'hex': 'hex',
  };
  const parseEncoding = (value) => {
    if (typeof value !== 'string') return 'utf8';
    return ENCODINGS[value.replace(/[A-Z]/g, (c) => c.toLowerCase())] ?? 'utf8';
  };
  function getUserInfo(options, ...rest) {
    const encoding = isObject(options) ? parseEncoding(options.encoding) : 'utf8';
    const [err, user] = n.passwd();
    if (err !== 0) {
      check(rest.length >= 1, 'args.Length() >= 2');
      return collect(rest[rest.length - 1], err, 'uv_os_get_passwd');
    }
    // StringBytes::Encode: UTF-8 is a string; every other encoding goes
    // through the same encoder Buffer#toString uses.
    const encode = (key) => {
      if (encoding === 'utf8') return user[key];
      const { Buffer } = loaders.require('buffer');
      const bytes = Buffer.from(user.raw[key]);
      return encoding === 'buffer' ? bytes : bytes.toString(encoding);
    };
    const info = Object.create(null);
    info.uid = user.uid;
    info.gid = user.gid;
    info.username = encode('username');
    info.homedir = encode('homedir');
    info.shell = encode('shell');
    return info;
  }
  const isInt32 = (value) => typeof value === 'number' && (value | 0) === value && !Object.is(value, -0);
  function getPriority(pid, ctx) {
    check(arguments.length === 2, 'args.Length() == 2');
    check(isInt32(pid), 'args[0]->IsInt32()');
    const [err, priority] = n.getpriority(pid);
    if (err !== 0) {
      check(isObject(ctx), 'args[1]->IsObject()');
      return collect(ctx, err, 'uv_os_getpriority');
    }
    return priority;
  }
  // uv_os_setpriority would change a process's scheduling priority, which a
  // script may not do. It fails as setpriority(2) fails without privilege,
  // after the checks libuv and the kernel make first (the range, then whether
  // the process exists): EACCES for this process ("set a lower nice value
  // without CAP_SYS_NICE", the error Node's own tests treat as insufficient
  // permission), EPERM for any other. Setting the priority a process already
  // has changes nothing and succeeds.
  function setPriority(pid, priority, ctx) {
    check(arguments.length === 3, 'args.Length() == 3');
    check(isInt32(pid), 'args[0]->IsInt32()');
    check(isInt32(priority), 'args[1]->IsInt32()');
    let err = 0;
    if (priority < -20 || priority > 19) {
      err = n.errCode('EINVAL');
    } else {
      const [code, current] = n.getpriority(pid);
      if (code !== 0) err = code;
      else if (current !== priority) err = n.errCode(pid === 0 || pid === env.natives.pid ? 'EACCES' : 'EPERM');
    }
    if (err !== 0) {
      check(isObject(ctx), 'args[2]->IsObject()');
      collect(ctx, err, 'uv_os_setpriority');
    }
    return err;
  }
  function getAvailableParallelism() { return n.parallelism(); }

  return {
    getHostname, getLoadAvg, getUptime, getTotalMem, getFreeMem, getCPUs, getInterfaceAddresses,
    getHomeDirectory, getUserInfo, setPriority, getPriority, getAvailableParallelism, getOSInformation,
    isBigEndian: n.isBigEndian,
  };
});
