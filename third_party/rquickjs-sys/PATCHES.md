# rquickjs-sys 0.14.0, patched

The published `rquickjs-sys` 0.14.0 crate (QuickJS-ng 0.16.2, rquickjs
d7ef5eeae702fea24c03643064de454f1c1dd4b0), used through `[patch.crates-io]` in
the workspace `Cargo.toml`. Only what the build reads is kept: `build.rs`,
`quickjs.bind.h`, `src/` and the C sources and headers `build.rs` lists.
[`bruh.patch`](bruh.patch) is the complete diff against those files as
published on crates.io; `git apply bruh.patch` inside an unpacked
`rquickjs-sys-0.14.0` reproduces this directory's sources. Every engine change
is in `quickjs/quickjs.c` and marked `/* bruh: ... */`; `build.rs` gains one
`rerun-if-changed` line, and `src/lib.rs` declares the one added function.

Why: Node's own JavaScript library (RFC 0024) and the scripts written for
Node compare against what V8 reports — error messages, stack frames. Where
QuickJS-ng records less than V8 or words it differently, and JavaScript
outside the engine cannot recover it, the engine is changed here, minimally.

To update: copy the new release's files over these, reapply the marked
changes, and regenerate `bruh.patch` against the new release. Keep both license files when updating.

## Licenses

`LICENSE` covers the rquickjs Rust bindings and build wrapper. Its text is
preserved from the `rquickjs` 0.14.0 crate's root `LICENSE`, at the same upstream
commit `d7ef5eeae702fea24c03643064de454f1c1dd4b0` recorded in both crates'
`.cargo_vcs_info.json`. The published `rquickjs-sys` crate omits that root file;
its `license = "MIT"` metadata is not a substitute for the copyright and
permission notice. `quickjs/LICENSE` separately covers the QuickJS-ng engine.
Both notices also appear in the repository's `THIRD_PARTY_NOTICES.md` for binary
distributions.

## Changes

1. **Receivers.** `JSStackFrame.this_val` (borrowed: the caller's `this`, or a
   coroutine's own) is set wherever a frame is pushed, and each call site
   keeps it (`JSCallSiteData.this_val`, `CallSite.getThis()`). V8 names a
   method frame `Type.method [as key]` from the receiver; without it every
   frame printed as a plain function. `CallSite.isStrict()` says whether V8
   would hide that receiver.
2. **Frame count.** With a `prepareStackTrace` hook installed, the backtrace
   holds as many frames as `Error.stackTraceLimit` asks for when that is an
   own data property of `Error` holding a number (V8's rule), plus 16 for
   the frames the hook drops; it was a fixed array of 64. The array is
   allocated only when more than 64 are needed.
3. **Async frames** (`build_async_backtrace`, V8's
   `Isolate::CaptureAsyncStackTrace`): after the synchronous frames, from the
   outermost async function on the stack, its promise is followed while it
   has exactly one reaction: an `await` in another async function adds that
   function's frame at its await (`CallSite.isAsync()`), a
   `Promise.all`/`allSettled`/`any` element adds `Promise.all` with its index
   (`CallSite.getPromiseIndex()`), other native reactions are followed to the
   promise they settle. When a `.then()` reaction job is running without an
   enclosing async frame on the C stack (such as `fs.promises`'s
   `handleErrorFromBinding`), the reaction job's target promise is the root of
   the async walk.
4. `build.rs` reruns when `quickjs/` changes (the registry copy never does).
5. **V8 error messages and limits.** Common `TypeError`, `ReferenceError`,
   `RangeError`, `SyntaxError` and `URIError` messages match V8's wording
   (property access on `null`/`undefined`, non-callable/non-constructor calls
   and non-iterable values with bytecode operand reconstruction, destructuring
   `null`/`undefined`, class constructor without `new`, TDZ and `super()`
   before `this`, `const` assignment, Symbol/BigInt conversions,
   array/string/buffer/typed-array range errors, frozen/non-configurable/
   getter-only/delete errors, incompatible method receiver, private brand check,
   revoked/invariant proxy errors, detached `ArrayBuffer`, `URI malformed`), and
   `JS_STRING_LEN_MAX` matches V8's 64-bit `String::kMaxLength` (`0x1fffffe8`).
6. **Non-index own property enumeration (`JS_GPN_NON_INDEX_MASK`).** Skips
   fast-array and typed-array element indices in `JS_GetOwnPropertyNamesInternal`
   so `util.getOwnNonIndexProperties` runs in O(shape) rather than O(byteLength).
7. **Enclosing call-site column after inner functions and `<input>` source.**
   Advances `s->mark` when an inner function finishes so tokens in the
   enclosing function do not inherit a column inside the inner function body,
   and retains the input buffer on `<input>` (`eval`) functions so
   `getErrorSourcePositions` can extract assertion source expressions.
8. **`for await` `AsyncIteratorClose` on `throw`.** Awaits `iterator.return()`
   when the body of a `for await` loop throws before rethrowing the exception.
9. **Synchronous ancestors of top-level `await` modules.** Clears
   `async_evaluation` when `js_async_module_execution_fulfilled` successfully
   executes a synchronous ancestor, before marking it evaluated. Otherwise a
   later dynamic import of that cached module creates a promise that never
   settles: `js_evaluate_module` still thinks its evaluation is asynchronous.
10. **Embedded null bytes in imported module specifiers.** Static imports and
    re-exports retain their atom's byte length; dynamic imports retain their
    string's byte length. Both reject embedded null bytes before calling the
    zero-terminated module resolver/loader API, rather than silently importing
    the truncated path. Other string conversions and import metadata are
    unchanged.
11. **Borrowed string units (`JS_bruh_StringView`).** Returns a string's
    Latin-1 or UTF-16 storage in place, with the reference that keeps it alive
    (V8's `String::ValueView`). `JS_ToCStringLen2` allocates three bytes per
    unit of a two-byte string on the guest heap, so `Buffer.byteLength` of a
    string near the heap limit ran out of memory where Node's does not.
