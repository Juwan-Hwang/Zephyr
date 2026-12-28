"""Verify bundled controller writes against actual existing and new flows."""
import contextlib
import http.client
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile
import threading
import time
import tomllib
import unittest
from unittest.mock import Mock, patch

from baseline import config
from loopback import HOST, TIMEOUT, receiver, request, tunnel
from test_managed import HEALTH_RULE, MANIFEST, SECRET, controller, ports, run, unpack


def change(port, method, path, body):
    with contextlib.closing(http.client.HTTPConnection(HOST, port, timeout=TIMEOUT)) as client:
        client.request(method, path, json.dumps(body), {
            'Authorization': 'Bearer ' + SECRET, 'Content-Type': 'application/json',
        })
        with client.getresponse() as response:
            if response.status != 204:
                raise ValueError(f'controller refused {method} with {response.status}')


def initial_routes_loaded(configs):
    # Match mihomo::initial_routes_loaded for a fresh v1.19.35 process only.
    # Proxies and rules are visible before OnRunning; reloads can retain old values.
    interval = configs.get('geo-update-interval')
    return (type(interval) is int and -(2**63) <= interval < 2**63 and interval != 0
            or configs.get('geo-auto-update') is True)


def wait_for_closed_routes(child, control, proxy, rules):
    deadline = time.monotonic() + 45
    while child.poll() is None and time.monotonic() < deadline:
        try:
            configs = controller(control, '/configs')
            ports_closed = [configs.get(key) for key in ('port', 'socks-port', 'mixed-port')]
            if any(type(port) is not int or port != 0 for port in ports_closed):
                raise AssertionError('unexpected open inbound before route verification')
            if (initial_routes_loaded(configs) and proxy in controller(control, '/proxies')['proxies']
                    and len(controller(control, '/rules')['rules']) == rules):
                return
        except OSError:
            pass
        time.sleep(.01)
    raise AssertionError('controller-only startup failed')


class InitialRoutes(unittest.TestCase):
    def test_visible_rules_do_not_authorize_early_opening(self):
        closed = {'port': 0, 'socks-port': 0, 'mixed-port': 0}
        intervals = iter([0, False, '24', 24])

        def read(_port, path):
            if path == '/configs':
                return {**closed, 'geo-update-interval': next(intervals)}
            return {'/proxies': {'proxies': {'A': {}}}, '/rules': {'rules': [{}, {}]}}[path]

        child = Mock()
        child.poll.return_value = None
        with patch(__name__ + '.controller', side_effect=read):
            wait_for_closed_routes(child, 1, 'A', 2)
        self.assertEqual(child.poll.call_count, 4)
        self.assertTrue(initial_routes_loaded({'geo-auto-update': True}))
        for key in closed:
            with patch(__name__ + '.controller', return_value={**closed, key: 1080}):
                with self.assertRaisesRegex(AssertionError, 'open inbound'):
                    wait_for_closed_routes(child, 1, 'A', 2)


@unittest.skipUnless(os.environ.get('ZEPHYR_RELEASE_DIR'), 'requires pinned Linux archive')
class Mode(unittest.TestCase):
    @unittest.skipUnless(os.environ.get('ZEPHYR_RENDER_FIXTURE'), 'requires the Rust renderer')
    def test_first_flow_after_nested_merge_rollback(self):
        with tempfile.TemporaryDirectory() as home, receiver(b'D') as direct, \
                receiver(b'A', direct.port) as proxy:
            binary = Path(home) / 'mihomo'
            pin = tomllib.loads(MANIFEST.read_text())['mihomo']
            asset = pin['assets']['linux-' + platform.machine()]
            archive = Path(os.environ['ZEPHYR_RELEASE_DIR']) / asset['name'].format(ver=pin['version'])
            unpack(archive, asset, binary)
            for first, second, expected, forbidden in [('A', 'DIRECT', 'A', direct),
                                                        ('DIRECT', 'A', 'D', proxy)]:
                mixed, control = ports(2)
                directory = Path(home) / first
                directory.mkdir()
                source = json.loads(config(mixed, control, SECRET, [proxy], first))
                source['mixed-port'] = source.pop('socks-port')
                del source['rules']
                text = ''.join(f'{k}: {json.dumps(v)}\n' for k, v in source.items())
                text += ('<<: [{<<: {rules: ' + json.dumps([HEALTH_RULE, 'MATCH,' + first]) +
                         '}}, {rules: ' + json.dumps([HEALTH_RULE, 'MATCH,' + second]) + '}]\n')
                (directory / 'config.yaml').write_text(text)
                subprocess.run([os.environ['ZEPHYR_RENDER_FIXTURE'], 'rollback', directory],
                               check=True, timeout=30)
                before = forbidden.connections
                with run(directory, [binary, '-d', '.', '-f', 'config.yaml'], control, mixed), \
                        tunnel(mixed, direct.port) as client:
                    self.assertEqual(request(client), expected)
                with subprocess.Popen([binary, '-d', '.', '-f', 'closed.yaml'], cwd=directory,
                                      env={}, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as child:
                    try:
                        wait_for_closed_routes(child, control, 'A', 2)
                        change(control, 'PATCH', '/configs', json.loads((directory / 'ports.json').read_text()))
                        with tunnel(mixed, direct.port) as client:
                            self.assertEqual(request(client), expected)
                    finally:
                        child.terminate()
                self.assertEqual(forbidden.connections, before)

    def test_rollback_first_flow_waits_for_verified_mode_and_choice(self):
        with tempfile.TemporaryDirectory() as home, receiver(b'D') as direct, \
                receiver(b'A', direct.port) as a, receiver(b'B', direct.port) as b:
            binary = Path(home) / 'mihomo'
            pin = tomllib.loads(MANIFEST.read_text())['mihomo']
            asset = pin['assets']['linux-' + platform.machine()]
            archive = Path(os.environ['ZEPHYR_RELEASE_DIR']) / asset['name'].format(ver=pin['version'])
            unpack(archive, asset, binary)
            for mode, group, target in [('rule', 'choice', 'B'), ('global', 'GLOBAL', 'A')]:
                mixed, control = ports(2)
                source = json.loads(config(mixed, control, SECRET, [a, b], 'choice'))
                source['mode'] = 'direct'
                source['socks-port'] = 0
                source['profile'] = {'store-selected': False}
                source['proxy-groups'] = [{'name': 'choice', 'type': 'select', 'proxies': ['DIRECT', 'A', 'B']}]
                path = Path(home) / 'closed.yaml'
                path.write_text(json.dumps(source))
                first = []
                stop = threading.Event()

                def first_flow():
                    while not stop.is_set():
                        try:
                            with tunnel(mixed, direct.port) as fresh:
                                first.append(request(fresh))
                            return
                        except ConnectionRefusedError:
                            stop.wait(.002)
                        except (OSError, EOFError, ValueError):
                            first.append('failed')
                            return

                with subprocess.Popen([binary, '-d', '.', '-f', path.name], cwd=home, env={},
                                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as process:
                    worker = threading.Thread(target=first_flow)
                    worker.start()
                    try:
                        wait_for_closed_routes(process, control, 'choice', len(source['rules']))
                        self.assertEqual(controller(control, '/configs')['mode'], 'direct')
                        self.assertEqual(controller(control, '/configs')['mixed-port'], 0)
                        change(control, 'PUT', '/proxies/' + group, {'name': target})
                        change(control, 'PATCH', '/configs', {'mode': mode})
                        self.assertEqual(controller(control, '/proxies/' + group)['now'], target)
                        self.assertEqual(controller(control, '/configs')['mode'], mode)
                        self.assertEqual(first, [])
                        change(control, 'PATCH', '/configs', {'mixed-port': mixed, 'socks-port': 0, 'port': 0})
                        worker.join(TIMEOUT * 2)
                        self.assertEqual(first, [target])
                        with tunnel(mixed, direct.port) as fresh:
                            self.assertEqual(request(fresh), target)
                        self.assertEqual(direct.connections, 0)
                    finally:
                        stop.set()
                        process.terminate()
                        worker.join()

    def test_return_to_rule_never_exposes_the_direct_default(self):
        with tempfile.TemporaryDirectory() as home, receiver(b'D') as direct,                 receiver(b'A', direct.port) as a, receiver(b'B', direct.port) as b:
            binary = Path(home) / 'mihomo'
            pin = tomllib.loads(MANIFEST.read_text())['mihomo']
            asset = pin['assets']['linux-' + platform.machine()]
            archive = Path(os.environ['ZEPHYR_RELEASE_DIR']) / asset['name'].format(ver=pin['version'])
            unpack(archive, asset, binary)
            mixed, control = ports(2)
            source = json.loads(config(mixed, control, SECRET, [a, b], 'choice'))
            source['mixed-port'] = source.pop('socks-port')
            source['rules'].insert(0, HEALTH_RULE)
            source['profile'] = {'store-selected': False}
            source['proxy-groups'] = [{'name': 'choice', 'type': 'select', 'proxies': ['DIRECT', 'A']}]
            path = Path(home) / 'config.yaml'
            path.write_text(json.dumps(source))
            with run(home, [binary, '-d', home, '-f', path], control, mixed):
                change(control, 'PUT', '/proxies/GLOBAL', {'name': 'A'})
                change(control, 'PATCH', '/configs', {'mode': 'global'})
                self.assertEqual(controller(control, '/proxies/choice')['now'], 'DIRECT')
                with tunnel(mixed, direct.port) as old:
                    self.assertEqual(request(old), 'A')
                    # A rejected selection cannot authorize the PATCH.
                    with self.assertRaises(ValueError):
                        change(control, 'PUT', '/proxies/choice', {'name': 'B'})
                    self.assertEqual(controller(control, '/configs')['mode'], 'global')
                    with tunnel(mixed, direct.port) as fresh:
                        self.assertEqual(request(fresh), 'A')
                    change(control, 'PUT', '/proxies/choice', {'name': 'A'})
                    self.assertEqual(controller(control, '/proxies/choice')['now'], 'A')
                    with tunnel(mixed, direct.port) as between:
                        self.assertEqual(request(between), 'A')
                        change(control, 'PATCH', '/configs', {'mode': 'rule'})
                        self.assertEqual(controller(control, '/configs')['mode'], 'rule')
                        self.assertEqual(request(between), 'A')
                    with tunnel(mixed, direct.port) as fresh:
                        self.assertEqual(request(fresh), 'A')
                    self.assertEqual(request(old), 'A')
                self.assertEqual(direct.connections, 0)
                self.assertEqual(b.connections, 0)

    def test_pinned_mode_and_selection_keep_established_flow(self):
        with tempfile.TemporaryDirectory() as home, receiver(b'D') as direct, \
                receiver(b'A', direct.port) as a, receiver(b'B', direct.port) as b:
            binary = Path(home) / 'mihomo'
            pin = tomllib.loads(MANIFEST.read_text())['mihomo']
            asset = pin['assets']['linux-' + platform.machine()]
            archive = Path(os.environ['ZEPHYR_RELEASE_DIR']) / asset['name'].format(ver=pin['version'])
            unpack(archive, asset, binary)
            mixed, control = ports(2)
            source = json.loads(config(mixed, control, SECRET, [a, b], 'choice'))
            source['mixed-port'] = source.pop('socks-port')
            source['rules'].insert(0, HEALTH_RULE)
            source['proxy-groups'] = [{'name': 'choice', 'type': 'select', 'proxies': ['A', 'B']}]
            path = Path(home) / 'config.yaml'
            path.write_text(json.dumps(source))
            with run(home, [binary, '-d', home, '-f', path], control, mixed), \
                    tunnel(mixed, direct.port) as established:
                self.assertEqual(request(established), 'A')
                # Set GLOBAL before activating it to avoid its initial DIRECT.
                for group, mode, target in [('GLOBAL', 'global', 'B'), ('choice', 'rule', 'A'),
                                            ('choice', 'rule', 'B'), ('GLOBAL', 'global', 'A')]:
                    change(control, 'PUT', '/proxies/' + group, {'name': target})
                    self.assertEqual(controller(control, '/proxies/' + group)['now'], target)
                    change(control, 'PATCH', '/configs', {'mode': mode})
                    self.assertEqual(controller(control, '/configs')['mode'], mode)
                    with tunnel(mixed, direct.port) as fresh:
                        self.assertEqual(request(fresh), target)
                    self.assertEqual(request(established), 'A')
                self.assertEqual(direct.connections, 0)
                self.assertEqual(a.rejected + b.rejected, 0)
