from pathlib import Path
import tempfile
import unittest

from idle_tree import sample, summarize, tree


def process(root, pid, start):
    proc = root / str(pid)
    (proc / 'task' / str(pid)).mkdir(parents=True, exist_ok=True)
    (proc / 'task' / str(pid) / 'children').write_bytes(b'')
    (proc / 'stat').write_bytes(b'1 (x) \xff) S ' + b'0 ' * 10 + b'8 5 ' + b'0 ' * 6 + str(start).encode())
    (proc / 'smaps_rollup').write_bytes(b'Rss: 1024 kB\nPss: 768 kB\nPss_Anon: 124 kB\n')
    return proc


class IdleTree(unittest.TestCase):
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
                 'pss_kib': i, 'rss_kib': 1024} for i in range(301)]
        result = summarize(rows, 100)
        self.assertEqual(result['cpu_one_core_pct'], 1)
        self.assertEqual(result['pss_kib'], {'p50': 150, 'p95': 285, 'peak': 300})
        with self.assertRaises(ValueError):
            summarize(rows[:-1], 100)
        rows[8]['at_ns'] += 700_000_000
        with self.assertRaises(ValueError):
            summarize(rows, 100)
