// The libuv error table (src/uv.cc) and the stream and socket handle
// bindings `net`, `child_process` and `dns` read when they load
// (src/tcp_wrap.cc, src/pipe_wrap.cc, src/stream_wrap.cc,
// src/cares_wrap.cc). A script has no sockets or pipes of its own: creating
// a handle or resolving a name refuses with ERR_ACCESS_DENIED. What only
// computes (canonicalizing an IP address) is real.
define('uv', (env) => {
  const table = env.natives.uvErrors;
  const binding = {
    errname(err) {
      if (!(typeof err === 'number' && err < 0)) throw new Error('Assertion failed: (err) < (0)');
      return env.natives.os.errName(err);
    },
    getErrorMap() {
      const map = new Map();
      for (const [name, code, message] of table) map.set(code, [name, message]);
      return map;
    },
    getErrorMessage(err) { return env.natives.os.errMessage(err); },
  };
  for (const [name, code] of table) binding[`UV_${name}`] = code;
  return binding;
});

{
  const refuse = (permission, what) => function () {
    throw env.accessDenied(permission, what);
  };
  // A handle class whose instances cannot be made here.
  const handleClass = (name, permission) => {
    const Handle = { [name]: function () { throw env.accessDenied(permission, name); } }[name];
    return Handle;
  };
  define('tcp_wrap', () => ({
    TCP: handleClass('TCP', 'Net'),
    TCPConnectWrap: function TCPConnectWrap() {},
    constants: { SOCKET: 0, SERVER: 1, UV_TCP_IPV6ONLY: 1, UV_TCP_REUSEPORT: 2 },
  }));
  // pipe_wrap and stream_wrap: bindings/child_process.js.
  define('cares_wrap', (env) => {
    const reqWrap = (name) => ({ [name]: function () {} })[name];
    return {
      getaddrinfo: refuse('Net', 'getaddrinfo'),
      getnameinfo: refuse('Net', 'getnameinfo'),
      canonicalizeIP(ip) { return env.natives.ip.canonicalize(`${ip}`); },
      convertIpv6StringToBuffer(ip) {
        const bytes = env.natives.ip.ipv6Bytes(`${ip}`);
        if (bytes == null) return null;
        const buffer = new Uint8Array(bytes);
        if (env.bufferPrototype) Object.setPrototypeOf(buffer, env.bufferPrototype);
        return buffer;
      },
      strerror(code) { return env.natives.os.errMessage(code); },
      AF_INET: 2, AF_INET6: 10, AF_UNSPEC: 0, AI_ADDRCONFIG: 32, AI_ALL: 16, AI_V4MAPPED: 8,
      DNS_ORDER_VERBATIM: 0, DNS_ORDER_IPV4_FIRST: 1, DNS_ORDER_IPV6_FIRST: 2,
      GetAddrInfoReqWrap: reqWrap('GetAddrInfoReqWrap'),
      GetNameInfoReqWrap: reqWrap('GetNameInfoReqWrap'),
      QueryReqWrap: reqWrap('QueryReqWrap'),
      ChannelWrap,
    };
  });
  // A resolver channel: servers are kept, queries refuse.
  function ChannelWrap() { this.servers = []; }
  for (const name of ['getHostByAddr', 'queryA', 'queryAny', 'queryAaaa', 'queryCaa', 'queryCname', 'queryMx',
    'queryNaptr', 'queryNs', 'queryPtr', 'querySrv', 'querySoa', 'queryTlsa', 'queryTxt']) {
    ChannelWrap.prototype[name] = refuse('Net', name);
  }
  ChannelWrap.prototype.getServers = function getServers() { return this.servers; };
  ChannelWrap.prototype.setServers = function setServers(servers) { this.servers = servers; return 0; };
  ChannelWrap.prototype.setLocalAddress = function setLocalAddress() {};
  ChannelWrap.prototype.cancel = function cancel() {};
  // src/node_http_parser.cc: llhttp parses only what sockets read.
  define('http_parser', () => {
    const HTTPParser = handleClass('HTTPParser', 'Net');
    Object.assign(HTTPParser, {
      REQUEST: 1, RESPONSE: 2, kOnMessageBegin: 0, kOnHeaders: 1, kOnHeadersComplete: 2, kOnBody: 3,
      kOnMessageComplete: 4, kOnExecute: 5, kOnTimeout: 6, kLenientNone: 0, kLenientHeaders: 1,
      kLenientChunkedLength: 2, kLenientKeepAlive: 4, kLenientTransferEncoding: 8, kLenientVersion: 16,
      kLenientDataAfterClose: 32, kLenientOptionalLFAfterCR: 64, kLenientOptionalCRLFAfterChunk: 128,
      kLenientOptionalCRBeforeLF: 256, kLenientSpacesAfterChunkSize: 512, kLenientHeaderValueRelaxed: 1024,
      kLenientAll: 1023,
    });
    const methods = ['DELETE', 'GET', 'HEAD', 'POST', 'PUT', 'CONNECT', 'OPTIONS', 'TRACE', 'COPY', 'LOCK', 'MKCOL',
      'MOVE', 'PROPFIND', 'PROPPATCH', 'SEARCH', 'UNLOCK', 'BIND', 'REBIND', 'UNBIND', 'ACL', 'REPORT', 'MKACTIVITY',
      'CHECKOUT', 'MERGE', 'M-SEARCH', 'NOTIFY', 'SUBSCRIBE', 'UNSUBSCRIBE', 'PATCH', 'PURGE', 'MKCALENDAR', 'LINK',
      'UNLINK', 'SOURCE', 'QUERY'];
    const allMethods = [...methods.slice(0, -1), 'PRI', 'DESCRIBE', 'ANNOUNCE', 'SETUP', 'PLAY', 'PAUSE', 'TEARDOWN',
      'GET_PARAMETER', 'SET_PARAMETER', 'REDIRECT', 'RECORD', 'FLUSH', 'QUERY'];
    return { HTTPParser, ConnectionsList: handleClass('ConnectionsList', 'Net'), methods, allMethods };
  });
  define('udp_wrap', () => ({
    UDP: handleClass('UDP', 'Net'),
    SendWrap: function SendWrap() {},
    constants: { UV_UDP_IPV6ONLY: 1, UV_UDP_REUSEADDR: 4, UV_UDP_REUSEPORT: 64 },
  }));
}

// src/async_context_frame.cc: V8's continuation-preserved embedder data,
// which QuickJS does not carry across awaits; a plain slot.
define('async_context_frame', () => {
  let data;
  return {
    getContinuationPreservedEmbedderData() { return data; },
    setContinuationPreservedEmbedderData(value) { data = value; },
  };
});
