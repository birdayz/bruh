// util.inspect(error): Node prints the stack, with the properties V8's
// stack does not show after it. Frames carry paths, so lines starting
// with `at ` are dropped.
import util from 'node:util';

const shown = (value) => util.inspect(value).split('\n').filter((line) => !line.trim().startsWith('at ')).join('|');
const inspected = new Error('inspected');
inspected.code = 'E_CODE';
inspected.extra = { a: 1 };
console.log(shown(inspected));
console.log(shown(new Error('cause', { cause: new TypeError('inner') })));
console.log(util.inspect(Object.assign(new Error('nostack'), { stack: undefined })));
const custom = new Error('plain');
custom.stack = 'custom stack';
console.log(util.inspect(custom));
class Named extends Error { constructor() { super('named'); this.name = 'Named'; } }
console.log(shown(new Named()));
console.log(shown(new AggregateError([new Error('one'), new TypeError('two')], 'many')));
let nodeError;
try { Buffer.alloc('x'); } catch (error) { nodeError = error; }
console.log(shown(nodeError));
console.log(shown({ nested: new RangeError('in object') }));
