"""Run one local source and its audited translation against real receivers."""
import contextlib
import http.client
import json
import os
from pathlib import Path
import platform
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import time
import tomllib
import unittest

from test_dns import dual_port, pinned
from test_resolution import IP, Receiver, Upstream, V6, request, serve

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
from kernel_manifest import MANIFEST, unpack

SECRET = 'abcdefghijklmnopqrstuvwxyz012345'


def controller(port, path):
    with contextlib.closing(http.client.HTTPConnection(IP, port, timeout=1)) as client:
        client.request('GET', path, headers={'Authorization': 'Bearer ' + SECRET})
        with client.getresponse() as response:
            if response.status != 200:
                raise RuntimeError(f'controller rejected {path} with {response.status}')
            return json.loads(response.read())


@contextlib.contextmanager
def run(directory, command, control, mixed):
    with subprocess.Popen(command, cwd=directory, env={}, stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL) as process:
        try:
            deadline = time.monotonic() + 8
            while process.poll() is None:
                try:
                    if not controller(control, '/version').get('version'):
                        raise RuntimeError('missing kernel version')
                    with socket.create_connection((IP, mixed), timeout=1):
                        pass
                    break
                except OSError:
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(0.03)
            else:
                raise RuntimeError('failed to start local fixture')
            yield
        finally:
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def aaaa(port, label):
    name = bytes([len(label)]) + label + bytes([7]) + b'invalid' + bytes(1)
    question = name + struct.pack('!HH', 28, 1)
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
        client.settimeout(3)
        client.connect((IP, port))
        client.send(struct.pack('!6H', 1, 256, 1, 0, 0, 0) + question)
        reply = client.recv(4096)
    ident, flags, count, answers, _, _ = struct.unpack_from('!6H', reply)
    if (ident, flags & 0xFA0F, count, reply[12:12 + len(question)]) != (1, 0x8000, 1, question):
        raise ValueError('invalid AAAA reply')
    if answers == 0:
        return None
    if answers != 1 or reply[-26:-22] != struct.pack('!HH', 28, 1):
        raise ValueError('unexpected AAAA record')
    return reply[-16:]


@unittest.skipUnless(os.environ.get('ZEPHYR_RENDER_FIXTURE'), 'requires both pinned builds and renderer')
class Managed(unittest.TestCase):
    def test_pinned_same_source(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            pin = tomllib.loads(MANIFEST.read_text())['mihomo']
            asset = pin['assets']['linux-' + platform.machine()]
            archive = Path(os.environ['ZEPHYR_RELEASE_DIR']) / asset['name'].format(ver=pin['version'])
            unpack(archive, asset, root / 'mihomo')
            target = pinned(Path(os.environ['ZEPHYR_SINGBOX_DIR']))
            dns = stack.enter_context(serve(socketserver.UDPServer((IP, 0), Upstream)))
            dns.answers = {1: socket.inet_aton('127.0.0.2'), 28: V6}
            web = stack.enter_context(serve(socketserver.TCPServer(('127.0.0.2', 0), Receiver)))
            service = web.server_address[1]
            local = stack.enter_context(serve(socketserver.TCPServer((IP, service), Receiver)))
            ports = set()
            while len(ports) < 3:
                ports.add(dual_port(socket.AF_INET, IP))
            mixed, wire, control = ports
            fixtures = []
            for fake in (False, True):
                directory = root / ('fake' if fake else 'ordinary')
                directory.mkdir()
                # IP-based filtering needs a real resolver. Exercise synthetic
                # answers independently from that guarded routing path.
                rules = ['MATCH,DIRECT'] if fake else [
                    'DOMAIN-SUFFIX,blocked.invalid,REJECT',
                    'IP-CIDR,127.0.0.1/32,REJECT',
                    'MATCH,DIRECT',
                ]
                source = f'''mixed-port: {mixed}
external-controller: {IP}:{control}
secret: {SECRET}
ipv6: {str(fake).lower()}
rules: {json.dumps(rules)}
dns:
  enable: true
  listen: '{IP}:{wire}'
  nameserver: ['{IP}:{dns.server_address[1]}']
  ipv6: true
'''
                if fake:
                    source += '''  enhanced-mode: fake-ip
  fake-ip-range6: 'fd00::1/64'
  fake-ip-filter: ['real.invalid']
'''
                (directory / 'config.yaml').write_text(source)
                fixtures.append(directory)
            subprocess.run([os.environ['ZEPHYR_RENDER_FIXTURE'], str(control), *fixtures],
                           check=True, timeout=180)
            for directory in fixtures:
                for command in ([root / 'mihomo', '-d', directory, '-f', directory / 'config.yaml'],
                                [target, 'run', '-c', 'config.json']):
                    with self.subTest(case=directory.name, kernel=command[0].name), run(directory, command, control, mixed):
                        dns.events.clear()
                        web.events.clear()
                        local.events.clear()
                        self.assertIsNone(aaaa(wire, b'synthetic'))
                        self.assertEqual(dns.events, [])
                        if directory.name == 'fake':
                            self.assertEqual(aaaa(wire, b'real'), V6)
                            self.assertEqual(len(dns.events), 1)
                            continue
                        for host in ('localhost', 'child.blocked.invalid'):
                            try:
                                status = request(mixed, host, service)
                            except http.client.RemoteDisconnected:
                                continue
                            self.assertGreaterEqual(status, 400)
                        self.assertEqual((dns.events, local.events, web.events), ([], [], []))
                        self.assertEqual(request(mixed, 'allowed.invalid', service), 204)
                        self.assertEqual((local.events, web.events), ([], [b'GET']))
                        self.assertEqual(len(dns.events), 1)
