import unittest

from baseline import confirmed, handoff, summarize


def sample(route, start, end):
    return {'route': route, 'start': start, 'end': end}


def measure(*samples):
    result = handoff([sample('A', 0, 1), *samples], 10, 20, 2_000_000_010)
    return dict(result, survived=True, bypass=0, rejected=0)


class Measurement(unittest.TestCase):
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
                       {'control_error': 'TimeoutError'}, {'resource_error': 'OSError'}):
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
