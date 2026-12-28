import json
import os
from pathlib import Path
import platform
import tempfile
import time
import tomllib
import unittest

from baseline import config, replace
from handoff import failed, measure
from test_managed import HEALTH_RULE, MANIFEST, SECRET, ports, run, unpack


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
                    row = measure(Path('/proc') / str(process.pid), mixed, old, new, scenario, action)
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
