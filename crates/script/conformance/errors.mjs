// Errors and their stacks as V8 and Node shape them. Paths and columns
// differ between runs, so only first lines, frame counts and function names
// are printed. util.inspect of errors is in errors-inspect.mjs.
import path from 'node:path';
import { EventEmitter } from 'node:events';

const first = (error) => String(error.stack).split('\n')[0];
const frames = (error) => String(error.stack).split('\n').slice(1);
const names = (error) => {
  const saved = Error.prepareStackTrace;
  Error.prepareStackTrace = (_, sites) => sites.map((site) => site.getFunctionName());
  const stack = error.stack;
  Error.prepareStackTrace = saved;
  return stack;
};
const thrown = (fn) => { try { fn(); } catch (error) { return error; } return null; };

// The first line is ErrorUtils::ToString, read when stack is first read.
const late = new Error('before');
late.message = 'after';
console.log(first(late));
class Named extends Error { constructor(message) { super(message); this.name = 'Named'; } }
console.log(first(new Named('custom')));
console.log(first(thrown(() => null.x)).split(':')[0]);
console.log(first(new RangeError('range')), first(new Error()), JSON.stringify(first(new Error(''))));

// Descriptors: an own accessor on each error, data properties on Error.
const d = (object, key) => {
  const desc = Object.getOwnPropertyDescriptor(object, key);
  return desc && Object.entries(desc).map(([k, v]) => `${k}=${typeof v === 'function' ? 'fn' : typeof v === 'string' ? 'str' : v}`).join(',');
};
console.log(d(new Error('x'), 'stack'), d(Error.prototype, 'stack'));
console.log(d(Error, 'stackTraceLimit'), d(Error, 'captureStackTrace'), typeof Error.prepareStackTrace);
console.log(Object.getOwnPropertyNames(new Error('x')).join(), Object.getOwnPropertyNames(new TypeError('x', { cause: 1 })).join());
const getter = Object.getOwnPropertyDescriptor(new Error(), 'stack').get;
console.log(getter === Object.getOwnPropertyDescriptor(new TypeError(), 'stack').get, JSON.stringify(getter.name), getter.call({}));
const set = new Error('set');
set.stack = 42;
console.log(set.stack, first(Object.create(new Error('proto'))));

// Function names of frames, and constructor frames skipped.
function outer() { return inner(); }
function inner() { return new Error('named'); }
console.log(names(outer()).slice(0, 2).join());
function make() { return new Named('sub'); }
console.log(names(make())[0]);
console.log(frames(outer())[0].trim().split(' ')[1], frames([1].map(() => new Error('m'))[0])[1].trim());
class Thing { constructor() { this.error = new Error('ctor'); } }
console.log(frames(new Thing().error)[0].trim().split(' ').slice(0, 3).join(' '));
console.log(Reflect.construct(Error, ['r'], Object).stack);

// Error.stackTraceLimit.
function deep(n) { return n === 0 ? new Error('deep') : deep(n - 1); }
const saved = Error.stackTraceLimit;
Error.stackTraceLimit = 3;
console.log(frames(deep(10)).length, names(deep(10)).join());
Error.stackTraceLimit = 0;
console.log(JSON.stringify(new Error('none').stack));
Error.stackTraceLimit = 'x';
console.log(new Error('q').stack, d(new Error('q'), 'stack'));
const holder = {};
Error.captureStackTrace(holder);
console.log('stack' in holder, holder.stack);
delete Error.stackTraceLimit;
console.log(new Error('deleted').stack);
Error.stackTraceLimit = saved;

// Error.captureStackTrace(object, constructorOpt).
function capture() { const object = { name: 'Captured', message: 'here' }; Error.captureStackTrace(object, capture); return object; }
function callsCapture() { return capture(); }
console.log(first(callsCapture()), names(callsCapture())[0]);
const plain = {};
Error.captureStackTrace(plain, function notOnTheStack() {});
console.log(JSON.stringify(plain.stack));
console.log(first(thrown(() => Error.captureStackTrace(1))));
console.log(first(thrown(() => Error.captureStackTrace(Object.freeze({})))));

// Error.prepareStackTrace(error, callSites) and CallSite.
let calls = 0;
Error.prepareStackTrace = (error, sites) => { calls++; return `prepared ${error.message} ${sites.length > 0}`; };
const lazy = new Error('lazy');
console.log(calls, lazy.stack, calls, lazy.stack, calls);
Error.prepareStackTrace = (error, sites) => sites;
function site() { return new Error('site').stack[0]; }
const s = site();
console.log(Object.getOwnPropertyNames(Object.getPrototypeOf(s)).sort().join());
console.log(s.getFunctionName(), s.getTypeName(), s.getMethodName(), s.isNative(), s.isToplevel(), s.isEval(),
  s.isConstructor(), s.isAsync(), s.isPromiseAll(), s.getPromiseIndex(), s.getThis(), s.getFunction(), s.getEvalOrigin(),
  typeof s.getLineNumber(), typeof s.getColumnNumber(), Object.prototype.toString.call(s), String(s).split(' ')[0]);
const builtin = [1].map(() => new Error('map').stack)[0][1];
console.log(builtin.getFunctionName(), builtin.getTypeName(), builtin.getMethodName(), builtin.getFileName(),
  builtin.getLineNumber(), builtin.isNative(), builtin.isToplevel(), String(builtin));
const evaluated = eval('new Error("eval").stack')[0];
console.log(evaluated.getFunctionName(), evaluated.getFileName(), evaluated.isEval(), String(evaluated).split(' (')[0]);
const ctorSite = new Thing().error.stack[0];
console.log(ctorSite.isConstructor(), ctorSite.getFunctionName(), ctorSite.isToplevel(), String(ctorSite).split(' (')[0]);
Error.prepareStackTrace = (error) => error.stack;
console.log(first(new Error('recursive')));
Error.prepareStackTrace = () => { throw new Error('in prepare'); };
console.log(thrown(() => new Error('throws').stack).message);
Error.prepareStackTrace = undefined;
console.log(first(new Error('restored')), frames(new Error('restored')).length > 0);

// Node's errors: codes, messages, the [code] in the first line.
for (const fn of [
  () => path.join(1),
  // Not Buffer.alloc(-1): its message names kMaxLength, which is QuickJS's.
  () => Buffer.alloc('x'),
  () => Buffer.alloc(1, 'z', 'nope'),
  () => new EventEmitter().emit('error', new Error('unhandled')),
  () => new EventEmitter().emit('error', 'text'),
  () => new EventEmitter().setMaxListeners(-1),
  () => new EventEmitter().on('x', 1),
  () => Buffer.from({}),
]) {
  const error = thrown(fn);
  console.log(error.name, error.code, error.message);
  console.log(first(error), error instanceof TypeError || error instanceof RangeError || error instanceof Error);
  console.log(String(error), Object.keys(error).join());
}
const nodeError = thrown(() => path.join(1));
console.log(names(nodeError)[0], Object.getOwnPropertyNames(nodeError).sort().join());

// AggregateError and cause.
const aggregate = new AggregateError([new Error('one'), new TypeError('two')], 'many');
console.log(first(aggregate), aggregate.errors.length, Object.getOwnPropertyNames(aggregate).join());
const caused = new Error('outer', { cause: 'why' });
console.log(caused.cause, Object.getOwnPropertyDescriptor(caused, 'cause').enumerable, first(caused));
