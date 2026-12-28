import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from bench.hillclimb import compaction_metrics as metrics


USAGE = dict(input=10_000, cached_input=9000, cache_write=500, output=1000)


def record(kind, data):
    return {'kind': kind, 'data': data}


def fixture(trial, arm, journal, **result):
    (trial / 'agent/bruh').mkdir(parents=True)
    (trial / 'agent/bruh/session.jsonl').write_text('\n'.join(map(json.dumps, journal)))
    (trial / 'result.json').write_text(json.dumps({
        'task_name': 'org/shared', 'task_checksum': 'revision-a',
        'config': {'agent': {'env': {'BENCH_ARM': arm}}},
        'verifier_result': {'rewards': {'reward': 1}},
        **result,
    }))


def cli(*args):
    return subprocess.run([sys.executable, metrics.__file__, *args], capture_output=True, text=True)


class CompactionMetricsTest(unittest.TestCase):
    def test_journal_counts_post_compaction_work_and_summary_usage(self):
        def execution(*calls):
            return record('execution', {'calls': calls})

        pre_write = {'name': 'write', 'arguments': '{"path":"./src.py","content":"excerpt… [truncated]'}
        post_write = {'name': 'write', 'arguments': '{"path":"src.py","content":"excerpt… [truncated]'}
        failed_write = {'name': 'write', 'arguments': '{"path":"another.py"}', 'is_error': True}
        checkpoint = record('compacted', [{'origin': 'compaction', 'text': 'checkpoint'}])
        summary = record('batch', [
            record('auxiliary', {'purpose': 'compaction', 'outcome': {'status': 'completed', 'usage': USAGE}}),
            record('auxiliary_usage', USAGE),
            checkpoint,
        ])
        journal = [
            record('usage', USAGE),
            execution({'name': 'bash', 'arguments': '{"command":"cat src.py"}'},
                      {'name': 'bash', 'arguments': '{"command":"cat link/../different.py"}'},
                      {'name': 'write', 'arguments': '{"path":"link/../different.py"}'},
                      pre_write, failed_write),
            record('compacted', []),  # mask before any summary
            execution({'name': 'read.lines', 'arguments': '{"path":"./src.py"}'},
                      {'name': 'readiness', 'arguments': '{"path":"src.py"}'},
                      {**post_write, 'is_error': True}, post_write, {**failed_write, 'is_error': False},
                      {'name': 'read.lines', 'arguments': '{"path":"different.py"}'},
                      {'name': 'write', 'arguments': '{"path":"different.py"}'}),
            summary,
            record('usage', USAGE),
            summary,  # a real subsequent summary may have identical text
            record('usage', USAGE),
            checkpoint,  # mask kept prior checkpoint; not a new summary
        ]
        with tempfile.TemporaryDirectory() as root:
            trial = Path(root)
            fixture(trial, 'tail', journal)
            row = metrics.trial(trial)

        self.assertEqual(row['arm'], 'tail')
        self.assertEqual(row['compactions'], 4)
        self.assertEqual(row['reread'], 1)
        self.assertEqual(row['rewrite'], 1)
        self.assertEqual(row['summary_chars'], [10, 10])
        self.assertEqual(row['aux_hit'], [0.9, 0.9])
        self.assertEqual(row['steps'], 3)
        self.assertEqual(row['steps_after'], 2)
        self.assertEqual(row['tokens']['input'], 50_000)
        self.assertEqual(row['tokens']['output'], 5000)
        self.assertEqual(row['uncached'], 5000)
        self.assertAlmostEqual(row['cost'], 5 * (500 * 3 + 9000 * 0.3 + 500 * 3.75 + 1000 * 15) / 1e6)

    def test_paired_cli_counts_distinct_valid_trials_of_the_same_task_revision(self):
        journal = [record('usage', USAGE)]
        with tempfile.TemporaryDirectory() as root:
            run = Path(root) / 'run'
            job = run / 'job-01'
            fixture(job / 'control', 'base', journal, id='base-id')
            fixture(job / 'control-copy', 'base', journal, id='base-id')
            fixture(job / 'variant', 'tail', journal, id='tail-id',
                    verifier_result={'rewards': {'reward': 0}})
            (job / 'variant/config.json').write_text('malformed json')
            fixture(job / 'invalid', 'tail', journal, reward_valid=False)
            fixture(job / 'other-package', 'base', journal, task_name='other/shared')
            fixture(job / 'another-package', 'tail', journal, task_name='different/shared')
            fixture(job / 'other-revision', 'base', journal, task_checksum='revision-b')
            fixture(job / 'another-revision', 'tail', journal, task_checksum='revision-c')
            fixture(job / 'unselected', 'stranger', journal)
            result = cli(run, job, f'{run}/.', '--arms', 'base, tail', '--paired', '-k', '1')
            not_enough = cli(run, job, '--arms', 'base,tail', '--paired', '-k', '2')

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('1 complete paired tasks at k=1; 5 with any scored trial.', result.stdout)
        self.assertIn('Scored trials with journals (including incomplete blocks): base 3, tail 3', result.stdout)
        self.assertIn('| base | 1/1 | +0/−0 | 10.0k | 1.0k | 1.0k | 0.02 | 1.0 | 0.00 | 0.00 | 0.00 | — | — |', result.stdout)
        self.assertIn('| tail | 0/1 | +0/−1 | 10.0k | 1.0k | 1.0k | 0.02 | 1.0 | 0.00 | 0.00 | 0.00 | — | — |', result.stdout)
        self.assertNotIn('stranger', result.stdout)
        self.assertEqual(not_enough.returncode, 0, not_enough.stderr)
        self.assertIn('0 complete paired tasks', not_enough.stdout)
        self.assertNotIn('| Arm |', not_enough.stdout)

    def test_paired_cli_rejects_missing_or_invalid_arguments(self):
        for args in (('-k', '1'), ('--arms', 'base,tail'), ('--arms', 'x,x', '-k', '1'),
                     ('--arms', 'x,', '-k', '1'), ('--arms', 'x', '-k', '1'), ('--arms', 'x,y', '-k', '0')):
            with self.subTest(args=args):
                result = cli('run', '--paired', *args)
                self.assertEqual(result.returncode, 2)
                self.assertIn('--paired requires at least two distinct --arms and a positive -k', result.stderr)


if __name__ == '__main__':
    unittest.main()
