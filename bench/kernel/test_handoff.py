from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import platform
import socket
import struct
import subprocess
import tempfile
import time
import tomllib
import unittest
from unittest.mock import patch

from baseline import config, handoff, PERIOD, replace, tick
from desktop_handoff import drive, main as desktop_main
import gui_report
from handoff import failed, measure
from handoff_report import check, report
from loopback import TIMEOUT, receiver
from test_managed import HEALTH_RULE, MANIFEST, SECRET, ports, run, unpack


class Driver(unittest.TestCase):
    def test_old_receiver_outlives_the_entire_apply_observation(self):
        client, server = socket.socketpair()
        identity = dict(scenario='a', session='b', build='c', hz=100)

        def sample(proxy, destination, action):
            action('prepare')
            self.assertEqual(client.gettimeout(), 10)
            action('apply')
            self.assertEqual(client.gettimeout(), 45)
            old = next(call for call in listen.call_args_list if call.args[0] == b'A')
            self.assertGreater(old.kwargs['idle_timeout'], client.gettimeout() + TIMEOUT)
            return dict(requests=[], failures=1)

        with client, server, patch('handoff.receiver', wraps=receiver) as listen, \
                patch('handoff.snapshot', return_value=(identity, 1)), patch('handoff.observe', sample):
            server.sendall(struct.pack('!HHH', *ports(3)) + b'PA')
            drive(client, None, None)

    def test_disconnect_after_sampling_keeps_request_evidence(self):
        client, server = socket.socketpair()
        with client, server, patch('desktop_handoff.measure', return_value={'requests': [1]}):
            server.sendall(struct.pack('!HHH', 1, 2, 3))
            server.close()
            self.assertEqual(drive(client, None, None), {'requests': [1], 'driver_error': 'Disconnected'})

    def test_rejects_missing_or_duplicate_ports_before_sampling(self):
        for endpoints in [(1, 2, 1), (0, 2, 3)]:
            client, server = socket.socketpair()
            with client, server, self.assertRaises(ValueError):
                server.sendall(struct.pack('!HHH', *endpoints))
                drive(client, None, None)

    def test_apply_requires_prepared_ack_and_finish_follows_measurement(self):
        def sample(root, mixed, a, b, scenario, action):
            self.assertEqual((mixed, a, b), (1, 2, 3))
            action('prepare')
            action('apply')
            return {'survived': True}

        for reply in (b'PA', b'AP'):
            client, server = socket.socketpair()
            with client, server, patch('desktop_handoff.measure', sample):
                server.sendall(struct.pack('!HHH', 1, 2, 3) + reply)
                if reply == b'PA':
                    row = drive(client, None, None)
                    self.assertTrue(failed(dict(row, driver_error='TestFailed')))
                    sent = b'PAF'
                else:
                    with self.assertRaises(ValueError):
                        drive(client, None, None)
                    sent = b'P'
                self.assertEqual(server.recv(4), sent)


class Batch(unittest.TestCase):
    def trial(self, index, lost=False):
        start = index * 10 * PERIOD
        sent = start + 3 * PERIOD
        identity = dict(session='a'*64, build='b'*64, scenario='c'*64, hz=100)
        usage = dict(members=2, pss_kib=50, rss_kib=100, cpu_ticks=1)
        requests = []
        for i, route in enumerate(('A', 'A', 'failed' if lost else 'B', 'B', 'B'), 1):
            due = start + i * PERIOD
            requests.append(dict(due=due, start=due + 1, end=due + 1000, route=route,
                                 failure='TimeoutError' if route == 'failed' else None))
        return dict(handoff(requests, sent, sent + 1000, sent + 10_000_000_000),
                    before=dict(identity, kernel='d'*64, usage=dict(usage, at_ns=start)),
                    after=dict(identity, kernel='e'*64, usage=dict(usage, at_ns=start + 7 * PERIOD)),
                    begin=start + PERIOD + 1000, prepared=sent - PERIOD + 1000, stopped=start + 6 * PERIOD,
                    prepare_ms=20, ack_ms=0.001, old_connections=3, new_connections=3-int(lost),
                    timeouts=int(lost), bypass=0, rejected=0, survived=not lost, preparation_failures=0)

    def test_gui_comparison_keeps_failed_handoffs_without_ranking(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        apps = []
        for i, name in enumerate(('zephyr', 'clash-verge-rev')):
            folder = root / name
            folder.mkdir()
            apps.append((name, '1.0', name, folder))
            for j in range(1, 31):
                row = self.trial(i * 30 + j, lost=i == 1 and j == 30)
                for endpoint in ('before', 'after'):
                    row[endpoint]['build'] = 'bf'[i]*64
                (folder / f'{j:02}.json').write_text(json.dumps(row))
        pins = {'scenario': 'c', 'old': 'd', 'new': 'e', 'zephyr': 'b', 'clash-verge-rev': 'f'}
        with patch('gui_report.digest', side_effect=lambda path: pins[str(path)]*64):
            result = gui_report.report('handoff', 'scenario', 'old', apps, 'new')
            self.assertEqual((result['status'], result['comparison']), ('failed', None))
            self.assertEqual(result['measured']['clash-verge-rev']['summary']['lost_flows'], 1)
            with self.assertRaises(ValueError):
                gui_report.report('handoff', 'scenario', 'new', apps, 'old')

    def test_survival_and_timeouts_are_separate_from_success_timings(self):
        data = report([self.trial(i, i > 28) for i in range(1, 31)], linux_unprivileged=True)
        self.assertEqual((data['survived'], data['failed_rounds'], data['timeouts']), (28, 2, 2))
        self.assertEqual(data['all']['gap_ms']['p95'], 40)
        self.assertEqual(data['success']['gap_ms']['p95'], 20)
        self.assertEqual((data['lost_flows'], data['requests'], data['sampling_errors']), (2, 150, 0))
        self.assertEqual((data['endpoint_rss_max_kib'], data['endpoint_pss_max_kib']), (100, 50))
        self.assertFalse(data['linux_unprivileged']['passed'])

    def test_host_must_be_distinct_from_each_listener_for_budget_only(self):
        rows = [self.trial(i) for i in range(1, 31)]
        for row in rows:
            row['after']['kernel'] = row['before']['kernel']
        self.assertTrue(report(rows, linux_unprivileged=True)['linux_unprivileged']['passed'])
        for stages in [('before',), ('after',), ('before', 'after')]:
            rows = [self.trial(i) for i in range(1, 31)]
            for row in rows:
                for stage in stages:
                    row[stage]['kernel'] = row[stage]['build']
                    row[stage]['usage']['members'] = 1
            self.assertEqual(report(rows)['failed_rounds'], 0)
            with self.assertRaises(ValueError):
                report(rows, linux_unprivileged=True)

    def test_first_response_target_is_independent_of_gap_and_inclusive(self):
        def slow(index, extra):
            row = self.trial(index * 10)
            sent = row['sent']
            requests = row['requests'][:2]
            for i in range(53):
                due = sent + i * PERIOD
                requests.append(dict(due=due, start=due, end=due + extra,
                                     route='A' if i < 50 else 'B', failure=None))
            ack = sent + 50 * PERIOD
            row.update(handoff(requests, sent, ack, row['deadline']), ack_ms=1000,
                       stopped=ack + 3 * PERIOD, old_connections=53)
            row['after']['usage']['at_ns'] = row['stopped'] + PERIOD
            return row

        rows = [slow(i, int(i == 30)) for i in range(1, 31)]
        self.assertNotIn('linux_unprivileged', report(rows))
        self.assertTrue(report(rows, linux_unprivileged=True)['linux_unprivileged']['passed'])
        rows[-2] = slow(29, 1)
        result = report(rows, linux_unprivileged=True)
        self.assertEqual(result['failed_rounds'], 0)
        self.assertEqual(result['all']['gap_ms']['p95'], 20)
        self.assertFalse(result['linux_unprivileged']['passed'])
        self.assertEqual(result['linux_unprivileged']['exceeded'], ['reload_ms'])

    def test_driver_failure_preserves_the_row_but_invalidates_the_batch(self):
        rows = [self.trial(i) for i in range(1, 31)]
        with patch.dict(os.environ, ZEPHYR_RELEASE_DIR='.'), patch('desktop_handoff.pinned'), \
                patch('sys.argv', ['bench', __file__, '--scenario', __file__, '--source', 'xray']):
            for error in ('TestFailed', 'ExitTimeout'):
                output = io.StringIO()
                with self.subTest(error=error), patch('desktop_handoff.subprocess.Popen') as spawn, \
                        patch('desktop_handoff.drive', return_value=dict(rows[-1])), \
                        patch('desktop_handoff.os.killpg') as terminate, redirect_stdout(output):
                    process = spawn.return_value.__enter__.return_value
                    process.pid = 123
                    if error == 'ExitTimeout':
                        process.wait.side_effect = subprocess.TimeoutExpired('private', 15)
                        process.poll.return_value = None
                    else:
                        process.wait.return_value = 1
                        process.poll.return_value = 1
                    self.assertEqual(desktop_main(), 2)
                    self.assertEqual(terminate.called, error == 'ExitTimeout')
                    last = json.loads(output.getvalue())
                    self.assertEqual(last, dict(rows[-1], driver_error=error))
                    with self.assertRaisesRegex(ValueError, 'driver'):
                        report([*rows[:-1], last])

    def test_cannot_truncate_the_window_before_preparation(self):
        row = self.trial(1)
        row['requests'].pop(0)
        row['old_connections'] -= 1
        with self.assertRaisesRegex(ValueError, 'sampling error'):
            check(row)

    def test_queued_tick_cannot_prove_preparation_continuity(self):
        rows = [self.trial(i) for i in range(1, 31)]
        row = rows[-1]
        row['requests'][1].update(start=row['prepared'], end=row['prepared'] + 1)
        row.update(handoff(row['requests'], row['sent'], row['acknowledged'], row['deadline']))
        with self.assertRaisesRegex(ValueError, 'sampling error'):
            check(row)
        row['sampling_error'] = 'MissingPreparationSample'
        data = report(rows, linux_unprivileged=True)
        self.assertEqual(data['preparation']['rounds_without_starts'], 1)
        self.assertFalse(data['linux_unprivileged']['passed'])
        del row['sampling_error']
        row.update(prepared=row['begin'], prepare_ms=0)
        check(row)

    def test_preparation_in_flight_at_apply_is_counted_separately(self):
        rows = [self.trial(i) for i in range(1, 31)]
        rows[0]['requests'][1]['end'] = rows[0]['sent']
        row = rows[1]
        row['requests'][1].update(end=row['acknowledged'] + 1, route='failed', failure='TimeoutError')
        for trial in rows[:2]:
            trial.update(handoff(trial['requests'], trial['sent'], trial['acknowledged'], trial['deadline']))
        row.update(old_connections=2, timeouts=1)
        data = report(rows)
        self.assertEqual(data['preparation'], dict(started=30, rounds_without_starts=0,
                                                   pending_at_apply=2, pending_failed=1))
        self.assertEqual((data['preparation_failures'], data['failures'], data['failed_rounds']), (0, 1, 1))

    def late_trial(self, index, *, delayed_route):
        row = self.trial(index)
        ack = row['deadline'] + 1
        last = row['requests'][-1]
        for i in range(500):
            offset = (i + 1) * PERIOD
            row['requests'].append(dict(last, due=last['due'] + offset, start=last['start'] + offset,
                                        end=last['end'] + offset))
        if delayed_route:
            del row['gap_ms'], row['reload_ms']
            for request in row['requests'][2:-3]:
                request['route'] = 'A'
            row['old_connections'] += 500
        else:
            row['new_connections'] += 500
        row.update(handoff(row['requests'], row['sent'], ack, row['deadline']),
                   stopped=row['stopped'] + offset, ack_ms=(ack - row['sent']) / 1e6)
        row['after']['usage']['at_ns'] += offset
        return row

    def test_late_confirmation_cannot_pass_even_if_both_routes_worked(self):
        row = self.late_trial(1, delayed_route=False)
        with self.assertRaisesRegex(ValueError, 'sampling error'):
            check(row)
        row['sampling_error'] = 'LateAck'
        check(row)
        self.assertTrue(failed(row))
        self.assertNotIn('late_reload_ms', row)

    def test_late_service_is_measured_separately_from_late_confirmation(self):
        row = self.late_trial(30, delayed_route=True)
        row['sampling_error'] = 'LateAck'
        data = report([self.trial(i) for i in range(1, 30)] + [row])
        self.assertEqual((data['failed_rounds'], data['reload_timeouts'], data['late_responses'],
                          data['late_acks']), (1, 1, 1, 1))
        self.assertEqual(data['all']['late_gap_ms']['p95'], 20)
        self.assertEqual(data['all']['late_reload_ms']['p50'], 10000.001)
        self.assertIsNone(data['success']['late_gap_ms'])
        for field in ('gap_ms', 'late_gap_ms', 'late_reload_ms'):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'timings'):
                check(dict(row, **{field: 0}))

    def test_receiver_evidence_required_even_on_loss_or_bypass(self):
        row = self.trial(1, lost=True)
        check(dict(row, new_connections=row['new_connections'] + 1))
        for key in ('old_connections', 'new_connections'):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, 'receiver'):
                check(dict(row, **{key: 0}))
        row = self.trial(1)
        row['requests'][1]['route'] = 'D'
        row.update(handoff(row['requests'], row['sent'], row['acknowledged'], row['deadline']),
                   old_connections=2, preparation_failures=1)
        with self.assertRaisesRegex(ValueError, 'receiver'):
            check(row)
        check(dict(row, bypass=1))

    def test_short_repeated_mismatched_and_edited_trials_are_invalid(self):
        rows = [self.trial(i) for i in range(1, 30)]
        with self.assertRaises(ValueError):
            report(rows)
        for field, value in [('gap_ms', 0), ('failures', True), ('new_connections', 4),
                             ('timeouts', 1), ('before', rows[-1]['before'])]:
            with self.subTest(field=field):
                edited = dict(self.trial(30), **{field: value})
                with self.assertRaises(ValueError):
                    report([*rows, edited])
        trial = self.trial(30)
        trial['after']['kernel'] = 'f'*64
        with self.assertRaises(ValueError):
            report([*rows, trial])
        with self.assertRaises(ValueError):
            report([*rows, rows[-1]])


@unittest.skipUnless(os.environ.get('ZEPHYR_RELEASE_DIR'), 'requires pinned Linux archive')
class Handoff(unittest.TestCase):
    def test_pinned_handoff_observes_preparation_and_primary_flow(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            binary = home / 'mihomo'
            pin = tomllib.loads(MANIFEST.read_text())['mihomo']
            asset = pin['assets']['linux-' + platform.machine()]
            unpack(Path(os.environ['ZEPHYR_RELEASE_DIR']) / asset['name'].format(ver=pin['version']),
                   asset, binary)
            mixed, control, old, new = ports(4)
            settings = json.loads(config(mixed, control, SECRET, [], 'A'))
            settings['mixed-port'] = settings.pop('socks-port')
            settings['proxies'] = [dict(name=name, type='socks5', server='127.0.0.1', port=port)
                                   for name, port in [('A', old), ('B', new)]]

            def payload(target):
                return json.dumps(dict(settings, rules=[HEALTH_RULE, 'MATCH,' + target]))

            scenario = home / 'config.yaml'
            scenario.write_text(payload('A'))
            for during in ('A', 'B', 'DIRECT', 'cancel'):
                def action(stage):
                    if stage == 'prepare':
                        if during == 'cancel':
                            raise OSError('private driver details')
                        if during != 'A':
                            replace(control, SECRET, payload(during), True)
                        time.sleep(0.16)
                    else:
                        replace(control, SECRET, payload('B'), True)

                with self.subTest(during=during), run(home, [binary, '-d', '.', '-f', 'config.yaml'],
                                                       control, mixed) as process:
                    def delayed(*args):
                        time.sleep(0.2)
                        tick(*args)

                    with patch('handoff.tick', delayed if during == 'A' else tick):
                        row = measure(Path('/proc') / str(process.pid), mixed, old, new, scenario, action)
                    self.assertLessEqual(row['requests'][0]['end'], row['begin'])
                    self.assertTrue(row['survived'])
                    self.assertNotIn('ownership_error', row)
                    if during == 'cancel':
                        self.assertEqual(row['failed'], 'OSError')
                        self.assertEqual(row['stage'], 'prepare')
                        self.assertTrue(failed(row))
                        self.assertTrue(row['requests'])
                        self.assertEqual((row['failures'], row['bypass'], row['new_connections']), (0, 0, 0))
                        self.assertNotIn('private', json.dumps(row))
                        continue
                    check(row)
                    self.assertGreaterEqual(row['prepare_ms'], 160)
                    self.assertIn('gap_ms', row)
                    self.assertGreater(row['new_connections'], 0)
                    self.assertEqual(row['bypass'] > 0, during == 'DIRECT')
                    self.assertEqual(row['preparation_failures'] > 0, during != 'A')
                    # Bare reloads can drop an in-flight request. This checks
                    # the observer, not the performance of this kernel build.
                    errors = sum(r['route'] not in ('A', 'B')
                                 or (r['end'] < row['sent'] and r['route'] != 'A')
                                 or (r['start'] >= row['acknowledged'] and r['route'] != 'B')
                                 for r in row['requests'])
                    self.assertEqual(row['failures'], errors)
                    if errors or during != 'A':
                        self.assertTrue(failed(row))
