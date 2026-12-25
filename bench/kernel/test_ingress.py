"""Compare effective inbound names and long automatic-group periods at startup."""
import contextlib
import http.client
import json
import os
from pathlib import Path
import socketserver
import tempfile
import unittest

from test_managed import HEALTH_RULE, IP, SECRET, Receiver, controller, kernels, ports, render_pair, request, run, serve


@unittest.skipUnless(os.environ.get('ZEPHYR_RENDER_FIXTURE'), 'requires both pinned builds and renderer')
class Ingress(unittest.TestCase):
    def test_pinned_ingress_and_intervals(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            target = kernels(root)
            service = stack.enter_context(serve(socketserver.TCPServer((IP, 0), Receiver)))
            probe = stack.enter_context(serve(socketserver.TCPServer((IP, 0), Receiver)))
            mixed, control = ports(2)
            cases = {}
            for interval, custom, allow in [(1800, False, False), (1801, False, True), (3600, True, True)]:
                directory = root / str(interval)
                directory.mkdir()
                name = 'mixed-in' if custom else 'DEFAULT-MIXED'
                action, fallback = ('DIRECT', 'REJECT') if allow else ('REJECT', 'DIRECT')
                source = {'external-controller': f'{IP}:{control}', 'secret': SECRET, 'proxies': [],
                          'proxy-groups': [{'name': 'Test', 'type': 'url-test', 'proxies': ['DIRECT'],
                                            'url': f'http://{IP}:{probe.server_address[1]}/', 'interval': interval}],
                          'rules': [HEALTH_RULE, f'IN-NAME,{name},{action}', f'MATCH,{fallback}']}
                if custom:
                    source['listeners'] = [dict(name=name, type='mixed', listen=IP, port=mixed)]
                else:
                    source['mixed-port'] = mixed
                (directory / 'config.yaml').write_text(json.dumps(source))
                cases[directory] = allow
            for directory, command in render_pair(cases, target, control):
                with self.subTest(period=directory.name, kernel=command[0].name), run(directory, command, control, mixed):
                    self.assertIn('Test', controller(control, '/proxies')['proxies'])
                    service.events.clear()
                    try:
                        status = request(mixed, IP, service.server_address[1])
                    except (ConnectionResetError, http.client.RemoteDisconnected):
                        status = None
                    if cases[directory]:
                        self.assertEqual(status, 204)
                        self.assertEqual(service.events, [b'GET'])
                    else:
                        self.assertIn(status, (None, 502))
                        self.assertEqual(service.events, [])
