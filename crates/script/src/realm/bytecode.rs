//! Node's built-in modules compiled once per process. Every execution boots
//! a fresh realm, and parsing Node's library was most of that boot; QuickJS
//! bytecode for a module's wrapper function is written the first time it is
//! compiled and read back by every later runtime. Bytecode is independent of
//! the runtime that wrote it (atoms are re-interned on reading) but not of
//! the QuickJS build, which is this binary's.
use rquickjs::{Ctx, Value, qjs};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

fn cache() -> &'static Mutex<HashMap<String, &'static [u8]>> {
    static CACHE: OnceLock<Mutex<HashMap<String, &'static [u8]>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The value of evaluating `source` as a sloppy global script named
/// `filename`, compiled at most once per process under `key`.
pub(crate) fn eval<'js>(
    ctx: &Ctx<'js>,
    key: &str,
    filename: &str,
    source: &str,
) -> rquickjs::Result<Value<'js>> {
    let raw = ctx.as_raw().as_ptr();
    let cached = cache().lock().unwrap().get(key).copied();
    // SAFETY: plain QuickJS C API calls on this thread's context; every
    // returned JSValue is either handed to rquickjs, which owns it from then
    // on, or consumed by the next call (JS_EvalFunction frees its argument).
    let function = unsafe {
        match cached {
            Some(bytes) => qjs::JS_ReadObject(
                raw,
                bytes.as_ptr(),
                bytes.len() as _,
                qjs::JS_READ_OBJ_BYTECODE as _,
            ),
            None => {
                let source = std::ffi::CString::new(source)
                    .map_err(|_| rquickjs::Error::new_from_js("source", "script"))?;
                let filename = std::ffi::CString::new(filename)
                    .map_err(|_| rquickjs::Error::new_from_js("filename", "script"))?;
                let compiled = qjs::JS_Eval(
                    raw,
                    source.as_ptr(),
                    source.as_bytes().len() as _,
                    filename.as_ptr(),
                    (qjs::JS_EVAL_TYPE_GLOBAL | qjs::JS_EVAL_FLAG_COMPILE_ONLY) as _,
                );
                if !qjs::JS_IsException(compiled) {
                    let mut size: qjs::size_t = 0;
                    let written = qjs::JS_WriteObject(
                        raw,
                        &mut size,
                        compiled,
                        qjs::JS_WRITE_OBJ_BYTECODE as _,
                    );
                    if !written.is_null() {
                        // Leaked on purpose: one copy per module per process.
                        let bytes: &'static [u8] = Box::leak(
                            std::slice::from_raw_parts(written, size as usize)
                                .to_vec()
                                .into_boxed_slice(),
                        );
                        qjs::js_free(raw, written.cast());
                        cache().lock().unwrap().insert(key.to_owned(), bytes);
                    }
                }
                compiled
            }
        }
    };
    unsafe {
        if qjs::JS_IsException(function) {
            return Err(rquickjs::Error::Exception);
        }
        let value = qjs::JS_EvalFunction(raw, function);
        if qjs::JS_IsException(value) {
            return Err(rquickjs::Error::Exception);
        }
        Ok(Value::from_raw(ctx.clone(), value))
    }
}
