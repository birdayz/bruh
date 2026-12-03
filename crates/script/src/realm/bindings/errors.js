// src/node_errors.cc, over V8's stack trace API in realm/stack.js.

// errors::TriggerUncaughtException: process._fatalException decides (it
// emits 'uncaughtException', or 'exit' with code 1 when nothing listens);
// unhandled, Node prints the error and exits. Here the script ends with
// the error's stack as its failure (natives.fatal). An exception from
// _fatalException itself is fatal too (kExceptionInFatalExceptionHandler).
{
  const describe = (error) => {
    try {
      if (error !== null && typeof error === 'object' && typeof error.stack === 'string' && error.stack !== '') {
        return error.stack;
      }
    } catch {
      // A throwing stack getter: inspect the value instead.
    }
    try {
      return `Uncaught ${loaders.require('internal/util/inspect').inspect(error)}`;
    } catch {
      return 'Uncaught exception';
    }
  };
  env.triggerUncaughtException = (error, fromPromise) => {
    const handler = env.process._fatalException;
    let handled = false;
    try {
      handled = typeof handler === 'function' && handler(error, fromPromise === true) === true;
    } catch (thrown) {
      env.natives.fatal(describe(thrown));
    }
    if (!handled) env.natives.fatal(describe(error));
  };
}
define('errors', (env) => {
  const { stack } = env.natives;
  // A failed CHECK aborts Node; here it throws, naming the check.
  const check = (ok, what) => { if (!ok) throw new Error(`CHECK failed: ${what}`); };
  const isFunction = (value) => typeof value === 'function';
  // Callbacks Node's C++ keeps per realm or environment. Nothing here calls
  // the source map ones: QuickJS compiles no user code with source maps.
  const callbacks = {
    __proto__: null,
    getSourceMapErrorSource: undefined,
    maybeCacheGeneratedSourceMap: undefined,
    enhanceFatalStackBeforeInspector: undefined,
    enhanceFatalStackAfterInspector: undefined,
    sourceMapsEnabled: false,
  };
  return {
    // Realm::set_prepare_stack_trace_callback: what every error.stack read
    // formats through, called as callback(globalThis, error, callSites).
    setPrepareStackTraceCallback(fn) {
      check(isFunction(fn), 'args[0]->IsFunction()');
      stack.setPrepareStackTraceCallback(fn);
    },
    setGetSourceMapErrorSource(fn) {
      check(isFunction(fn), 'args[0]->IsFunction()');
      callbacks.getSourceMapErrorSource = fn;
    },
    setSourceMapsEnabled(enabled) {
      check(typeof enabled === 'boolean', 'args[0]->IsBoolean()');
      callbacks.sourceMapsEnabled = enabled;
    },
    setMaybeCacheGeneratedSourceMap(fn) {
      check(isFunction(fn), 'args[0]->IsFunction()');
      callbacks.maybeCacheGeneratedSourceMap = fn;
    },
    setEnhanceStackForFatalException(before, after) {
      check(isFunction(before), 'args[0]->IsFunction()');
      check(isFunction(after), 'args[1]->IsFunction()');
      callbacks.enhanceFatalStackBeforeInspector = before;
      callbacks.enhanceFatalStackAfterInspector = after;
    },
    // Value::ToDetailString: never runs JavaScript, never throws.
    noSideEffectsToString(value) {
      return stack.noSideEffectsToString(value);
    },
    // errors::TriggerUncaughtException: process._fatalException decides;
    // unhandled, Node reports and exits, which here is the exception
    // propagating out of the script.
    triggerUncaughtException(error, fromPromise) {
      env.triggerUncaughtException(error, fromPromise);
    },
    // The position V8's message for `error` names: its captured top frame,
    // with the line from the sources the loaders registered (env.sources);
    // without one sourceLine is empty and callers fall back as for code
    // without source.
    getErrorSourcePositions(error) {
      check(error !== null && (typeof error === 'object' || typeof error === 'function'), 'args[0]->IsObject()');
      const frame = stack.topFrame(error);
      const entry = frame?.fileName == null ? undefined : env.sources?.get(frame.fileName);
      const source = typeof entry === 'string' ? entry : (entry?.text ?? frame?.source);
      const lineOneOffset = typeof entry === 'object' && entry !== null ? (entry.lineOneOffset ?? 0) : 0;
      const lines = source === undefined ? undefined : source.split('\n');
      let lineNumber = frame?.line ?? 0;
      let sourceLine = lines === undefined ? undefined : lines[lineNumber - 1];
      let startColumn = frame === undefined || frame.column === null ? 0 : frame.column - 1;
      if (lineNumber === 1 && startColumn >= lineOneOffset) startColumn -= lineOneOffset;
      if (sourceLine !== undefined && startColumn > 0) {
        // QuickJS's column is a UTF-8 byte offset in the line; V8 and Acorn
        // count UTF-16 code units.
        let bytes = 0;
        let units = 0;
        while (units < sourceLine.length && bytes < startColumn) {
          const cp = sourceLine.codePointAt(units);
          bytes += cp <= 0x7f ? 1 : cp <= 0x7ff ? 2 : cp <= 0xffff ? 3 : 4;
          units += cp > 0xffff ? 2 : 1;
        }
        startColumn = units;
        // QuickJS records a call's location at the last subexpression in its
        // arguments; V8 records the callee before the call's opening `(`.
        const findOpenParen = (line, from) => {
          let depth = 0;
          let quote = null;
          const open = [];
          for (let i = 0; i < from && i < line.length; i++) {
            const ch = line[i];
            if (quote !== null) {
              if (ch === '\\') i++;
              else if (ch === quote) quote = null;
              continue;
            }
            if (ch === '\'' || ch === '"' || ch === '`') quote = ch;
            else if (ch === '(') open.push(i);
            else if (ch === ')') open.pop();
            else if (ch === ';') open.length = 0;
          }
          for (let j = open.length - 1; j >= 0; j--) {
            let k = open[j];
            while (k > 0 && (line[k - 1] === ' ' || line[k - 1] === '\t')) k--;
            if (k > 0 && (!/[\s.;,()[\]{}?:]/.test(line[k - 1]) || line[k - 1] === ']')) return open[j];
          }
          return open.length > 0 ? open[open.length - 1] : (depth, -1);
        };
        let paren = findOpenParen(sourceLine, startColumn);
        if (paren < 0 && lineNumber > 1 && lines[lineNumber - 2]?.trimEnd().endsWith('(')) {
          lineNumber--;
          sourceLine = lines[lineNumber - 1];
          paren = sourceLine.trimEnd().length - 1;
        }
        if (paren >= 0) {
          let col = paren;
          while (col > 0 && (sourceLine[col - 1] === ' ' || sourceLine[col - 1] === '\t')) col--;
          while (col > 0 && !/[\s.;,()[\]{}?:]/.test(sourceLine[col - 1])) col--;
          startColumn = col;
        } else if (sourceLine[startColumn] === '.') {
          startColumn++;
        }
      }
      return {
        __proto__: null,
        sourceLine: sourceLine ?? '',
        scriptResourceName: frame?.fileName ?? undefined,
        lineNumber,
        startColumn,
      };
    },
    exitCodes: {
      kNoFailure: 0, kGenericUserError: 1, kInternalJSParseError: 3, kInternalJSEvaluationFailure: 4,
      kV8FatalError: 5, kInvalidFatalExceptionMonkeyPatching: 6, kExceptionInFatalExceptionHandler: 7,
      kInvalidCommandLineArgument: 9, kBootstrapFailure: 10, kInvalidCommandLineArgument2: 12,
      kUnsettledTopLevelAwait: 13, kStartupSnapshotFailure: 14, kProcessTimeout: 124, kAbort: 134,
    },
  };
});
