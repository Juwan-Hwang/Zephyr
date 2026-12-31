import json
from pathlib import Path
import tempfile
import unittest

import gui_report
import idle_tree
import single_report
import traffic


class SingleReport(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.files = [self.root / name for name in ('baseline', 'candidate', 'kernel', 'scenario')]
        for path in self.files:
            path.write_text(path.name)
        for index in range(4):
            self.window(index)

    def window(self, index, idle=100, cold=100, offset=0, **warm):
        prefix = ('base1', 'new1', 'base2', 'new2')[index]
        build = single_report.digest(self.files[index % 2])
        identity = dict(session='a'*64, hz=100, scenario=single_report.digest(self.files[3]),
                        kernel=single_report.digest(self.files[2]), build=build)

        def write(suffix, rows):
            path = self.root / (prefix + suffix + '.jsonl')
            path.write_text(''.join(json.dumps(row) + '\n' for row in rows))

        def usage(t):
            return dict(at_ns=(index * 1000 + t) * 10**9, members=2, cpu_ticks=t,
                        pss_kib=idle, rss_kib=1024)

        rows = [usage(t) for t in range(301)]
        write('', [identity, *rows, {'summary': idle_tree.summarize(rows, 100)}])
        rows = [dict(round=i + 1, before=usage(offset + 400 + 2*i), after=usage(offset + 401 + 2*i),
                     bulk_ns=100000, latency_ns=[1000]*30) for i in range(30)]
        header = dict(identity, rounds=30, burst=30, bytes=128 * 2**20)
        write('-load', [header | warm, *rows, {'summary': traffic.summarize(rows, 100)}])
        rows = []
        for i in range(30):
            end = usage(500 + i)
            start = end['at_ns'] - 1000
            rows.append(dict(identity, round=i+1, rounds=30, start_ns=start, first_ns=start+cold,
                             attempts=1, usage=end))
        write('-cold', rows)

    def run_report(self):
        return single_report.report(self.root, *self.files)

    def gui(self, task, **changes):
        suffix = {'idle': '', 'warm': '-load', 'cold': '-cold'}[task] + '.jsonl'
        zephyr = ('zephyr', '1.2.0', self.files[1], self.root / ('new1' + suffix))
        peer = ('v2rayn', 'v1.0', self.files[0], self.root / ('base1' + suffix))
        args = dict(scenario=self.files[3], kernel=self.files[2], apps=[zephyr, peer])
        return gui_report.report(task, **(args | changes))

    def test_gui_comparison_is_per_task_and_lists_only_measured_peers(self):
        self.window(1, idle=115, cold=80)
        for task, metric, delta in [('idle', 'pss_p95_kib', 15), ('cold', 'p95_ns', -20),
                                    ('warm', 'median_mib_s', 0)]:
            with self.subTest(task=task):
                result = self.gui(task)
                self.assertEqual(result['status'], 'matched')
                self.assertEqual(len(result['unmeasured']), 4)
                self.assertEqual(result['comparison'][metric]['best_peers'], ['v2rayn'])
                self.assertEqual(result['comparison'][metric]['zephyr_minus_peer'], delta)
                self.assertNotIn(str(self.root), json.dumps(result))

    def test_gui_refuses_bare_replayed_overlapping_or_unmatched_windows(self):
        zephyr = ('zephyr', '1.0', self.files[1], self.root / 'new1.jsonl')
        only = self.gui('idle', apps=[zephyr])
        self.assertEqual((only['status'], only['comparison']), ('no_peer', None))
        for peer in [('hiddify', '1.0', *zephyr[2:]), ('v2rayn', '1.0', self.files[2], self.root / 'base1.jsonl'),
                     ('v2rayn', '1.0+private', self.files[0], self.root / 'base1.jsonl')]:
            with self.assertRaises(ValueError):
                self.gui('idle', apps=[zephyr, peer])
        for change in ({'session': 'f'*64}, {'offset': 1000}, {'kernel': 'a'*64}):
            self.window(0, **change)
            with self.assertRaises(ValueError):
                self.gui('warm')
        (self.root / 'base1-cold.jsonl').write_text('{"failed":"TimeoutError"}\n')
        with self.assertRaises(ValueError):
            self.gui('cold')

    def test_two_whole_batches_even_when_different_tasks_regress(self):
        self.assertEqual(self.run_report()['single_kernel'], 'within_limits')
        self.window(1, idle=106)
        self.assertEqual(self.run_report()['single_kernel'], 'retest')
        self.window(3, cold=106)
        report = self.run_report()
        self.assertEqual(report['exceeded'], [['idle'], ['cold']])
        self.assertEqual(report['single_kernel'], 'blocked')

    def test_independently_valid_pairs_must_match_and_not_overlap(self):
        for change in ({'kernel': 'b'*64}, {'session': 'b'*64}, {'scenario': 'b'*64},
                       {'offset': -100}, {'offset': 2000}):
            for i in range(4):
                self.window(i, **change)
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.run_report()

    def test_reversed_roles_and_incomplete_evidence_do_not_pass(self):
        self.files[:2] = reversed(self.files[:2])
        with self.assertRaises(ValueError):
            self.run_report()
        self.files[:2] = reversed(self.files[:2])
        (self.root / 'new2-cold.jsonl').write_text('{"failed":"TimeoutError"}\n')
        with self.assertRaises(ValueError):
            self.run_report()
