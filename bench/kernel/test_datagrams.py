"""Check the complete UDP destination, including skipped rule targets."""
import contextlib
import json
import os
from pathlib import Path
import socket
import socketserver
import struct
import tempfile
import unittest

from test_managed import HEALTH_RULE, IP, SECRET, kernels, ports, render_pair, run, serve


class Destination(socketserver.BaseRequestHandler):
    def handle(self):
        data, sock = self.request
        self.server.events.append(data)
        sock.sendto(b'direct', self.client_address)


class Relay(socketserver.BaseRequestHandler):
    def handle(self):
        data, sock = self.request
        self.server.events.append(data)
        sock.sendto(data[:10] + b'relay', self.client_address)


class Association(socketserver.StreamRequestHandler):
    timeout = 5

    def handle(self):
        self.server.events.append('connect')
        version, count = self.rfile.read(2)
        if version != 5 or 0 not in self.rfile.read(count):
            return
        self.wfile.write(bytes([5, 0]))
        # Both an unspecified IPv4 address and an unspecified IPv6 address
        # request a relay. The inner datagram still names the exact receiver.
        header = self.rfile.read(4)
        if header not in (bytes([5, 3, 0, 1]), bytes([5, 3, 0, 4])):
            return
        size = 6 if header[3] == 1 else 18
        if self.rfile.read(size) != bytes(size):
            return
        self.wfile.write(bytes([5, 0, 0, 1]) + socket.inet_aton(IP) + struct.pack('!H', self.server.port))
        with contextlib.suppress(OSError):
            self.rfile.read(1)


def datagram(mixed, packet):
    with socket.create_connection((IP, mixed), timeout=3) as client, client.makefile('rb') as stream, \
         socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
        client.sendall(bytes([5, 1, 0]))
        if stream.read(2) != bytes([5, 0]):
            raise ValueError('SOCKS negotiation failed')
        client.sendall(bytes([5, 3, 0, 1]) + bytes(6))
        header = stream.read(4)
        if header not in (bytes([5, 0, 0, 1]), bytes([5, 0, 0, 4])):
            raise ValueError('UDP association failed')
        stream.read(4 if header[3] == 1 else 16)
        port, = struct.unpack('!H', stream.read(2))
        udp.settimeout(1.5)
        udp.connect((IP, port))
        udp.send(packet)
        try:
            return udp.recv(256)
        except TimeoutError:
            return None


@unittest.skipUnless(os.environ.get('ZEPHYR_RENDER_FIXTURE'), 'requires both pinned builds and renderer')
class Datagrams(unittest.TestCase):
    def test_pinned_udp_policy(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            target = kernels(root)
            fixture = root / 'datagrams'
            fixture.mkdir()
            relay = stack.enter_context(serve(socketserver.UDPServer((IP, 0), Relay)))
            allowed, forbidden = [stack.enter_context(serve(socketserver.ThreadingTCPServer((IP, 0), Association)))
                                  for _ in range(2)]
            allowed.port = forbidden.port = relay.server_address[1]
            receivers = []
            rules = [HEALTH_RULE, 'NETWORK,UDP,Default']
            for first, second, expected in [
                ('Default', 'REJECT', None), ('Group', 'REJECT', None), ('Off', 'REJECT', None),
                ('Enabled', 'REJECT', b'relay'), ('Off', 'DIRECT', b'direct'),
                ('HTTP', 'DIRECT', b'direct'), ('Group', 'Enabled', b'relay'),
            ]:
                destination = stack.enter_context(serve(socketserver.UDPServer((IP, 0), Destination)))
                port = destination.server_address[1]
                rules.extend(f'DST-PORT,{port},{name}' for name in (first, second))
                receivers.append((port, destination, expected))
            mixed, control = ports(2)
            proxies = []
            for name in ('Default', 'Off', 'HTTP', 'Enabled'):
                server = allowed if name == 'Enabled' else forbidden
                proxy = dict(name=name, type='http' if name == 'HTTP' else 'socks5',
                             server=IP, port=server.server_address[1])
                if name in ('Off', 'Enabled'):
                    proxy['udp'] = name == 'Enabled'
                proxies.append(proxy)
            source = {'mixed-port': mixed, 'external-controller': f'{IP}:{control}', 'secret': SECRET,
                      'proxies': proxies, 'proxy-groups': [{'name': 'Group', 'type': 'select', 'proxies': ['Default']}],
                      'rules': [*rules, 'MATCH,REJECT']}
            (fixture / 'config.yaml').write_text(json.dumps(source))
            for directory, command in render_pair([fixture], target, control):
                with self.subTest(kernel=command[0].name), run(directory, command, control, mixed):
                    allowed.events.clear()
                    relay.events.clear()
                    forbidden.events.clear()
                    relayed = []
                    for index, (port, receiver, expected) in enumerate(receivers):
                        receiver.events.clear()
                        header = bytes([0, 0, 0, 1]) + socket.inet_aton(IP) + struct.pack('!H', port)
                        body = f'sample-{index}'.encode()
                        reply = datagram(mixed, header + body)
                        if expected == b'relay':
                            relayed.append(header + body)
                        self.assertEqual(reply, header + expected if expected else None, index)
                        self.assertEqual(receiver.events, [body] if expected == b'direct' else [], index)
                        self.assertEqual(relay.events, relayed, index)
                        self.assertEqual(forbidden.events, [], index)

    def test_pinned_shadowsocks_udp_policy(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            target = kernels(root)
            fixture = root / 'ss'
            fixture.mkdir()
            mixed, control = ports(2)
            proxies, groups, cases = [], [], []
            rules = [HEALTH_RULE]
            for name, enabled in [('Default', None), ('Off', False), ('On', True)]:
                proxy = stack.enter_context(serve(socketserver.UDPServer((IP, 0), PacketSize)))
                node = dict(name=name, type='ss', server=IP, port=proxy.server_address[1],
                            cipher='aes-128-gcm', password='fixture')
                if enabled is not None:
                    node['udp'] = enabled
                proxies.append(node)
                groups.append(dict(name=name + 'Group', type='select', proxies=[name]))
                for route in (name, name + 'Group'):
                    direct = stack.enter_context(serve(socketserver.UDPServer((IP, 0), PacketSize)))
                    port = direct.server_address[1]
                    rules.append(f'DST-PORT,{port},{route}')
                    cases.append((route, direct, proxy, enabled))
            source = {'mixed-port': mixed, 'external-controller': f'{IP}:{control}', 'secret': SECRET,
                      'proxies': proxies, 'proxy-groups': groups, 'rules': [*rules, 'MATCH,REJECT']}
            (fixture / 'config.yaml').write_text(json.dumps(source))
            for directory, command in render_pair([fixture], target, control):
                with self.subTest(kernel=command[0].name), run(directory, command, control, mixed):
                    expected = {server: [] for _, direct, proxy, _ in cases for server in (direct, proxy)}
                    for server in expected:
                        server.events.clear()
                    for route, direct, proxy, enabled in cases:
                        port = direct.server_address[1]
                        header = bytes([0, 0, 0, 1]) + socket.inet_aton(IP) + struct.pack('!H', port)
                        body = route.encode()
                        self.assertIsNone(datagram(mixed, header + body))
                        if enabled:
                            # Salt, IPv4 destination, payload, authentication tag.
                            expected[proxy].append(16 + 7 + len(body) + 16)
                        for server, sizes in expected.items():
                            self.assertEqual(server.events, sizes, route)

    def test_pinned_tunneled_udp_policy(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            target = kernels(root)
            fixture = root / 'tunneled'
            fixture.mkdir()
            mixed, control = ports(2)
            proxies, cases = [], []
            rules = [HEALTH_RULE]
            uuid = '00000000-0000-4000-8000-000000000001'
            for option in (None, False, True):
                for kind, fields in [('vmess', dict(uuid=uuid, cipher='auto', alterId=0)),
                                     ('vless', dict(uuid=uuid)),
                                     ('trojan', dict(password='fixture', sni='sample.invalid'))]:
                    proxy = stack.enter_context(serve(socketserver.ThreadingTCPServer((IP, 0), FirstByte)))
                    direct = stack.enter_context(serve(socketserver.UDPServer((IP, 0), PacketSize)))
                    name = kind + str(option)
                    node = dict(name=name, type=kind, server=IP, port=proxy.server_address[1], **fields)
                    if option is not None:
                        node['udp'] = option
                    proxies.append(node)
                    rules.append(f'DST-PORT,{direct.server_address[1]},{name}')
                    cases.append((name, direct, proxy, option))
            source = {'mixed-port': mixed, 'external-controller': f'{IP}:{control}', 'secret': SECRET,
                      'proxies': proxies, 'rules': [*rules, 'MATCH,REJECT']}
            (fixture / 'config.yaml').write_text(json.dumps(source))
            for directory, command in render_pair([fixture], target, control):
                with self.subTest(kernel=command[0].name), run(directory, command, control, mixed):
                    for _, direct, proxy, _ in cases:
                        direct.events.clear()
                        proxy.events.clear()
                    contacted = set()
                    for name, direct, proxy, enabled in cases:
                        port = direct.server_address[1]
                        header = bytes([0, 0, 0, 1]) + socket.inet_aton(IP) + struct.pack('!H', port)
                        self.assertIsNone(datagram(mixed, header + b'sample'))
                        if enabled:
                            contacted.add(name)
                        # A closed test peer can cause retries. Check the set of
                        # actual recipients without storing any handshake data.
                        self.assertEqual({n for n, _, p, _ in cases if p.events}, contacted, name)
                        self.assertFalse(any(d.events for _, d, _, _ in cases), name)


class FirstByte(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.settimeout(3)
        with contextlib.suppress(OSError):
            if self.request.recv(1):
                self.server.events.append(True)


class PacketSize(socketserver.BaseRequestHandler):
    def handle(self):
        self.server.events.append(len(self.request[0]))
