"""Can the pinned primary hold a real first dial without a traffic relay?"""
import contextlib
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import secrets
import socket
import socketserver
import struct
import subprocess
import tempfile
import threading
import time
import unittest

from federation import wait_ready
from loopback import HOST, receiver, request, tunnel
from test_managed import HEALTH_RULE, SECRET, controller, framed, kernels, ports, run, serve


class Activation(socketserver.StreamRequestHandler):
    """One private question, never forwarded. An answer is valid for this dial only."""
    timeout = 3

    def handle(self):
        length = self.rfile.read(2)
        if len(length) != 2:
            return
        packet = self.rfile.read(int.from_bytes(length, 'big'))
        end = packet.index(b'\0', 12) + 5
        question = packet[12:end]
        self.server.events.append(question)
        self.server.demand.set()
        if not self.server.ready.wait(2):
            return
        success = self.server.allowed and question == self.server.expected
        header = packet[:2] + struct.pack('!5H', 0x8180 if success else 0x8183, 1, success, 0, 0)
        answer = bytes.fromhex('c00c00010001000000000004') + socket.inet_aton(HOST)
        self.wfile.write(framed(header + question + (answer if success else b'')))


def gate(stack, hostname):
    listener = stack.enter_context(serve(socketserver.ThreadingTCPServer((HOST, 0), Activation)))
    listener.demand = threading.Event()
    listener.ready = threading.Event()
    listener.allowed = False
    listener.expected = (b''.join(bytes([len(s)]) + s for s in hostname.encode().split(b'.'))
                         + bytes.fromhex('0000010001'))
    listener.url = f'tcp://{HOST}:{listener.server_address[1]}'
    return listener


@contextlib.contextmanager
def started(binary, home, port):
    with subprocess.Popen([binary, 'run', '-c', 'helper.json'], cwd=home,
                          env={'HOME': str(home)}, stdin=subprocess.DEVNULL,
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as child:
        try:
            wait_ready(port, time.monotonic() + 2)
            yield child
        finally:
            if child.poll() is None:
                child.kill()
            child.wait(timeout=3)


@unittest.skipUnless(os.getenv('ZEPHYR_RELEASE_DIR') and os.getenv('ZEPHYR_SINGBOX_DIR'),
                     'requires both pinned Linux releases')
class ActivationContract(unittest.TestCase):
    def test_first_dial_waits_and_failure_does_not_move_native_connections(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            helper = kernels(root)
            primary = root / 'mihomo'
            forbidden = stack.enter_context(receiver(b'D'))
            native_dest = stack.enter_context(receiver(b'X'))
            native = stack.enter_context(receiver(b'N', native_dest.port))
            remote = stack.enter_context(receiver(b'R', forbidden.port))
            host = secrets.token_hex(16) + '.invalid'
            activation = gate(stack, host)
            unexpected = gate(stack, 'never.invalid')
            unexpected.ready.set()
            mixed, control, ingress = ports(3)
            user, password = secrets.token_hex(16), secrets.token_hex(32)
            payload = {
                'mixed-port': mixed, 'allow-lan': False, 'bind-address': HOST,
                'external-controller': f'{HOST}:{control}', 'secret': SECRET,
                'mode': 'rule', 'log-level': 'silent', 'ipv6': False,
                'dns': {'enable': True, 'ipv6': False, 'use-hosts': False, 'use-system-hosts': False,
                        'nameserver': [unexpected.url], 'proxy-server-nameserver': [unexpected.url],
                        'proxy-server-nameserver-policy': {host: [activation.url]}},
                'proxies': [{'name': 'native', 'type': 'socks5', 'server': HOST, 'port': native.port},
                            {'name': 'extra', 'type': 'socks5', 'server': host, 'port': ingress,
                             'username': user, 'password': password, 'ip-version': 'ipv4'}],
                'rules': ['NETWORK,UDP,REJECT', HEALTH_RULE, f'DST-PORT,{native_dest.port},native',
                          f'DST-PORT,{forbidden.port},extra', 'MATCH,DIRECT'],
            }
            target = {
                'log': {'disabled': True},
                'inbounds': [{'type': 'socks', 'tag': 'bridge-in-1', 'listen': HOST, 'listen_port': ingress,
                              'users': [{'username': user, 'password': password}]}],
                'outbounds': [{'type': 'socks', 'tag': 'bridge-out-1', 'server': HOST, 'server_port': remote.port,
                               'version': '5'}],
                'route': {'rules': [{'inbound': ['bridge-in-1'], 'network': 'tcp', 'action': 'route',
                                     'outbound': 'bridge-out-1'}, {'action': 'reject'}]},
            }
            (root / 'config.yaml').write_text(json.dumps(payload))
            (root / 'helper.json').write_text(json.dumps(target))
            subprocess.run([helper, 'check', '-c', 'helper.json'], check=True, timeout=10,
                           cwd=root, env={'HOME': tmp}, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            stack.enter_context(run(root, [primary, '-d', tmp, '-f', 'config.yaml'], control, mixed))
            self.assertIn('extra', controller(control, '/proxies')['proxies'])
            existing = stack.enter_context(tunnel(mixed, native_dest.port))
            self.assertEqual(request(existing), 'N')
            self.assertFalse(activation.demand.is_set())

            def hit():
                with tunnel(mixed, forbidden.port) as stream:
                    return request(stream)

            with ThreadPoolExecutor(max_workers=2) as workers:
                first = workers.submit(hit)
                self.assertTrue(activation.demand.wait(1), 'missing private activation query')
                concurrent = workers.submit(hit)
                self.assertFalse(first.done())
                self.assertEqual(request(existing), 'N')
                self.assertEqual(remote.connections, 0)
                with started(helper, root, ingress):
                    activation.allowed = True
                    activation.ready.set()
                    self.assertEqual((first.result(), concurrent.result()), ('R', 'R'))
                    before = len(activation.events)
                    self.assertEqual(hit(), 'R')
                    self.assertGreater(len(activation.events), before, 'activation answer was cached')
                    self.assertEqual(request(existing), 'N')
                    activation.allowed = False
                before = len(activation.events)
                with self.assertRaises((OSError, ValueError, EOFError)):
                    hit()
                self.assertGreater(len(activation.events), before)
                self.assertEqual(request(existing), 'N')
                with tunnel(mixed, native_dest.port) as another:
                    self.assertEqual(request(another), 'N')
                with started(helper, root, ingress):
                    activation.allowed = True
                    self.assertEqual(hit(), 'R')
                    self.assertEqual(request(existing), 'N')
            self.assertTrue(all(q == activation.expected for q in activation.events))
            self.assertEqual(unexpected.events, [])
            self.assertEqual((forbidden.connections, native_dest.connections), (0, 0))
            self.assertEqual((native.connections, remote.connections), (2, 4))
            self.assertEqual((native.rejected, remote.rejected), (0, 0))
