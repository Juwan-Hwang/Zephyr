import io
import json
import subprocess
import unittest
from unittest.mock import patch

from supervised import MODE, MULTI_UA, SLOTS, metrics, pins, public_sample, replay, report, summarize, timed_sample, trial


BUILDS = pins('aarch64')


def sample(slots):
    row = {'primary': BUILDS[0].copy(), 'helper': None, 'mode': MODE, 'slots': slots,
           'helpers_before': 0, 'native_first_us': 42}
    if slots:
        row.update(helper=BUILDS[1].copy(), helpers_reclaimed=0, idle_rss_kib=65_536, release_ms=61_000,
                   traffic={'reclaimed': True, 'native_survived': True, 'cold_spawn_us': 500_000,
                            'cold_native_requests': 27, 'fault_native_requests': 53, 'fault_us': 1_020_000,
                            'reactivation_us': 240_001, 'reactivation_native_requests': 14,
                            'first_request_us': 505_010, 'cold_pair_ms': 506, 'recovery_ms': 999, 'warm_us': 17},
                   paired={'ticks_per_second': 100, 'warm_pairs_ns': [[51, 1_000_051]] * 30,
                           'primary_peak_kib': 9000, 'primary_pss_kib': 8192, 'helper_peak_kib': 65_536,
                           'helper_pss_kib': 8192, 'native': {'bytes': 2**27, 'cpu_ticks': 10, 'elapsed_ns': 90},
                           'assisted': {'bytes': 2**27, 'cpu_ticks': 12, 'elapsed_ns': 100}})
    return row


class SupervisorReport(unittest.TestCase):
    def setUp(self):
        self.samples = {(slots, i): sample(slots) for i in range(30) for slots in SLOTS}

    def test_naive_can_report_absolute_costs_but_never_http_bridge_deltas(self):
        for row in self.samples.values():
            row['mode'] = MULTI_UA
        summary = summarize(self.samples, 30, BUILDS, MULTI_UA)
        self.assertEqual(summary['mode'], MULTI_UA)
        self.assertFalse(summary['default_on'])
        self.assertTrue(all(not g['failed_or_missing'] and not g['within_measured_budgets']
                            for g in summary['groups']))
        with patch('builtins.print'):
            self.assertEqual(report(summary), 2)
        costs = summary['groups'][3]['metrics']
        self.assertEqual(costs['warm_assisted_ns']['p95'], 1_000_051)
        self.assertEqual(costs['native_cpu_seconds_per_gib']['p50'], 0.8)
        self.assertFalse({'warm_added_ns', 'throughput_loss_pct', 'cpu_increase_pct'} & costs.keys())
        for index in (0, 1):
            row = self.samples[10, index]
            row['traffic']['cold_spawn_us'] += 1
        group = summarize(self.samples, 30, BUILDS, MULTI_UA)['groups'][2]
        self.assertEqual(group['exceeded'], ['cold_spawn_us'])
        row['paired']['warm_pairs_ns'][0][0] = False
        self.assertEqual(public_sample(row, 10, BUILDS, MULTI_UA), {'failure': 'invalid sample'})

    def test_selection_budget_includes_resolution_and_rejects_queue_only_samples(self):
        for row in self.samples.values():
            row['mode'] = MULTI_UA
            if row['slots']:
                row['traffic'].update(cold_spawn_us=530_000, first_request_us=545_000,
                                      cold_pair_ms=546, cold_native_requests=29)
        groups = summarize(self.samples, 30, BUILDS, MULTI_UA)['groups']
        for group in groups[1:]:
            self.assertEqual(group['exceeded'], ['cold_spawn_us'])
            self.assertEqual(group['metrics']['first_request_us']['p95'], 545_000)
        old = dict(self.samples[1, 0], mode='linux-ordinary-multi-ua-select-naive-tcp4')
        self.assertEqual(public_sample(old, 1, BUILDS, MULTI_UA), {'failure': 'invalid sample'})

    def test_replay_rejects_queued_requests_and_short_windows(self):
        for mode, previous in [(MODE, 'linux-ordinary-rule-tcp4-v3'),
                               (MULTI_UA, 'linux-ordinary-multi-ua-select-naive-tcp4-v4')]:
            row = dict(sample(1), mode=previous)
            self.assertEqual(public_sample(row, 1, BUILDS, mode), {'failure': 'invalid sample'})
            row['mode'] = mode
            row['traffic']['cold_native_requests'] -= 1
            self.assertEqual(public_sample(row, 1, BUILDS, mode), {'failure': 'invalid sample'})

    def test_fault_window_covers_rejections_as_well_as_recovery(self):
        for change in [dict(fault_native_requests=52), dict(fault_us=998_999)]:
            row = sample(1)
            row['traffic'].update(change)
            self.assertEqual(public_sample(row, 1, BUILDS), {'failure': 'invalid sample'})

    def test_replay_requires_one_protocol_even_for_identical_answers(self):
        identity = dict(runner_sha256='a'*64, arch='aarch64', os='linux', rounds=1, pins=BUILDS, mode=MULTI_UA)
        rows = [dict(round=0, slots=n, start_ns=i*130_000_000_000+1, end_ns=(i+1)*130_000_000_000,
                     result=dict(sample(n), mode=MULTI_UA)) for i, n in enumerate(SLOTS)]
        summary = summarize({(r['slots'], 0): r['result'] for r in rows}, 1, BUILDS, MULTI_UA)

        def raw():
            return io.BytesIO(b''.join(json.dumps(r).encode() + b'\n' for r in [identity, *rows, summary]))

        self.assertEqual(replay(raw(), identity), summary)
        with self.assertRaises(ValueError):
            replay(raw(), dict(identity, mode=MODE))
        for record in rows:
            record['result']['mode'] = MODE
            with self.assertRaises(ValueError):
                replay(raw(), identity)
            record['result']['mode'] = MULTI_UA

    @patch('supervised.subprocess.run')
    def test_naive_uses_the_selector_fixture_and_requested_size(self, run):
        payload = dict(sample(100), mode=MULTI_UA)
        raw = b'B16_SAMPLE ' + json.dumps(payload).encode() + b'\n'
        run.return_value = subprocess.CompletedProcess([], 0, raw, b'')
        self.assertEqual(trial('fixture', 100, MULTI_UA), payload)
        self.assertIn('official_supervised_multi_ua', run.call_args.args[0])
        self.assertEqual(run.call_args.kwargs['env']['ZEPHYR_BRIDGE_SLOTS'], '100')

    def test_replay_verifies_sequence_duration_identity_and_summary(self):
        identity = dict(runner_sha256='a'*64, arch='aarch64', os='linux', rounds=1, pins=BUILDS, mode=MODE)
        self.samples[10, 0] = {'failure': 'timeout'}
        rows = [dict(round=0, slots=n, start_ns=i*130_000_000_000+1, end_ns=(i+1)*130_000_000_000,
                     result=self.samples[n, 0]) for i, n in enumerate(SLOTS)]
        summary = summarize(self.samples, 1, BUILDS)

        def encode(records):
            return b''.join(json.dumps(row).encode() + b'\n' for row in records)

        records = [identity, *rows, summary]
        raw = encode(records)
        self.assertEqual(replay(io.BytesIO(raw), identity), summary)
        for invalid in [raw[:-1], raw + b'{}\n', encode(records[:-1]),
                        raw.replace(b'"round": 0', b'"round": 1, "round": 0', 1),
                        encode([dict(identity, runner_sha256='b'*64), *records[1:]]),
                        encode([identity, rows[0], *records[1:]]),
                        encode([identity, dict(rows[0], end_ns=2), *records[2:]]),
                        encode([identity, rows[0], dict(rows[1], end_ns=253_000_000_001), *records[3:]]),
                        encode([identity, rows[0], dict(rows[1], start_ns=1), *records[3:]]),
                        encode([identity, rows[0], dict(rows[1], end_ns=135_000_000_000), *records[3:]]),
                        encode([*records[:-1], dict(summary, default_on=0)]),
                        encode([*records[:-1], dict(summary, groups=[])])]:
            with self.assertRaises(ValueError):
                replay(io.BytesIO(invalid), identity)

    def test_serial_work_fits_without_double_counting_concurrent_demand(self):
        for slots, minimum in [(0, 42_000), (1, 124_796_063_250)]:
            row = sample(slots)
            self.assertEqual(timed_sample(row, slots, BUILDS, minimum), row)
            self.assertEqual(timed_sample(row, slots, BUILDS, minimum - 1), {'failure': 'invalid sample'})
        row = sample(10)
        row['traffic']['first_request_us'] = 506_001
        self.assertEqual(timed_sample(row, 10, BUILDS, 124_796_064_250), row)
        self.assertEqual(timed_sample(row, 10, BUILDS, 124_796_064_249), {'failure': 'invalid sample'})
        self.assertEqual(timed_sample({'failure': 'timeout'}, 10, BUILDS, 1), {'failure': 'timeout'})

    def test_exact_limits_only_pass_the_measured_subset(self):
        result = summarize(self.samples, 30, BUILDS)
        self.assertFalse(result['default_on'])
        self.assertTrue(all(g['within_measured_budgets'] for g in result['groups']))
        self.assertEqual(result['groups'][1]['metrics']['first_request_us']['p95'], 505_010)
        self.assertEqual(result['groups'][1]['metrics']['native_cpu_seconds_per_gib']['p50'], 0.8)
        self.assertFalse(any(g['within_measured_budgets'] for g in summarize(self.samples, 29, BUILDS)['groups']))

    def test_missing_failure_and_mismatch_cannot_disappear(self):
        del self.samples[0, 3]
        self.samples[1, 2] = {'failure': 'timeout'}
        self.samples[10, 5]['helper']['archive_sha256'] = '1' * 64
        self.samples[100, 1]['mode'] = 'other'
        self.samples[100, 2]['helpers_before'] = 1
        self.samples[100, 3]['traffic']['native_survived'] = False
        self.samples[100, 4]['paired']['native']['cpu_ticks'] = 0
        result = summarize(self.samples, 30, BUILDS)
        self.assertEqual([g['failed_or_missing'] for g in result['groups']], [1, 1, 1, 4])
        self.assertEqual(result['groups'][0]['failure_counts'], {'missing': 1})
        self.assertEqual(result['groups'][1]['failure_counts'], {'timeout': 1})
        self.assertFalse(any(g['within_measured_budgets'] for g in result['groups']))

    def test_public_output_only_contains_checked_measurements_and_failure_categories(self):
        row = sample(10)
        row['primary']['version'] = {'raw': 'secret'}
        self.assertEqual(public_sample(row, 10, BUILDS), sample(10))
        for section in (row, row['traffic'], row['paired'], row['paired']['native']):
            section['debug'] = 'secret'
            self.assertEqual(public_sample(row, 10, BUILDS), {'failure': 'invalid sample'})
            del section['debug']
        for i, reason in enumerate(('first helper request', 'recovery request', 'secret')):
            self.samples[10, i] = {'failure': reason, 'stderr': 'secret'}
        group = summarize(self.samples, 30, BUILDS)['groups'][2]
        self.assertEqual(group['failure_counts'], {
            'first helper request': 1, 'recovery request': 1, 'invalid sample': 1})
        self.assertNotIn('secret', str(group))

    def test_no_budget_can_be_hidden_by_other_slot_counts(self):
        for i in (2, 3):
            row = self.samples[10, i]
            row['idle_rss_kib'] += 1
            row['traffic']['cold_spawn_us'] += 1
            row['paired']['warm_pairs_ns'] = [[51, 1_000_052]] * 30
            row['paired']['assisted']['elapsed_ns'] += 1
            row['paired']['assisted']['cpu_ticks'] += 1
        group = summarize(self.samples, 30, BUILDS)['groups'][2]
        self.assertEqual(len(group['exceeded']), 5)
        self.assertFalse(group['within_measured_budgets'])

    def test_malformed_samples_are_not_zero_cost(self):
        for phase, insufficient in [('cold', 25), ('reactivation', 12), ('fault', 49)]:
            for count in [True, 0, 1, insufficient, 50.0]:
                row = sample(1)
                row['traffic'][phase + '_native_requests'] = count
                with self.assertRaises(ValueError):
                    metrics(row, 1, BUILDS)
        for key, value in [('helpers_reclaimed', False), ('idle_rss_kib', 0), ('release_ms', 59_999)]:
            row = sample(1)
            row[key] = value
            with self.assertRaises(ValueError):
                metrics(row, 1, BUILDS)

    @patch('supervised.subprocess.run')
    def test_live_records_cannot_hide_duplicate_measurements_before_replay(self, run):
        payload = json.dumps(sample(1)).encode()
        for invalid in [payload.replace(b'"helpers_before": 0', b'"helpers_before": 1, "helpers_before": 0'),
                        payload.replace(b'"cpu_ticks": 12', b'"cpu_ticks": 77, "cpu_ticks": 12'),
                        b'[' * 2000 + b']' * 2000, b' ' * 65536 + payload]:
            run.return_value = subprocess.CompletedProcess([], 0, b'B16_SAMPLE ' + invalid + b'\n', b'')
            self.assertEqual(trial('fixture', 1), {'failure': 'invalid sample'})
        run.return_value = subprocess.CompletedProcess([], 0, b'test fixture ... B16_SAMPLE ' + payload + b'\n', b'')
        self.assertEqual(trial('fixture', 1), sample(1))

    @patch('supervised.subprocess.run')
    def test_sampling_gaps_fail_the_round_without_publishing_diagnostics(self, run):
        for i, marker in enumerate((b'no CONNECT in 20 ms window at +500000 ns', b'missing CONNECT write',
                                    b'initial CONNECT not sent', b'no sampling window')):
            diagnostic = b'Error: Custom { kind: Other, error: "' + marker + b'" }\nsecret'
            streams = (b'B16_SAMPLE {}', diagnostic)
            run.return_value = subprocess.CompletedProcess([], 101, *(streams if i % 2 else streams[::-1]))
            row = trial('fixture', 100, MULTI_UA)
            self.assertEqual(row, {'failure': 'sampling gap'})
            self.samples[100, i] = timed_sample(row, 100, BUILDS, 1, MULTI_UA)
        run.return_value = subprocess.CompletedProcess([], 101, b'', b'UnexpectedEof: secret')
        self.samples[100, 4] = trial('fixture', 100, MULTI_UA)
        group = summarize(self.samples, 5, BUILDS, MULTI_UA)['groups'][3]
        self.assertEqual(group['failure_counts'], {'sampling gap': 4, 'fixture': 1})
        self.assertEqual(group['failed_or_missing'], 5)
        self.assertEqual(group['metrics'], {})
        self.assertFalse(group['within_measured_budgets'])

    @patch('supervised.subprocess.run')
    def test_failure_discards_partial_records_and_sensitive_output(self, run):
        run.return_value = subprocess.CompletedProcess([], 101, b'B16_SAMPLE {}', b'first helper request: secret')
        self.assertEqual(trial('fixture', 10), {'failure': 'first helper request'})
        run.side_effect = subprocess.TimeoutExpired([], 360)
        self.assertEqual(trial('fixture', 10), {'failure': 'timeout'})
