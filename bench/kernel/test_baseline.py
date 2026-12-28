import unittest

from baseline import PERIOD, confirmed, coverage, handoff, summarize


def sample(route, start, end):
    return {'route': route, 'start': start, 'end': end}


def measure(*samples):
    result = handoff([sample('A', 0, 1), *samples], 10, 20, 2_000_000_010)
    return dict(result, survived=True, bypass=0, rejected=0)


class Measurement(unittest.TestCase):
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
        self.assertEqual(summarize([late])['reload_timeouts'], 1)
        self.assertEqual(summarize([late])['failed_rounds'], 1)

    def test_timeout_retains_every_request(self):
        row = measure(*(sample('failed', i, i + 1) for i in range(30, 35)))
        self.assertEqual(row['error'], 'ReloadTimeout')
        self.assertEqual(len(row['requests']), 6)
        self.assertEqual(row['failures'], 5)
        totals = summarize([row])
        self.assertEqual(totals['survived'], 1)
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
