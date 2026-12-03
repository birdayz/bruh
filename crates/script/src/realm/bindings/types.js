// src/node_types.cc: V8's Value::Is* predicates, which test what the engine
// made an object as (its class), never what its prototype chain claims.
// QuickJS-ng records that as the object's class id. The typed array and
// DataView predicates are JavaScript in lib/internal/util/types.js, not here.
define('types', (env) => {
  const { classId, classes: C } = env.natives.util;
  const is = (...ids) => (value) => { const id = classId(value); return ids.includes(id); };
  const types = {
    // Strict and sloppy (mapped) arguments objects alike.
    isArgumentsObject: is(C.ARGUMENTS, C.MAPPED_ARGUMENTS),
    isArrayBuffer: is(C.ARRAY_BUFFER),
    // V8 asks the function's kind, so an async generator function counts;
    // a bound function is not a JSFunction and does not.
    isAsyncFunction: is(C.ASYNC_FUNCTION, C.ASYNC_GENERATOR_FUNCTION),
    isBigIntObject: is(C.BIG_INT),
    isBooleanObject: is(C.BOOLEAN),
    isDate: is(C.DATE),
    // QuickJS has no v8::External; nothing in this runtime makes one.
    isExternal: () => false,
    isGeneratorFunction: is(C.GENERATOR_FUNCTION, C.ASYNC_GENERATOR_FUNCTION),
    // JSAsyncGeneratorObject is a JSGeneratorObject in V8.
    isGeneratorObject: is(C.GENERATOR, C.ASYNC_GENERATOR),
    isMap: is(C.MAP),
    isMapIterator: is(C.MAP_ITERATOR),
    isModuleNamespaceObject: is(C.MODULE_NS),
    // QuickJS's own DOMException is its own class; V8's is a JSError.
    isNativeError: is(C.ERROR, C.DOM_EXCEPTION),
    isNumberObject: is(C.NUMBER),
    isPromise: is(C.PROMISE),
    isProxy: is(C.PROXY),
    isRegExp: is(C.REGEXP),
    isSet: is(C.SET),
    isSetIterator: is(C.SET_ITERATOR),
    isSharedArrayBuffer: is(C.SHARED_ARRAY_BUFFER),
    isStringObject: is(C.STRING),
    isSymbolObject: is(C.SYMBOL),
    isWeakMap: is(C.WEAKMAP),
    isWeakSet: is(C.WEAKSET),
    isAnyArrayBuffer: is(C.ARRAY_BUFFER, C.SHARED_ARRAY_BUFFER),
    isBoxedPrimitive: is(C.NUMBER, C.STRING, C.BOOLEAN, C.BIG_INT, C.SYMBOL),
  };
  return types;
});
