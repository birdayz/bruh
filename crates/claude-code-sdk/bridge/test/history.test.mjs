import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm, stat } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  prepareHistory, validateHistory, nativeHistory, toolResultContent, MCP_PREFIX, CONTINUE_PROMPT,
} from '../history.mjs';

const text = value => ({ type: 'text', text: value });
const user = content => ({ role: 'user', content });
const assistant = content => ({ role: 'assistant', content });
const call = { type: 'tool_use', id: 'toolu_a', name: 't_a', input: { path: 'file' } };
const result = { type: 'tool_result', tool_use_id: 'toolu_a', content: 'done' };
const image = { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'AA==' } };

async function scratch(t) {
  const root = await mkdtemp(join(tmpdir(), 'bruh-sdk-test-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  return root;
}

test('history requires complete unique tool exchanges instead of repairing them', () => {
  assert.throws(() => validateHistory([assistant([call])]), /unanswered/);
  assert.throws(() => validateHistory([user([result])]), /unmatched/);
  assert.throws(() => validateHistory([assistant([call]), user([result, result])]), /unmatched/);
  assert.throws(() => validateHistory([assistant([call]), user([result]), assistant([call]), user([result])]), /duplicate/);
  assert.throws(() => validateHistory([assistant([call]), assistant([text('skip')])]), /unanswered/);
  assert.doesNotThrow(() => validateHistory([assistant([call]), user([result])]));
});

test('history tool names expand even when not present in current tool definitions', () => {
  const original = [assistant([call])];
  assert.equal(nativeHistory(original)[0].content[0].name, MCP_PREFIX + 't_a');
  assert.equal(original[0].content[0].name, 't_a');
  assert.equal(nativeHistory([assistant([{ ...call, name: MCP_PREFIX + 't_a' }])])[0].content[0].name,
    MCP_PREFIX + 't_a');
});

test('fresh ordinary prompt is verbatim, including slash syntax, file mentions and images', async t => {
  const directory = await scratch(t);
  const content = [text('/compact @secret\n  exact text\n'), image];
  const prepared = await prepareHistory([user(content)], { directory, model: 'test-model' });
  assert.deepEqual(prepared, { prompt: content });
});

test('private transcript preserves signed reasoning, images, order and tool IDs', async t => {
  const directory = await scratch(t);
  const thinking = { type: 'thinking', thinking: 'reason\ud800\n', signature: 'signed+bytes=' };
  const redacted = { type: 'redacted_thinking', data: 'opaque+' };
  const messages = [user([text('original'), image]), assistant([thinking, redacted, call]),
    user([{ ...result, content: [text('result'), image] }]), assistant([text('answer')]), user([text('new')])];
  const prepared = await prepareHistory(messages, { directory, model: 'test-model', version: '2.1.321' });
  assert.deepEqual(prepared.prompt, [text('new')]);
  assert.ok(prepared.resume.startsWith(directory + '/'));
  const records = (await readFile(prepared.resume, 'utf8')).trim().split('\n').map(JSON.parse);
  assert.equal(records.length, 4);
  assert.ok(records.every(record => record.version === '2.1.321'));
  assert.deepEqual(records[0].message.content, messages[0].content);
  assert.deepEqual(records[1].message.content, [thinking, redacted, { ...call, name: MCP_PREFIX + call.name }]);
  assert.deepEqual(records[2].message.content, messages[2].content);
  assert.equal(records[1].parentUuid, records[0].uuid);
  assert.equal(records[2].parentUuid, records[1].uuid);
  assert.equal((await stat(prepared.resume)).mode & 0o777, 0o600);
});

test('result-ended reconstruction explicitly uses a synthetic prompt', async t => {
  const directory = await scratch(t);
  const prepared = await prepareHistory([user([text('start')]), assistant([call]), user([result])],
    { directory, model: 'test-model' });
  assert.deepEqual(prepared.prompt, [text(CONTINUE_PROMPT)]);
  const records = (await readFile(prepared.resume, 'utf8')).trim().split('\n').map(JSON.parse);
  assert.equal(records.length, 3);
  assert.deepEqual(records.at(-1).message.content, [result]);
});

test('failed-result images must be adjacent user images in both new and imported history', async t => {
  const directory = await scratch(t);
  const failed = { ...result, is_error: true, content: [text('failure'), image] };
  await assert.rejects(prepareHistory([assistant([call]), user([failed])],
    { directory, model: 'test-model' }), /adjacent user blocks/);
  const sibling = [assistant([call]), user([
    { ...failed, content: [text('failure')] }, text('Image from failed tool toolu_a'), image,
  ])];
  const prepared = await prepareHistory(sibling, { directory, model: 'test-model' });
  const records = (await readFile(prepared.resume, 'utf8')).trim().split('\n').map(JSON.parse);
  assert.deepEqual(records.at(-1).message.content, sibling.at(-1).content);
});

test('MCP result projection keeps image bytes and represents empty content', () => {
  assert.deepEqual(toolResultContent([text('look'), image]), [text('look'),
    { type: 'image', data: 'AA==', mimeType: 'image/png' }]);
  assert.deepEqual(toolResultContent([]), [text('')]);
  assert.deepEqual(toolResultContent(''), [text('')]);
  assert.throws(() => validateHistory([user([{ type: 'image', source: { type: 'url', url: 'https://example.com' } }])]), /image/);
});
