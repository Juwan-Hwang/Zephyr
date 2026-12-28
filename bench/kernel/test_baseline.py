import unittest
from unittest.mock import Mock, patch

from baseline import COLD_LIMIT_NS, PERIOD, cold_start, confirmed, coverage, handoff, resources, summarize


def sample(route, start, end):
    return {'route': route, 'start': start, 'end': end}


def measure(*samples):
    result = handoff([sample('A', 0, 1), *samples], 10, 20, 2_000_000_010)
    return dict(result, survived=True, bypass=0, rejected=0)


class Measurement(unittest.TestCase):
    @patch('baseline.clock', return_value=0)
    @patch('baseline.sample')
    def test_cold_deadline_covers_the_response_not_just_dispatch(self, probe, _clock):
        process = Mock()
        process.poll.return_value = None
        probe.return_value = sample('A', 0, COLD_LIMIT_NS)
        self.assertEqual(cold_start(process, 1, 2, 0), (probe.return_value, 1))
        probe.return_value = sample('A', 0, COLD_LIMIT_NS + 1)
        with self.assertRaises(TimeoutError):
            cold_start(process, 1, 2, 0)

    @patch('baseline.Path.read_text')
    def test_missing_or_ambiguous_memory_is_not_a_complete_sample(self, read):
        stat = '123 (example) ' + '0 ' * 13
        peak = 'VmHWM: 20 kB'
        read.side_effect = [stat, peak, 'Pss: 8 kB']
        self.assertEqual(resources(123), {'cpu_ms': 0, 'VmHWM_KiB': 20, 'Pss_KiB': 8})
        for invalid in ('', 'Pss: 0 kB', 'Pss: 9 MB', 'Pss: 1 kB\nPss: 2 kB'):
            read.side_effect = [stat, peak, invalid]
            with self.assertRaises(ValueError):
                resources(123)

    def test_window_must_cover_both_sides_without_backlog(self):
        rows = [dict(sample(route, i * PERIOD + 1, i * PERIOD + 2), due=i * PERIOD)
                for i, route in enumerate('AABB')]

        def check(items, stop=4 * PERIOD):
            return coverage(items, PERIOD, 3 * PERIOD, stop)

        self.assertIsNone(check(rows))
        self.assertEqual(check(rows[1:]), 'IncompleteWindow')
        self.assertEqual(check(rows[:-1]), 'IncompleteWindow')
        self.assertEqual(check(rows[:-1], 3 * PERIOD), 'MissingAfterSample')
        self.assertEqual(check(rows[:1] + rows[2:]), 'MissingTick')
        rows[1].update(start=2 * PERIOD, end=2 * PERIOD + 1)
        self.assertEqual(check(rows), 'LateTick')

    def test_inflight_old_reply_alone_is_not_a_before_sample(self):
        result = handoff([sample('A', 8, 11), sample('B', 12, 13)], 10, 12, 14)
        self.assertEqual(result['error'], 'MissingBeforeSample')

    def test_only_timely_success_counts(self):
        self.assertTrue(confirmed(sample('B', 10, 25), 10, 25))
        self.assertFalse(confirmed(sample('B', 9, 24), 10, 25))
        self.assertFalse(confirmed(sample('B', 10, 26), 10, 25))
        late = measure(sample('B', 20, 2_000_000_011))
        self.assertNotIn('reload_ms', late)
        self.assertNotIn('gap_ms', late)
        self.assertEqual(late['late_reload_ms'], 2000.000001)
        self.assertEqual(late['late_gap_ms'], 2000.00001)
        totals = summarize([late])
        self.assertEqual((totals['reload_timeouts'], totals['late_responses'], totals['failed_rounds']),
                         (1, 1, 1))
        self.assertIsNone(totals['success']['late_gap_ms'])

    def test_timeout_retains_every_request(self):
        row = measure(*(sample('failed', i, i + 1) for i in range(30, 35)))
        self.assertEqual(row['error'], 'ReloadTimeout')
        self.assertEqual(len(row['requests']), 6)
        self.assertEqual(row['failures'], 5)
        totals = summarize([row])
        self.assertEqual(totals['survived'], 1)
        self.assertEqual(totals['late_responses'], 0)
        self.assertIsNone(totals['success']['request_ms'])

    def test_failed_rounds_cannot_improve_or_inflate_success_quantiles(self):
        good = measure(sample('B', 10, 9_000_010))
        for change in ({'survived': False}, {'bypass': 1}, {'rejected': 1}, {'failures': 1},
                       {'control_error': 'TimeoutError'}, {'resource_error': 'OSError'},
                       {'sampling_error': 'LateTick'}):
            bad = measure(sample('B', 10, 1_234_000_010))
            bad.update(change)
            totals = summarize([good, bad])
            self.assertEqual(totals['all']['reload_ms']['p95'], 1234)
            self.assertEqual(totals['success']['reload_ms']['p95'], 9)
            self.assertIsNone(summarize([bad])['success']['reload_ms'])

    def test_wrong_route_after_ack_invalidates_round(self):
        row = measure(sample('B', 10, 19), sample('A', 20, 22))
        self.assertEqual(row['failures'], 1)
        self.assertFalse(row['requests'][-1]['ok'])
        self.assertIsNone(summarize([row])['success']['request_ms'])
