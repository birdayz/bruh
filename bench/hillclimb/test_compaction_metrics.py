import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest

import compaction_metrics as metrics


class CompactionMetricsTest(unittest.TestCase):
    def test_journal_counts_post_compaction_work_and_summary_usage(self):
        def record(kind, data):
            return {'kind': kind, 'data': data}

        def execution(*calls):
            return record('execution', {'calls': calls})

        usage = dict(input=1000, cached_input=900, cache_write=50, output=100)
        write = {'name': 'write', 'arguments': '{"path":"./src.py","content":"excerpt… [truncated]'}
        reread = {'name': 'read.lines', 'arguments': '{"path":"src.py"}'}
        journal = [
            record('usage', usage),
            execution({'name': 'bash', 'arguments': '{"command":"cat ./src.py"}'}, write),
            record('compacted', []),  # mask, with no auxiliary call or checkpoint
            execution(reread, {**write, 'is_error': True}, write),
            record('batch', [
                record('auxiliary', {'purpose': 'compaction', 'outcome': {'usage': usage}}),
                record('auxiliary_usage', usage),
                record('compacted', [{'origin': 'compaction', 'text': 'checkpoint'}]),
            ]),
            record('usage', usage),
            record('compacted', [{'origin': 'compaction', 'text': 'checkpoint'}]),  # mask kept prior checkpoint
        ]
        with tempfile.TemporaryDirectory() as root:
            trial = Path(root)
            (trial / 'agent/bruh').mkdir(parents=True)
            (trial / 'agent/bruh/session.jsonl').write_text('\n'.join(map(json.dumps, journal)))
            (trial / 'result.json').write_text(json.dumps({
                'task_name': 'task', 'verifier_result': {'rewards': {'reward': 1}},
            }))
            (trial / 'config.json').write_text(json.dumps({'agent': {'env': {'BENCH_ARM': 'tail'}}}))
            row = metrics.trial(trial)

        self.assertEqual(row['arm'], 'tail')
        self.assertEqual(row['compactions'], 3)
        self.assertEqual(row['reread'], 1)
        self.assertEqual(row['rewrite'], 1)
        self.assertEqual(row['summary_chars'], [10])
        self.assertEqual(row['aux_hit'], [0.9])
        self.assertEqual(row['steps'], 2)
        self.assertEqual(row['steps_after'], 1)
        self.assertEqual(row['tokens']['input'], 3000)
        self.assertEqual(row['tokens']['output'], 300)
        self.assertEqual(row['uncached'], 300)
        self.assertAlmostEqual(row['cost'], 3 * (50 * 3 + 900 * 0.3 + 50 * 3.75 + 100 * 15) / 1e6)

    def test_pairs_only_complete_attempt_blocks(self):
        def trial(task, arm, reward, cost):
            return dict(task=task, arm=arm, reward=reward, tokens={'input': 10_000, 'output': 1000},
                        uncached=1000, cost=cost, steps=4, compactions=1, reread=2, rewrite=1,
                        summary_chars=[1000], aux_hit=[0.8])

        data = [trial('a', 'base', r, 2) for r in (0, 1)] + [trial('a', 'tail', 1, 1)] * 2
        data += [trial('b', 'base', 1, 100), trial('b', 'tail', None, 100)]
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            metrics.paired(data, ['base', 'tail'], 2)
        report = output.getvalue()
        self.assertIn('1 complete paired tasks at k=2; 2 with any scored trial.', report)
        self.assertIn('| base | 1/2 | +0/−0 | 10.0k | 1.0k | 1.0k | 2.00 |', report)
        self.assertIn('| tail | 2/2 | +1/−0 | 10.0k | 1.0k | 1.0k | 1.00 |', report)


if __name__ == '__main__':
    unittest.main()
