"""Verify bundled controller writes against actual existing and new flows."""
import contextlib
import http.client
import json
import os
from pathlib import Path
import platform
import tempfile
import tomllib
import unittest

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


@unittest.skipUnless(os.environ.get('ZEPHYR_RELEASE_DIR'), 'requires pinned Linux archive')
class Mode(unittest.TestCase):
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
