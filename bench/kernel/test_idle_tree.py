import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from idle_compare import compare
from idle_tree import main, sample, summarize, tree


def process(root, pid, start):
    proc = root / str(pid)
    (proc / 'task' / str(pid)).mkdir(parents=True, exist_ok=True)
    (proc / 'task' / str(pid) / 'children').write_bytes(b'')
    (proc / 'stat').write_bytes(b'1 (x) \xff) S ' + b'0 ' * 10 + b'8 5 ' + b'0 ' * 6 + str(start).encode())
    (proc / 'smaps_rollup').write_bytes(b'Rss: 1024 kB\nPss: 768 kB\nPss_Anon: 124 kB\n')
    return proc


class IdleTree(unittest.TestCase):
    def test_paired_idle_rejects_listener_replacement_before_summary(self):
        root = Path('/proc/12345678')
        child = Path('/proc/12345679')
        rows = [dict(at_ns=i*10**9, members=2, cpu_ticks=i, pss_kib=100, rss_kib=200) for i in range(301)]
        for inode, code in ((b'1', 0), (b'2', 1)):
            with (patch('sys.argv', ['idle_tree', root.name, '--scenario', 'test', '--proxy', '8080']),
                  patch('sys.stdout', new_callable=io.StringIO) as output,
                  patch('idle_tree.time.sleep'), patch('idle_tree.counters', return_value=(1, 0)),
                  patch('idle_tree.tree', return_value={root: 1, child: 2}),
                  patch('idle_tree.identity', return_value={'build': 'a'*64, 'hz': 100}),
                  patch('idle_tree.executable_digest', return_value='b'*64),
                  patch('idle_tree.listener', side_effect=[(child, b'1'), (child, inode)]),
                  patch('idle_tree.sample', side_effect=rows)):
                self.assertEqual(main(), code)
            lines = output.getvalue().splitlines()
            self.assertEqual(json.loads(lines[0])['kernel'], 'b'*64)
            self.assertIn('failed' if code else 'summary', json.loads(lines[-1]))

    def test_includes_worker_children_and_rejects_reuse_or_missing_data(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            parent = process(root, 1, 50)
            worker = parent / 'task' / '2'
            worker.mkdir()
            (worker / 'children').write_bytes(b'3 ')
            child = process(root, 3, 52)
            expected = tree(parent)
            row = sample(parent, expected)
            self.assertEqual((row['cpu_ticks'], row['pss_kib'], row['rss_kib']), (26, 1536, 2048))
            process(root, 3, 53)
            with self.assertRaises(ValueError):
                sample(parent, expected)
            (child / 'smaps_rollup').write_bytes(b'Rss: 10 kB\n')
            with self.assertRaises(KeyError):
                sample(parent, tree(parent))

    def test_cpu_and_memory_over_complete_window(self):
        rows = [{'at_ns': i * 10**9, 'members': 4, 'cpu_ticks': i + 100,
                 'pss_kib': max(1, i), 'rss_kib': 1024} for i in range(301)]
        result = summarize(rows, 100)
        self.assertEqual(result['cpu_one_core_pct'], 1)
        self.assertEqual(result['pss_kib'], {'p50': 150, 'p95': 285, 'peak': 300})
        with self.assertRaises(ValueError):
            summarize(rows[:-1], 100)
        rows[8]['at_ns'] += 700_000_000
        with self.assertRaises(ValueError):
            summarize(rows, 100)


class IdleComparison(unittest.TestCase):
    def setUp(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        self.paths = [Path(root) / str(i) for i in range(4)]
        for i in range(4):
            self.window(i)

    def window(self, index, pss=200 * 1024, ticks=300, **changes):
        header = {'scenario': 'a' * 64, 'session': 'b' * 64, 'kernel': 'e' * 64, 'hz': 100,
                  'build': ('c' if index % 2 else 'd') * 64, **changes}
        rows = [{'at_ns': (index * 400 + i) * 10**9, 'members': 5, 'cpu_ticks': ticks * i // 300,
                 'pss_kib': pss, 'rss_kib': pss + 1024} for i in range(301)]
        result = {'summary': summarize(rows, header['hz'])}
        self.paths[index].write_text(''.join(json.dumps(item) + '\n' for item in [header, *rows, result]))

    def test_exact_limits_retest_and_consecutive_failures(self):
        for index in (1, 3):
            self.window(index, 210 * 1024, 360)
        self.assertEqual(compare(self.paths)['idle_only'], 'within_limits')
        self.window(3, 210 * 1024, 361)
        report = compare(self.paths)
        self.assertEqual(report['idle_only'], 'retest')
        self.assertEqual(report['batches'][1]['exceeded'], ['cpu'])
        self.window(1, 210 * 1024, 361)
        self.assertEqual(compare(self.paths)['idle_only'], 'blocked')

    def test_memory_requires_both_relative_and_absolute_limits(self):
        for baseline, delta in [(100 * 1024, 5 * 1024 + 1), (400 * 1024, 10 * 1024 + 1)]:
            self.window(0, baseline)
            self.window(1, baseline + delta)
            self.assertEqual(compare(self.paths)['batches'][0]['exceeded'], ['pss'])

    def test_rejects_mismatched_replayed_and_corrupt_evidence(self):
        with self.assertRaises(ValueError):
            compare(self.paths[:2] * 2)
        for key in ('scenario', 'session', 'kernel', 'build', 'hz'):
            self.window(3, **{key: 200 if key == 'hz' else 'f' * 64})
            with self.assertRaises(ValueError):
                compare(self.paths)
        self.window(3)
        lines = self.paths[3].read_text().splitlines()
        for invalid in (lines[:-1], lines + [lines[-1]], lines[:-1] + ['{}'],
                        [lines[0], '{}', *lines[2:]]):
            self.paths[3].write_text('\n'.join(invalid))
            with self.assertRaises(ValueError):
                compare(self.paths)
