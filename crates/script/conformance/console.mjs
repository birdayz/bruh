// Node's console, formatted by util.format and util.inspect, into stdout
// and stderr, which the recording joins in order.
console.log('%s is %d years and %i days, %f%%', 'x', 42.5, 7.9, 1.5);
console.log({ a: 1, nested: { deep: { deeper: { deepest: 1 } } }, list: [1, 'two', [3]] });
console.log(new Map([['k', { v: 1 }]]), new Set([1]), [undefined, null], -0, 10n, Symbol('s'));
console.log('%o', { f() {} });
console.log('%j %c|', { j: 1 }, 'color: red');
console.info('info'); console.debug('debug');
console.table([{ a: 1, b: 2 }, { a: 3 }]);
console.group('group');
console.log('indented');
console.groupEnd();
console.dir({ a: { b: { c: { d: 1 } } } }, { depth: 0 });
console.assert(true, 'not printed');
console.count(); console.count('x'); console.count(); console.countReset();
console.log(new Error('boom').message, typeof new Error('x').stack);
process.stdout.write('partial ');
process.stdout.write('line\n');
process.stdout.write(Buffer.from('bytes\n'));
console.log([process.stdout.fd, process.stderr.fd, typeof process.stdout.write, process.stdout.writable]);
class Custom { [Symbol.for('nodejs.util.inspect.custom')]() { return 'custom!'; } }
console.log(new Custom(), [new Custom()]);
console.log('a\nb');
