//! The natives behind `internalBinding('util')` and `internalBinding('types')`
//! (src/node_util.cc, src/node_types.cc): what V8's API tells Node about a
//! value and JavaScript cannot ask without side effects. Each is a read of
//! QuickJS-ng's own record of the value — its class, a promise's state, a
//! proxy's target, a collection's records — never a call into the value.
//!
//! `previewEntries` reads QuickJS-ng's private `JSMapState`, `JSMapRecord`
//! and `JSMapIteratorData` (quickjs.c), which its C API does not expose. The
//! mirrors below match the QuickJS-ng that `rquickjs-sys` 0.14 vendors
//! (0.16.x); the tests catch a layout that moved.
use rquickjs::{Array, Ctx, Function, Object, Result, Value, qjs};
use std::ffi::c_int;

/// QuickJS-ng's built-in class ids, in the order of its `JS_CLASS_*` enum
/// (quickjs.c). `JS_GetClassID` of an object is one of these, or a class
/// an embedder registered.
const CLASSES: &[&str] = &[
    "OBJECT",
    "ARRAY",
    "ERROR",
    "NUMBER",
    "STRING",
    "BOOLEAN",
    "SYMBOL",
    "ARGUMENTS",
    "MAPPED_ARGUMENTS",
    "DATE",
    "MODULE_NS",
    "C_FUNCTION",
    "BYTECODE_FUNCTION",
    "BOUND_FUNCTION",
    "C_FUNCTION_DATA",
    "C_CLOSURE",
    "GENERATOR_FUNCTION",
    "FOR_IN_ITERATOR",
    "REGEXP",
    "ARRAY_BUFFER",
    "SHARED_ARRAY_BUFFER",
    "UINT8C_ARRAY",
    "INT8_ARRAY",
    "UINT8_ARRAY",
    "INT16_ARRAY",
    "UINT16_ARRAY",
    "INT32_ARRAY",
    "UINT32_ARRAY",
    "BIG_INT64_ARRAY",
    "BIG_UINT64_ARRAY",
    "FLOAT16_ARRAY",
    "FLOAT32_ARRAY",
    "FLOAT64_ARRAY",
    "DATAVIEW",
    "BIG_INT",
    "MAP",
    "SET",
    "WEAKMAP",
    "WEAKSET",
    "ITERATOR",
    "ITERATOR_CONCAT",
    "ITERATOR_HELPER",
    "ITERATOR_WRAP",
    "MAP_ITERATOR",
    "SET_ITERATOR",
    "ARRAY_ITERATOR",
    "STRING_ITERATOR",
    "REGEXP_STRING_ITERATOR",
    "GENERATOR",
    "DISPOSABLE_STACK",
    "PROXY",
    "PROMISE",
    "PROMISE_RESOLVE_FUNCTION",
    "PROMISE_REJECT_FUNCTION",
    "ASYNC_FUNCTION",
    "ASYNC_FUNCTION_RESOLVE",
    "ASYNC_FUNCTION_REJECT",
    "ASYNC_FROM_SYNC_ITERATOR",
    "ASYNC_GENERATOR_FUNCTION",
    "ASYNC_GENERATOR",
    "ASYNC_DISPOSABLE_STACK",
    "WEAK_REF",
    "FINALIZATION_REGISTRY",
    "DOM_EXCEPTION",
    "CALL_SITE",
    "RAWJSON",
];

/// The id of `JS_CLASS_<name>`.
pub(crate) fn class(name: &str) -> u32 {
    CLASSES
        .iter()
        .position(|c| *c == name)
        .expect("a QuickJS class") as u32
        + 1
}

/// `struct list_head` (list.h).
#[repr(C)]
struct ListHead {
    prev: *mut ListHead,
    next: *mut ListHead,
}

/// `JSMapRecord`: one entry, linked into its map's `records` in insertion
/// order. A deleted entry stays linked as `empty` while an iterator holds it.
#[repr(C)]
struct MapRecord {
    ref_count: c_int,
    empty: bool,
    map: *mut MapState,
    link: ListHead,
    hash_link: ListHead,
    key: qjs::JSValue,
    value: qjs::JSValue,
}

/// The leading fields of `JSMapState`, the opaque of Map, Set, WeakMap and
/// WeakSet objects.
#[repr(C)]
struct MapState {
    is_weak: bool,
    records: ListHead,
}

/// `JSMapIteratorData`: `obj` is the collection, undefined once the
/// iterator is done; `cur_record` the entry last returned, null before the
/// first.
#[repr(C)]
struct MapIteratorData {
    obj: qjs::JSValue,
    kind: c_int,
    cur_record: *mut MapRecord,
}

const KIND_KEY: c_int = 0;
const KIND_VALUE: c_int = 1;

/// The live records of `state` from `from` on, keys and values duplicated
/// before anything allocates: an allocation can run the collector, which
/// removes a WeakMap's records whose keys died.
///
/// # Safety
/// `state` is the live map state of a Map, Set, WeakMap or WeakSet and
/// `from` one of its record links or its list head.
unsafe fn records(
    ctx: *mut qjs::JSContext,
    state: *mut MapState,
    mut from: *mut ListHead,
) -> Vec<(qjs::JSValue, qjs::JSValue)> {
    let mut out = Vec::new();
    unsafe {
        let head = std::ptr::addr_of_mut!((*state).records);
        while from != head {
            let record = from
                .cast::<u8>()
                .sub(std::mem::offset_of!(MapRecord, link))
                .cast::<MapRecord>();
            if !(*record).empty {
                out.push((
                    qjs::JS_DupValue(ctx, (*record).key),
                    qjs::JS_DupValue(ctx, (*record).value),
                ));
            }
            from = (*record).link.next;
        }
    }
    out
}

/// V8's `Object::PreviewEntries`: the entries of a Map or Set, the live
/// entries of a WeakMap or WeakSet, or the entries a Map or Set iterator has
/// yet to return, without advancing it; with whether they are key-value
/// pairs, flattened. None for any other value.
fn preview<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<(Array<'js>, bool)>> {
    let raw = value.as_raw();
    let id = unsafe { qjs::JS_GetClassID(raw) };
    let c = ctx.as_raw().as_ptr();
    let (entries, key_value, pairs) = unsafe {
        if id == class("MAP")
            || id == class("SET")
            || id == class("WEAKMAP")
            || id == class("WEAKSET")
        {
            let state = qjs::JS_GetOpaque(raw, id).cast::<MapState>();
            let map = id == class("MAP") || id == class("WEAKMAP");
            (records(c, state, (*state).records.next), map, map)
        } else if id == class("MAP_ITERATOR") || id == class("SET_ITERATOR") {
            let it = qjs::JS_GetOpaque(raw, id).cast::<MapIteratorData>();
            let set = id == class("SET_ITERATOR");
            let collection = if it.is_null() {
                qjs::JS_UNDEFINED
            } else {
                (*it).obj
            };
            if !qjs::JS_IsObject(collection) {
                (
                    Vec::new(),
                    (*it).kind != KIND_KEY && (*it).kind != KIND_VALUE,
                    false,
                )
            } else {
                let state_id = if set { class("SET") } else { class("MAP") };
                let state = qjs::JS_GetOpaque(collection, state_id).cast::<MapState>();
                let from = if (*it).cur_record.is_null() {
                    (*state).records.next
                } else {
                    (*(*it).cur_record).link.next
                };
                let kind = (*it).kind;
                let mut entries = records(c, state, from);
                if kind == KIND_KEY || kind == KIND_VALUE {
                    // V8's MapAsArray/SetAsArray with kKeys or kValues: one
                    // element per entry; a Set's value is its key.
                    for entry in &mut entries {
                        if kind == KIND_VALUE && !set {
                            std::mem::swap(&mut entry.0, &mut entry.1);
                        }
                    }
                    (entries, false, false)
                } else {
                    // kEntries: a Set iterator yields [key, key].
                    if set {
                        for entry in &mut entries {
                            qjs::JS_FreeValue(c, entry.1);
                            entry.1 = qjs::JS_DupValue(c, entry.0);
                        }
                    }
                    (entries, true, true)
                }
            }
        } else {
            return Ok(None);
        }
    };
    // Own every duplicated value before anything can fail.
    let entries: Vec<(Value<'js>, Value<'js>)> = entries
        .into_iter()
        .map(|(k, v)| unsafe {
            (
                Value::from_raw(ctx.clone(), k),
                Value::from_raw(ctx.clone(), v),
            )
        })
        .collect();
    let array = Array::new(ctx.clone())?;
    let mut index = 0;
    for (key, value) in entries {
        array.set(index, key)?;
        index += 1;
        if pairs {
            array.set(index, value)?;
            index += 1;
        }
    }
    Ok(Some((array, key_value)))
}

/// `natives.util`: what `bindings/util.js` and `bindings/types.js` build on.
pub(crate) fn natives<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let util = Object::new(ctx.clone())?;
    let classes = Object::new(ctx.clone())?;
    for (index, name) in CLASSES.iter().enumerate() {
        classes.set(*name, index as u32 + 1)?;
    }
    util.set("classes", classes)?;
    // Node constructs SharedArrayBuffers even where the global is removed.
    util.set(
        "SharedArrayBuffer",
        ctx.globals().get::<_, Value>("SharedArrayBuffer")?,
    )?;
    // `JS_GetClassID`: 0 for a primitive.
    util.set(
        "classId",
        Function::new(ctx.clone(), |value: Value<'js>| unsafe {
            qjs::JS_GetClassID(value.as_raw())
        })?,
    )?;
    // V8's Promise::State and Promise::Result.
    util.set(
        "promiseDetails",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, value: Value<'js>| -> Result<Value<'js>> {
                let c = ctx.as_raw().as_ptr();
                let state = unsafe { qjs::JS_PromiseState(c, value.as_raw()) };
                if state == qjs::JSPromiseStateEnum_JS_PROMISE_NOT_A_PROMISE {
                    return Ok(Value::new_undefined(ctx));
                }
                let details = Array::new(ctx.clone())?;
                details.set(0, state)?;
                if state != qjs::JSPromiseStateEnum_JS_PROMISE_PENDING {
                    let result = unsafe {
                        Value::from_raw(ctx.clone(), qjs::JS_PromiseResult(c, value.as_raw()))
                    };
                    details.set(1, result)?;
                }
                Ok(details.into_value())
            },
        )?,
    )?;
    // V8's Proxy::GetTarget and GetHandler: null for a revoked proxy.
    util.set(
        "proxyDetails",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, value: Value<'js>| -> Result<Value<'js>> {
                let raw = value.as_raw();
                if !unsafe { qjs::JS_IsProxy(raw) } {
                    return Ok(Value::new_undefined(ctx));
                }
                let c = ctx.as_raw().as_ptr();
                let field = |raw: qjs::JSValue| -> Value<'js> {
                    if unsafe { qjs::JS_IsException(raw) } {
                        // Revoked: QuickJS throws where V8 answers null.
                        drop(ctx.catch());
                        Value::new_null(ctx.clone())
                    } else {
                        unsafe { Value::from_raw(ctx.clone(), raw) }
                    }
                };
                let target = field(unsafe { qjs::JS_GetProxyTarget(c, raw) });
                let handler = field(unsafe { qjs::JS_GetProxyHandler(c, raw) });
                let details = Array::new(ctx.clone())?;
                details.set(0, target)?;
                details.set(1, handler)?;
                Ok(details.into_value())
            },
        )?,
    )?;
    util.set(
        "previewEntries",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, value: Value<'js>| -> Result<Value<'js>> {
                Ok(match preview(&ctx, &value)? {
                    None => Value::new_undefined(ctx),
                    Some((entries, key_value)) => {
                        let result = Array::new(ctx.clone())?;
                        result.set(0, entries)?;
                        result.set(1, key_value)?;
                        result.into_value()
                    }
                })
            },
        )?,
    )?;
    // V8's Promise::MarkAsHandled. QuickJS tells the host rejection tracker
    // when this handles an already rejected promise, as V8 reports
    // kPromiseHandlerAddedAfterReject.
    util.set(
        "markPromiseAsHandled",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, value: Value<'js>| unsafe {
            qjs::JS_PromiseMarkAsHandled(ctx.as_raw().as_ptr(), value.as_raw());
        })?,
    )?;
    // Non-index own property keys of a non-proxy object, without allocating
    // its array/TypedArray index keys (`1 << 6`: JS_GPN_NON_INDEX_MASK).
    util.set(
        "ownNonIndexKeys",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, value: Value<'js>| -> Result<Value<'js>> {
                let raw = value.as_raw();
                if unsafe { !value.is_object() || qjs::JS_IsProxy(raw) } {
                    return Ok(Value::new_undefined(ctx));
                }
                let c = ctx.as_raw().as_ptr();
                let mut tab: *mut qjs::JSPropertyEnum = std::ptr::null_mut();
                let mut len: u32 = 0;
                let flags = (qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_SYMBOL_MASK | (1 << 6)) as i32;
                let rc = unsafe { qjs::JS_GetOwnPropertyNames(c, &mut tab, &mut len, raw, flags) };
                if rc < 0 {
                    return Err(rquickjs::Error::Exception);
                }
                let out = Array::new(ctx.clone())?;
                for i in 0..len as usize {
                    let atom = unsafe { (*tab.add(i)).atom };
                    let key = unsafe { qjs::JS_AtomToValue(c, atom) };
                    unsafe { qjs::JS_FreeAtom(c, atom) };
                    out.set(i, unsafe { Value::from_raw(ctx.clone(), key) })?;
                }
                unsafe { qjs::js_free(c, tab.cast()) };
                Ok(out.into_value())
            },
        )?,
    )?;
    // Secondary QuickJS contexts in the same runtime for `node:vm`: each has
    // its own built-in constructors/prototypes, shares the runtime's heap and
    // interrupt limits, and has none of the main realm's host bindings.
    // After `JS_GetGlobalObject(sub)` we drop the external `JSContext*` refcount
    // (`JS_FreeContext(sub)`); `sub`'s own intrinsics hold GC-tracked realm
    // references to `sub`, so keeping `sub_global` on the contextified sandbox
    // keeps `sub` alive until GC collects the sandbox.
    util.set(
        "createContext",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Object<'js>> {
            let c = ctx.as_raw().as_ptr();
            let rt = unsafe { qjs::JS_GetRuntime(c) };
            let sub = unsafe { qjs::JS_NewContext(rt) };
            if sub.is_null() {
                return Err(rquickjs::Error::Allocation);
            }
            let sub_global = unsafe { qjs::JS_GetGlobalObject(sub) };
            unsafe { qjs::JS_FreeContext(sub) };
            let out = Object::new(ctx.clone())?;
            out.set("global", unsafe {
                Value::from_raw(ctx.clone(), sub_global)
            })?;
            out.set("ptr", (sub as usize).to_string())?;
            Ok(out)
        })?,
    )?;
    util.set(
        "evalInContext",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  sub_info: Value<'js>,
                  code: String,
                  filename: String,
                  compile_only: bool,
                  sandbox: Value<'js>|
                  -> Result<Value<'js>> {
                let c = ctx.as_raw().as_ptr();
                let code_c = std::ffi::CString::new(code)
                    .map_err(|_| rquickjs::Error::new_from_js("code", "CString"))?;
                let file_c = std::ffi::CString::new(filename)
                    .map_err(|_| rquickjs::Error::new_from_js("filename", "CString"))?;
                if compile_only {
                    let flags = (qjs::JS_EVAL_TYPE_GLOBAL | qjs::JS_EVAL_FLAG_COMPILE_ONLY) as i32;
                    let val = unsafe {
                        qjs::JS_Eval(
                            c,
                            code_c.as_ptr(),
                            code_c.as_bytes().len() as _,
                            file_c.as_ptr(),
                            flags,
                        )
                    };
                    if unsafe { qjs::JS_IsException(val) } {
                        return Err(rquickjs::Error::Exception);
                    }
                    unsafe { qjs::JS_FreeValue(c, val) };
                    return Ok(Value::new_undefined(ctx));
                }
                let target = sub_info
                    .as_object()
                    .and_then(|o| o.get::<_, String>("ptr").ok())
                    .and_then(|s| s.parse::<usize>().ok())
                    .map(|p| p as *mut qjs::JSContext)
                    .unwrap_or(c);
                unsafe {
                    if target != c && sandbox.is_object() {
                        let sub_global = qjs::JS_GetGlobalObject(target);
                        copy_own_props(c, sandbox.as_raw(), sub_global);
                        let baseline = own_atom_set(target, sub_global);
                        let val = qjs::JS_Eval(
                            target,
                            code_c.as_ptr(),
                            code_c.as_bytes().len() as _,
                            file_c.as_ptr(),
                            qjs::JS_EVAL_TYPE_GLOBAL as i32,
                        );
                        sync_back_props(target, sub_global, sandbox.as_raw(), &baseline);
                        qjs::JS_FreeValue(target, sub_global);
                        if qjs::JS_IsException(val) {
                            let ex = qjs::JS_GetException(target);
                            qjs::JS_Throw(c, ex);
                            return Err(rquickjs::Error::Exception);
                        }
                        return Ok(Value::from_raw(ctx, val));
                    }
                    let val = qjs::JS_Eval(
                        c,
                        code_c.as_ptr(),
                        code_c.as_bytes().len() as _,
                        file_c.as_ptr(),
                        qjs::JS_EVAL_TYPE_GLOBAL as i32,
                    );
                    if qjs::JS_IsException(val) {
                        return Err(rquickjs::Error::Exception);
                    }
                    Ok(Value::from_raw(ctx, val))
                }
            },
        )?,
    )?;
    // uv_sleep: block the thread, as Node's `sleep` does.
    util.set(
        "sleep",
        Function::new(ctx.clone(), |ms: u32| {
            std::thread::sleep(std::time::Duration::from_millis(ms.into()));
        })?,
    )?;
    Ok(util)
}

unsafe fn copy_own_props(ctx: *mut qjs::JSContext, from: qjs::JSValue, to: qjs::JSValue) {
    let mut tab: *mut qjs::JSPropertyEnum = std::ptr::null_mut();
    let mut len: u32 = 0;
    let flags = (qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_SYMBOL_MASK) as i32;
    if unsafe { qjs::JS_GetOwnPropertyNames(ctx, &mut tab, &mut len, from, flags) } < 0 {
        unsafe { qjs::JS_FreeValue(ctx, qjs::JS_GetException(ctx)) };
        return;
    }
    for i in 0..len as usize {
        let atom = unsafe { (*tab.add(i)).atom };
        let val = unsafe { qjs::JS_GetProperty(ctx, from, atom) };
        if unsafe { !qjs::JS_IsException(val) } {
            let _ = unsafe { qjs::JS_SetProperty(ctx, to, atom, val) };
        } else {
            unsafe { qjs::JS_FreeValue(ctx, qjs::JS_GetException(ctx)) };
        }
        unsafe { qjs::JS_FreeAtom(ctx, atom) };
    }
    unsafe { qjs::js_free(ctx, tab.cast()) };
}

unsafe fn own_atom_set(
    ctx: *mut qjs::JSContext,
    obj: qjs::JSValue,
) -> std::collections::HashSet<u32> {
    let mut set = std::collections::HashSet::new();
    let mut tab: *mut qjs::JSPropertyEnum = std::ptr::null_mut();
    let mut len: u32 = 0;
    let flags = (qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_SYMBOL_MASK) as i32;
    if unsafe { qjs::JS_GetOwnPropertyNames(ctx, &mut tab, &mut len, obj, flags) } >= 0 {
        for i in 0..len as usize {
            let atom = unsafe { (*tab.add(i)).atom };
            set.insert(atom);
            unsafe { qjs::JS_FreeAtom(ctx, atom) };
        }
        unsafe { qjs::js_free(ctx, tab.cast()) };
    }
    set
}

unsafe fn sync_back_props(
    ctx: *mut qjs::JSContext,
    sub_global: qjs::JSValue,
    sandbox: qjs::JSValue,
    baseline: &std::collections::HashSet<u32>,
) {
    let mut tab: *mut qjs::JSPropertyEnum = std::ptr::null_mut();
    let mut len: u32 = 0;
    let flags = (qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_SYMBOL_MASK | qjs::JS_GPN_ENUM_ONLY) as i32;
    if unsafe { qjs::JS_GetOwnPropertyNames(ctx, &mut tab, &mut len, sub_global, flags) } < 0 {
        unsafe { qjs::JS_FreeValue(ctx, qjs::JS_GetException(ctx)) };
        return;
    }
    for i in 0..len as usize {
        let atom = unsafe { (*tab.add(i)).atom };
        if !baseline.contains(&atom) || unsafe { qjs::JS_HasProperty(ctx, sandbox, atom) == 1 } {
            let val = unsafe { qjs::JS_GetProperty(ctx, sub_global, atom) };
            if unsafe { !qjs::JS_IsException(val) } {
                let _ = unsafe { qjs::JS_SetProperty(ctx, sandbox, atom, val) };
            } else {
                unsafe { qjs::JS_FreeValue(ctx, qjs::JS_GetException(ctx)) };
            }
        }
        unsafe { qjs::JS_FreeAtom(ctx, atom) };
    }
    unsafe { qjs::js_free(ctx, tab.cast()) };
}

#[cfg(test)]
mod tests;
