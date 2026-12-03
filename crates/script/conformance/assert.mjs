import assert from 'node:assert';
const attempts = [
  () => assert.strictEqual(1, 2),
  () => assert.deepStrictEqual({ a: [1, 2] }, { a: [1, 3] }),
  () => assert.ok(0),
  () => assert.throws(() => { throw new TypeError('t'); }, RangeError),
  () => assert.match('abc', /x/),
  () => assert.notStrictEqual(1, 1),
];
for (const attempt of attempts) {
  try { attempt(); console.log('passed'); } catch (e) { console.log(e.name, e.code, e.generatedMessage, JSON.stringify(e.message.split('\n')[0])); }
}
assert.deepStrictEqual(new Map([[1, { x: 1 }]]), new Map([[1, { x: 1 }]]));
assert.throws(() => { throw new Error('m'); }, /m/);
assert.rejects(Promise.reject(new Error('r')), /r/).then(() => console.log('rejects ok'));
console.log('done');
