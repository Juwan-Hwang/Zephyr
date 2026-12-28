import json
import os
from pathlib import Path
import platform
import tempfile
import tomllib
import unittest
from unittest.mock import patch

from baseline import config
from cold import measure
from loopback import receiver
from test_managed import MANIFEST, SECRET, ports, unpack


class ColdLoad(unittest.TestCase):
    def test_existing_listener_cannot_answer_for_a_new_process(self):
        with receiver(b'D') as existing, patch('cold.subprocess.Popen') as spawn:
            with self.assertRaises(OSError):
                measure(['unused'], existing.port, 0, Path('unused'))
            spawn.assert_not_called()
            self.assertEqual(existing.connections, 0)

    @unittest.skipUnless(os.environ.get('ZEPHYR_RELEASE_DIR'), 'requires pinned Linux archive')
    def test_pinned_cold_first_response_belongs_to_the_new_process(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            binary = home / 'mihomo'
            pin = tomllib.loads(MANIFEST.read_text())['mihomo']
            asset = pin['assets']['linux-' + platform.machine()]
            unpack(Path(os.environ['ZEPHYR_RELEASE_DIR']) / asset['name'].format(ver=pin['version']),
                   asset, binary)
            proxy, control, node = ports(3)
            settings = json.loads(config(proxy, control, SECRET, [], 'A'))
            settings['proxies'] = [{'name': 'A', 'type': 'socks5', 'server': '127.0.0.1', 'port': node}]
            scenario = home / 'config.yaml'
            scenario.write_text(json.dumps(settings))
            command = [binary, '-d', home, '-f', scenario]
            for _ in range(2):
                row = measure(command, proxy, node, scenario)
                self.assertEqual(row['kernel'], row['build'])
                self.assertLess(row['start_ns'], row['first_ns'])
                self.assertGreaterEqual(row['attempts'], 1)
                self.assertEqual(row['usage']['members'], 1)
