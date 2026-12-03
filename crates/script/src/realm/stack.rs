//! V8's stack trace API on QuickJS-ng: `stack.js` installs it in a fresh
//! context before anything else runs, through QuickJS-ng's own
//! `Error.prepareStackTrace` hook, and returns what `bindings/errors.js` and
//! `bindings/util.js` build on (`natives.stack`). The engine side — receivers,
//! async frames, more than 64 frames — is the patch in
//! `third_party/rquickjs-sys` (PATCHES.md).
use rquickjs::{Ctx, Function, Object, Result, Value, qjs};

/// The script name of `stack.js`; frames in it are hidden from traces, as
/// V8's own accessors leave none.
const FILE: &str = "node:internal/bruh/stack";

pub(crate) fn install<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let mut options = rquickjs::context::EvalOptions::default();
    options.global = true;
    options.strict = false;
    options.filename = Some(FILE.into());
    let setup: Function = ctx.eval_with_options(include_str!("stack.js"), options)?;
    let proxy = super::util::class("PROXY");
    // A proxy, which V8's data property reads never look through.
    let is_proxy = Function::new(ctx.clone(), move |value: Value<'js>| unsafe {
        qjs::JS_GetClassID(value.as_raw()) == proxy
    })?;
    setup.call((is_proxy,))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_hidden_file_is_the_one_stack_js_names() {
        assert!(include_str!("stack.js").contains(&format!("const FILE = '{}';", super::FILE)));
    }
}
