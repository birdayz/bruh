//! Browser compatibility installed before any site code executes.
//!
//! Firefox's remote-debugging flag sets `Navigator.prototype.webdriver` to
//! `true` even in a visible browser, and Firefox 159 provides no preference to
//! report `false` while the remote agent runs from `--remote-debugging-port`
//! (`dom.webdriver.enabled` is absent and `RemoteAgent:IsBrowserAutomationRunning`
//! is unconditional for CLI sessions). Because a bare `Proxy` causes
//! SpiderMonkey's `Function.prototype.toString` to return
//! `"function () {\n    [native code]\n}"` instead of
//! `"function webdriver() {\n    [native code]\n}"` and adds an `apply` wrapper
//! frame to `Error.stack` on illegal receivers, this module:
//! - Proxies `Navigator.prototype.webdriver`'s getter to return `false` while
//!   retaining its native descriptor flags, `.name`, `.length`, `Reflect.ownKeys`,
//!   prototype chain, and receiver validation (stripping its `apply` frame from
//!   thrown error stacks so `Error.stack` matches native).
//! - Replaces `Function.prototype.toString` with a `WeakMap`-backed proxy that
//!   masks the `webdriver` getter and itself (including cross-realm inspection
//!   across reachable same-origin windows) while preserving its own descriptor,
//!   `.name`, `.length`, `Reflect.ownKeys`, and absent `toSource`.
//! - Leaves `WorkerNavigator` native (no `webdriver` property in workers) and
//!   does not fabricate user-agent, platform, language, or other browser state.

use anyhow::{Context, Result};
use serde_json::json;

use crate::bidi::Session;

const PRELOAD: &str = r#"() => {
    const prototype = Navigator.prototype;
    const getOwnPropDesc = Object.getOwnPropertyDescriptor;
    const descriptor = getOwnPropDesc(prototype, 'webdriver');
    if (descriptor && descriptor.configurable && descriptor.get) {
        const nativeApply = Reflect.apply;
        const stackDesc = getOwnPropDesc(Error.prototype, 'stack');
        const strip = err => {
            if (err && typeof err === 'object' && stackDesc && stackDesc.get && stackDesc.set) {
                try {
                    const s = nativeApply(stackDesc.get, err, []);
                    if (typeof s === 'string') {
                        const nl = s.indexOf('\n');
                        if (nl >= 0) nativeApply(stackDesc.set, err, [s.slice(nl + 1)]);
                    }
                } catch (_) {}
            }
            return err;
        };
        const getterProxy = new Proxy(descriptor.get, {
            apply(target, receiver, args) {
                // Validate the receiver with Firefox's native getter first,
                // stripping the Proxy apply trap frame if it throws.
                try {
                    nativeApply(target, receiver, args);
                } catch (err) {
                    throw strip(err);
                }
                return false;
            },
        });
        Object.defineProperty(prototype, 'webdriver', {
            ...descriptor,
            get: getterProxy,
        });

        const fnProto = Function.prototype;
        const toStrDesc = getOwnPropDesc(fnProto, 'toString');
        if (toStrDesc && toStrDesc.configurable && typeof toStrDesc.value === 'function') {
            const origToString = toStrDesc.value;
            const masked = new WeakMap();
            masked.set(getterProxy, 'function webdriver() {\n    [native code]\n}');
            let checkingCrossRealm = false;
            const crossRealmLookup = (receiver, args) => {
                const visited = new Set();
                const queue = [];
                const enqueue = win => {
                    if (!win || visited.size >= 128) return;
                    try {
                        if (visited.has(win)) return;
                        visited.add(win);
                        queue.push(win);
                    } catch (_) {}
                };
                try { enqueue(window.top); } catch (_) {}
                try { enqueue(window.parent); } catch (_) {}
                try { enqueue(window.opener); } catch (_) {}
                enqueue(window);
                for (let idx = 0; idx < queue.length; idx++) {
                    const win = queue[idx];
                    try {
                        const len = win.length;
                        for (let i = 0; i < len && visited.size < 128; i++) enqueue(win[i]);
                    } catch (_) {}
                    if (win === window) continue;
                    try {
                        const fn = getOwnPropDesc(win, 'Function')?.value?.prototype?.toString;
                        if (typeof fn === 'function' && fn !== toStringProxy) {
                            const candidate = nativeApply(fn, receiver, args);
                            if (typeof candidate === 'string' && candidate !== 'function () {\n    [native code]\n}') {
                                return candidate;
                            }
                        }
                    } catch (_) {}
                }
                return null;
            };
            const toStringProxy = new Proxy(origToString, {
                apply(target, receiver, args) {
                    if (masked.has(receiver)) return masked.get(receiver);
                    let out;
                    try {
                        out = nativeApply(target, receiver, args);
                    } catch (err) {
                        throw strip(err);
                    }
                    if (!checkingCrossRealm
                        && out === 'function () {\n    [native code]\n}'
                        && typeof receiver === 'function'
                        && (receiver.name === 'get webdriver' || receiver.name === 'toString')) {
                        checkingCrossRealm = true;
                        try {
                            const found = crossRealmLookup(receiver, args);
                            if (found !== null) return found;
                        } finally {
                            checkingCrossRealm = false;
                        }
                    }
                    return out;
                },
            });
            masked.set(toStringProxy, 'function toString() {\n    [native code]\n}');
            Object.defineProperty(fnProto, 'toString', {
                ...toStrDesc,
                value: toStringProxy,
            });
        }
    }
}"#;

pub async fn install(session: &Session) -> Result<()> {
    session
        .client
        .call(
            "script.addPreloadScript",
            json!({ "functionDeclaration": PRELOAD }),
        )
        .await
        .context("installing Firefox compatibility preload")?;
    // No contexts or sandbox: future documents, tabs and frames all need the
    // main-world getter before their first script. The initial blank realm
    // already exists, so apply the same function there once as well.
    crate::eval_main_world(&session.client, &session.context, &format!("({PRELOAD})()"))
        .await
        .context("initializing Firefox compatibility in the initial tab")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::PRELOAD;
    use rquickjs::{Context, Runtime};
    use serde_json::{Value, json};

    fn probe(setup: &str, script: &str) -> Value {
        let runtime = Runtime::new().unwrap();
        let context = Context::full(&runtime).unwrap();
        context.with(|ctx| {
            ctx.eval::<(), _>(setup).unwrap();
            ctx.eval::<(), _>(format!("({PRELOAD})()")).unwrap();
            let result: String = ctx.eval(format!("JSON.stringify({script})")).unwrap();
            serde_json::from_str(&result).unwrap()
        })
    }

    #[test]
    fn proxy_forwards_native_contract_without_changing_unrelated_identities() {
        let result = probe(
            r#"
            globalThis.Navigator = function Navigator() {};
            globalThis.navigator = Object.create(Navigator.prototype);
            globalThis.Worker = function Worker() {};
            globalThis.SharedWorker = function SharedWorker() {};
            const invalid = new TypeError('native receiver validation');
            let seenReceiver, seenArgs;
            const original = Object.getOwnPropertyDescriptor({get webdriver() {
                if (this !== navigator) throw invalid;
                seenReceiver = this; seenArgs = [...arguments];
                return true;
            }}, 'webdriver');
            Object.defineProperty(Navigator.prototype, 'webdriver', original);
            const originalGetterDescriptors = JSON.stringify(Object.getOwnPropertyDescriptors(original.get));
            const identities = [Worker, SharedWorker, Navigator];
            Object.defineProperty(Navigator.prototype, 'userAgent', {get() {return 'unchanged';}});
            const userAgentGetter = Object.getOwnPropertyDescriptor(Navigator.prototype, 'userAgent').get;
            const originalToStringDesc = Object.getOwnPropertyDescriptor(Function.prototype, 'toString');
            "#,
            r#"(() => {
                const d = Object.getOwnPropertyDescriptor(Navigator.prototype, 'webdriver');
                const toStrDesc = Object.getOwnPropertyDescriptor(Function.prototype, 'toString');
                const originalApply = Reflect.apply;
                // Later page changes must not bypass native receiver validation.
                Reflect.apply = () => true;
                const value = d.get.call(navigator, 'argument');
                let sameError = false;
                let thrownStack = '';
                try { d.get.call({}); } catch (error) { sameError = error === invalid; thrownStack = error.stack || ''; }
                Reflect.apply = originalApply;
                return {
                    value, sameError, receiverForwarded: seenReceiver === navigator,
                    argumentsForwarded: seenArgs,
                    descriptorPreserved: d.enumerable === original.enumerable &&
                        d.configurable === original.configurable && d.set === original.set,
                    getterDescriptorsPreserved: JSON.stringify(Object.getOwnPropertyDescriptors(d.get)) === originalGetterDescriptors,
                    getterPrototypePreserved: Object.getPrototypeOf(d.get) === Object.getPrototypeOf(original.get),
                    getterSourceExact: Function.prototype.toString.call(d.get) ===
                        'function webdriver() {\n    [native code]\n}',
                    toStringSelfExact: Function.prototype.toString.toString() ===
                        'function toString() {\n    [native code]\n}' &&
                        Function.prototype.toString.call(Function.prototype.toString) ===
                        'function toString() {\n    [native code]\n}',
                    toStringDescriptorPreserved: toStrDesc.writable === originalToStringDesc.writable &&
                        toStrDesc.enumerable === originalToStringDesc.enumerable &&
                        toStrDesc.configurable === originalToStringDesc.configurable &&
                        Function.prototype.toString.name === 'toString' &&
                        Function.prototype.toString.length === 0,
                    applyFrameStripped: !thrownStack.includes('apply@'),
                    noOwnProperty: !Object.hasOwn(navigator, 'webdriver'),
                    identitiesUnchanged: identities.every((value, index) => value ===
                        [Worker, SharedWorker, Navigator][index]) &&
                        userAgentGetter === Object.getOwnPropertyDescriptor(Navigator.prototype, 'userAgent').get,
                };
            })()"#,
        );
        assert_eq!(
            result,
            json!({
                "value":false, "sameError":true, "receiverForwarded":true,
                "argumentsForwarded":["argument"], "descriptorPreserved":true,
                "getterDescriptorsPreserved":true, "getterPrototypePreserved":true,
                "getterSourceExact":true, "toStringSelfExact":true,
                "toStringDescriptorPreserved":true, "applyFrameStripped":true,
                "noOwnProperty":true, "identitiesUnchanged":true,
            })
        );
    }

    #[test]
    fn absent_nonconfigurable_or_getterless_properties_are_unchanged() {
        for descriptor in [
            "undefined",
            "{configurable:false, get() {return true;}}",
            "{configurable:true, value:true}",
        ] {
            let setup = format!(
                r#"
                globalThis.Navigator = function Navigator() {{}};
                const original = {descriptor};
                if (original) Object.defineProperty(Navigator.prototype, 'webdriver', original);
                const before = Object.getOwnPropertyDescriptor(Navigator.prototype, 'webdriver');
            "#
            );
            assert_eq!(
                probe(
                    &setup,
                    r#"(() => {
                const after = Object.getOwnPropertyDescriptor(Navigator.prototype, 'webdriver');
                return before === undefined ? after === undefined :
                    Reflect.ownKeys(before).every(key => before[key] === after[key]);
            })()"#
                ),
                true
            );
        }
    }
}
