//! Expected values are what node v26 printed for the same code (with
//! `--expose-internals` for the bindings).
use crate::realm::tests::eval;

/// `script` with `u` and `t`, the util and types bindings, and `json`, a
/// JSON.stringify that shows symbols and bigints, in scope.
fn bindings(script: &str) -> String {
    eval(&format!(
        "const u = __realm.internalBinding('util'); const t = __realm.internalBinding('types');
         const json = (v) => JSON.stringify(v, (k, x) => typeof x === 'symbol' ? x.toString() : typeof x === 'bigint' ? `${{x}}n` : x);
         {script}"
    ))
    .unwrap()
}

/// Stand-ins for bindings other branches implement, enough for
/// `require('util')` and `require('assert')` to load.
// TODO(RFC 0024): drop once internalBinding('buffer') lands.
const STUBS: &str = r#"
  const b = __realm.internalBinding('buffer');
  if (!b.createUnsafeArrayBuffer) Object.assign(b, {
    kMaxLength: 2 ** 53 - 1, kStringMaxLength: 2 ** 29 - 24,
    createUnsafeArrayBuffer: (n) => new ArrayBuffer(n),
    arrayBufferAlignedOffset: () => 0,
    setDetachKey() {}, setBufferPrototype() {},
    getZeroFillToggle: () => new Uint32Array(1),
    byteLengthUtf8: (s) => unescape(encodeURIComponent(s)).length,
    utf8WriteStatic(s, offset = 0, length = this.length - offset) {
      const bytes = unescape(encodeURIComponent(s)); const n = Math.min(bytes.length, length);
      for (let i = 0; i < n; i++) this[offset + i] = bytes.charCodeAt(i);
      return n;
    },
    utf8Slice(buf, start, end) { let s = ''; for (let i = start; i < end; i++) s += String.fromCharCode(buf[i]); return s; },
    hexSlice(buf, start, end) { let s = ''; for (let i = start; i < end; i++) s += buf[i].toString(16).padStart(2, '0'); return s; },
  });
  const dc = __realm.internalBinding('diagnostics_channel');
  if (!dc.linkNativeChannel) Object.assign(dc, { linkNativeChannel() {}, subscribers: [] });
  const pm = __realm.internalBinding('process_methods');
  if (!pm.hrtimeBuffer) pm.hrtimeBuffer = new Uint32Array(3);
  const proc = __realm.internalRequire('process');
  proc.stderr ??= { isTTY: false, hasColors: () => false };
  proc.stdout ??= { isTTY: false, hasColors: () => false };
"#;

/// `script` with Node's `util` and `assert` loadable.
fn node(script: &str) -> String {
    eval(&format!("{STUBS} {script}")).unwrap()
}

#[test]
fn types_ask_the_engine_not_the_prototype_chain() {
    let out = bindings(
        "const vals = [{}, new Map(), new Map().keys(), new Set().values(), new WeakMap(), new WeakSet(), Promise.resolve(),
           new Proxy(new Map(), {}), new Error(), new (class extends Error {})(), Object.create(Error.prototype), new Date(),
           Object.create(Date.prototype), /x/, Object.create(RegExp.prototype), new Number(1), Object(Symbol()), Object(1n),
           new ArrayBuffer(1), new SharedArrayBuffer(1), (function () { return arguments; })(), async () => {},
           (async () => {}).bind(null), function* () {}, async function* () {}, (function* () {})(), (async function* () {})(),
           { then() {} }, { [Symbol.toStringTag]: 'Map' }, 1];
         return Object.keys(t).sort().map((k) => k + '=' + vals.map((v) => (t[k](v) ? 1 : 0)).join('')).join(' ');",
    );
    assert_eq!(
        out,
        "isAnyArrayBuffer=000000000000000000110000000000 \
         isArgumentsObject=000000000000000000001000000000 \
         isArrayBuffer=000000000000000000100000000000 \
         isAsyncFunction=000000000000000000000100100000 \
         isBigIntObject=000000000000000001000000000000 \
         isBooleanObject=000000000000000000000000000000 \
         isBoxedPrimitive=000000000000000111000000000000 \
         isDate=000000000001000000000000000000 \
         isExternal=000000000000000000000000000000 \
         isGeneratorFunction=000000000000000000000001100000 \
         isGeneratorObject=000000000000000000000000011000 \
         isMap=010000000000000000000000000000 \
         isMapIterator=001000000000000000000000000000 \
         isModuleNamespaceObject=000000000000000000000000000000 \
         isNativeError=000000001100000000000000000000 \
         isNumberObject=000000000000000100000000000000 \
         isPromise=000000100000000000000000000000 \
         isProxy=000000010000000000000000000000 \
         isRegExp=000000000000010000000000000000 \
         isSet=000000000000000000000000000000 \
         isSetIterator=000100000000000000000000000000 \
         isSharedArrayBuffer=000000000000000000010000000000 \
         isStringObject=000000000000000000000000000000 \
         isSymbolObject=000000000000000010000000000000 \
         isWeakMap=000010000000000000000000000000 \
         isWeakSet=000001000000000000000000000000"
    );
}

#[test]
fn previews_read_collections_and_iterators_without_advancing_them() {
    let out = bindings(
        "const m = new Map([[1, 'a'], [2, 'b']]);
         const it = m.values(); it.next();
         const done = m.keys(); done.next(); done.next(); done.next();
         const s = new Set([1, 2]);
         const k1 = {}, k2 = [];
         const wm = new WeakMap([[k1, 1], [k2, 2]]);
         const mm = new Map([[1, 1], [2, 2], [3, 3]]); const live = mm.entries(); live.next(); mm.delete(2); mm.set(4, 4);
         const cleared = new Map([[1, 1], [2, 2]]); const after = cleared.entries(); after.next(); cleared.clear(); cleared.set(5, 5);
         return json([u.previewEntries(m), u.previewEntries(m, true), u.previewEntries(s, true), u.previewEntries(it, true),
           u.previewEntries(done, true), u.previewEntries(s.entries(), true), u.previewEntries(s.keys(), true),
           u.previewEntries(wm, true)[0].length, u.previewEntries(new WeakSet([k1]), true),
           u.previewEntries({}), u.previewEntries(1), u.previewEntries([1].values(), true),
           u.previewEntries(live, true), u.previewEntries(after, true), [...it]]);",
    );
    assert_eq!(
        out,
        r#"[[1,"a",2,"b"],[[1,"a",2,"b"],true],[[1,2],false],[["b"],false],[[],false],[[1,1,2,2],true],[[1,2],false],4,[[{}],false],null,null,null,[[3,3,4,4],true],[[5,5],true],["b"]]"#
    );
}

#[test]
fn weak_previews_hold_only_live_keys() {
    // A key nothing references is collected at once by reference counting.
    let out = bindings(
        "const held = {}; return json([u.previewEntries(new WeakMap([[{}, 1], [held, 2]]))]);",
    );
    assert_eq!(out, "[[{},2]]");
}

#[test]
fn own_non_index_properties_apply_every_filter_bit() {
    let out = bindings(
        "const o = {};
         Object.defineProperty(o, 'w', { value: 1, writable: false, enumerable: true, configurable: true });
         Object.defineProperty(o, 'g', { get() {}, enumerable: true, configurable: false });
         Object.defineProperty(o, 'h', { value: 1, writable: true, enumerable: false, configurable: true });
         o[Symbol('s')] = 1; o[1] = 2; o['4294967295'] = 3; o['4294967294'] = 4; o['01'] = 5; o['-1'] = 6; o.z = 7;
         o[__realm.internalBinding('util').privateSymbols.arrow_message_private_symbol] = 'hidden';
         const lines = [0, 1, 2, 4, 8, 16, 3, 7, 24].map((f) => f + ':' + json(u.getOwnNonIndexProperties(o, f)));
         const a = [1, 2]; a.x = 1;
         const ta = new Uint8Array(3); ta.x = 1;
         lines.push(json(u.getOwnNonIndexProperties(a, 0)), json(u.getOwnNonIndexProperties(ta, 2)),
           json(u.getOwnNonIndexProperties(new String('ab'), 0)), json(u.getOwnNonIndexProperties(class K { static s = 1; }, 0)));
         return lines.join(' ');",
    );
    assert_eq!(
        out,
        r#"0:["w","g","h","4294967295","01","-1","z","Symbol(s)"] 1:["g","h","4294967295","01","-1","z","Symbol(s)"] 2:["w","g","4294967295","01","-1","z","Symbol(s)"] 4:["w","h","4294967295","01","-1","z","Symbol(s)"] 8:["Symbol(s)"] 16:["w","g","h","4294967295","01","-1","z"] 3:["g","4294967295","01","-1","z","Symbol(s)"] 7:["4294967295","01","-1","z","Symbol(s)"] 24:[] ["length","x"] ["x"] ["length"] ["length","name","prototype","s"]"#
    );
}

#[test]
fn constructor_names_follow_v8() {
    let out = bindings(
        "class Foo {} class Bar extends Foo {}
         function A() {} function B() {} B.prototype = new A(); B.prototype.constructor = B;
         const named = function () {};
         return json([
           {}, [], new Foo(), new Bar(), Object.create(null), new Map(), new (class extends Map {})(), function () {}, () => {},
           new Proxy({}, {}), new Proxy(function () {}, {}), Object.create(new Proxy({}, {})), new Error(), new TypeError(),
           B.prototype, new B(), Object.create(Foo.prototype), { [Symbol.toStringTag]: 'T' }, Object.create({ constructor: Foo }),
           Object.create({ get constructor() { return Foo; } }), new Date(), /x/, new Number(1), Math, JSON, globalThis,
           Promise.resolve(), new Uint8Array(1), new DataView(new ArrayBuffer(1)), Object.setPrototypeOf([], null),
           Object.setPrototypeOf(new Map(), null), Object.setPrototypeOf(() => {}, null), new named(),
           (function () { return arguments; })(), Object.setPrototypeOf((function () { return arguments; })(), null),
           Object.setPrototypeOf(new Number(1), null), new (class { static name = 'Renamed'; })(),
         ].map((v) => u.getConstructorName(v)));",
    );
    assert_eq!(
        out,
        r#"["Object","Array","Foo","Bar","Object","Map","Map","Function","Function","Object","Function","Object","Error","TypeError","A","B","Foo","T","Foo","Object","Date","RegExp","Number","Math","JSON","global","Promise","Uint8Array","DataView","Array","Map","Function","named","Arguments","Arguments","Number","Renamed"]"#
    );
}

#[test]
fn proxy_and_promise_details_read_internal_slots() {
    let out = bindings(
        "const target = { t: 1 }, handler = { get() { throw new Error('trap ran'); } };
         const rp = Proxy.revocable(target, handler); rp.revoke();
         const p = new Proxy(target, handler);
         const rejected = Promise.reject(7); rejected.catch(() => {});
         const thenable = Promise.resolve(5); thenable.then = () => { throw new Error('then ran'); };
         return json([u.getProxyDetails(p).length, u.getProxyDetails(p)[0] === target, u.getProxyDetails(p, false) === target,
           u.getProxyDetails(rp.proxy), u.getProxyDetails(rp.proxy, false), u.getProxyDetails({}), u.getProxyDetails(1),
           u.getPromiseDetails(thenable), u.getPromiseDetails(new Promise(() => {})), u.getPromiseDetails({}),
           u.getPromiseDetails(Object.create(Promise.prototype)), u.getPromiseDetails(rejected)]);",
    );
    assert_eq!(
        out,
        r#"[2,true,true,[null,null],null,null,null,[1,5],[0],null,null,[2,7]]"#
    );
}

#[test]
fn parse_env_ports_node_dotenv() {
    let out = bindings(
        r#"return [
           'A=1\nB="x\\ny"\n# c\nexport C = 3 # x\nZ=1\n1=2\nD\n=bad\nE=\nF="unterminated\nG=\'single\' trailing\nH=`back`\nI= spaced value  \nA=again\nJ="a"b\nK  =  "q" # c\r\nL=#notcomment\nM="multi\nline"\nN=ü\nÜ=1\nⅠ=2\n😀=3\nexport=4\nexport  O=5',
           '', 'X', '  \n\t A=1', 'A="', 'KEY=\nOTHER=1', 'A=x\uD800y',
         ].map((s) => { const r = u.parseEnv(s); return (Object.getPrototypeOf(r) === null) + json(r); }).join(' ');"#,
    );
    assert_eq!(
        out,
        r#"true{"1":"2","A":"1","B":"x\ny","C":"3","E":"","F":"unterminated\nG='single' trailing\nH=`back`\nI= spaced value  \nA=again\nJ=","K":"q","L":"","M":"multi\nline","N":"ü","O":"5","Z":"1","export":"4","Ü":"1","Ⅰ":"2","😀":"3"} true{} true{} true{"A":"1"} true{"A":"\""} true{"KEY":"","OTHER":"1"} true{"A":"x�y"}"#
    );
}

#[test]
fn call_sites_and_caller_location_come_from_the_stack() {
    let out = bindings(
        "function inner() { return u.getCallSites(2); }
         function outer() { return inner(); }
         const sites = outer();
         function f() { return u.getCallerLocation(); }
         function g() {
           return   f(); }
         const loc = g();
         return json([sites.map((c) => [Object.getPrototypeOf(c), c.functionName, typeof c.scriptId, c.scriptName,
           c.lineNumber, c.columnNumber === c.column, Object.keys(c)]), loc.slice(1)]);",
    );
    assert_eq!(
        out,
        r#"[[[null,"outer","string","eval_script",4,true,["functionName","scriptId","scriptName","lineNumber","columnNumber","column"]],[null,"","string","eval_script",5,true,["functionName","scriptId","scriptName","lineNumber","columnNumber","column"]]],[21,"eval_script"]]"#
    );
}

#[test]
fn shared_array_buffers_and_checks() {
    let out = bindings(
        "const r = [];
         const SAB = SharedArrayBuffer; delete globalThis.SharedArrayBuffer;
         for (const n of [3, '2', NaN, 2.7, undefined]) r.push(u.constructSharedArrayBuffer(n).byteLength);
         r.push(Object.prototype.toString.call(u.constructSharedArrayBuffer(0)));
         for (const n of [-1, Infinity, 2 ** 64]) { try { u.constructSharedArrayBuffer(n); } catch (e) { r.push(e.name + ': ' + e.message); } }
         globalThis.SharedArrayBuffer = SAB;
         try { u.getOwnNonIndexProperties(1, 0); } catch (e) { r.push(e.message); }
         r.push(u.getSharedArrayBufferGrowable.call(new SAB(1)), Object.prototype.toString.call(u.shouldAbortOnUncaughtToggle));
         const start = Date.now(); u.sleep(20); r.push(Date.now() - start >= 20);
         return json(r);",
    );
    assert_eq!(
        out,
        r#"[3,2,0,2,0,"[object SharedArrayBuffer]","RangeError: Invalid array buffer length","RangeError: Invalid array buffer length","RangeError: Invalid array buffer length","CHECK failed: args[0]->IsObject()",false,"[object Uint32Array]",true]"#
    );
}

#[test]
fn lazy_properties_become_data_properties() {
    let out = bindings(
        "const o = {}; u.defineLazyProperties(o, 'internal/util', ['kEmptyObject'], false);
         const v = o.kEmptyObject; const d = Object.getOwnPropertyDescriptor(o, 'kEmptyObject');
         return json([typeof v, d.writable, d.enumerable, d.configurable, typeof d.get, v === __realm.internalRequire('internal/util').kEmptyObject]);",
    );
    assert_eq!(out, r#"["object",true,false,true,"undefined",true]"#);
}

#[test]
fn inspect_and_deep_equality_match_node() {
    let out = node(
        "const util = require('util');
         const i = (v, o) => util.inspect(v, o);
         const m = new Map([[1, 'a'], [2, { b: 2 }], [3, 'c']]); const it = m.entries(); it.next();
         const key = { k: 1 };
         const rp = Proxy.revocable({}, {}); rp.revoke();
         class Foo {}
         return [
           i(it), i(new Set(['x']).entries()), i(new WeakMap([[key, 'held']]), { showHidden: true }),
           i([Promise.resolve({ v: 1 }), new Promise(() => {})]), i(new Proxy({ t: 1 }, { get: () => 5 })),
           i(rp.proxy), i(new Foo()), i(Object.create(null)), i(Object.setPrototypeOf(new Map([[1, 2]]), null)),
           i(Object.assign([1, , 3], { x: 1 }), { showHidden: true }),
           util.isDeepStrictEqual({ a: [1, new Map([[1, { b: 2 }]])] }, { a: [1, new Map([[1, { b: 2 }]])] }),
           util.isDeepStrictEqual(new Number(1), new Number(2)), util.isDeepStrictEqual([1, , 3], [1, undefined, 3]),
         ].join('\\n');",
    );
    assert_eq!(
        out,
        "[Map Entries] { [ 2, { b: 2 } ], [ 3, 'c' ] }\n\
         [Set Entries] { [ 'x', 'x' ] }\n\
         WeakMap { { k: 1 } => 'held' }\n\
         [ Promise { { v: 1 } }, Promise { <pending> } ]\n\
         Proxy({ t: 1 })\n\
         <Revoked Proxy>\n\
         Foo {}\n\
         [Object: null prototype] {}\n\
         [Map(1): null prototype] { 1 => 2 }\n\
         [ 1, <1 empty item>, 3, [length]: 3, x: 1 ]\n\
         true\n\
         false\n\
         false"
    );
}
