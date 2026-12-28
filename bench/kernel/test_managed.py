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

HEALTH = '127.0.0.3'
HEALTH_RULE = 'IP-CIDR,127.0.0.3/32,DIRECT,no-resolve'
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
    # A listening socket can precede routing and provider initialization.
    # Probe only a dedicated control destination before the first test flow.
    with serve(socketserver.TCPServer((HEALTH, 0), Receiver)) as health, \
         subprocess.Popen(command, cwd=directory, env={}, stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL) as process:
        try:
            # Cold starts from network-backed CI workspaces can exceed eight
            # seconds. Only the isolated readiness request is retried.
            deadline = time.monotonic() + 45
            while process.poll() is None:
                try:
                    if not controller(control, '/version').get('version'):
                        raise RuntimeError('missing kernel version')
                    if request(mixed, HEALTH, health.server_address[1]) != 204 or not health.events:
                        raise ConnectionError('routing not ready')
                    break
                except OSError:
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(0.03)
            else:
                raise RuntimeError('failed to start local fixture')
            yield process
        finally:
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def lookup(port, domain, kind=28, *, tcp=False):
    name = b''.join(bytes([len(label)]) + label for label in domain.split(b'.')) + bytes(1)
    question = name + struct.pack('!HH', kind, 1)
    packet = struct.pack('!6H', 1, 256, 1, 0, 0, 0) + question
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM if tcp else socket.SOCK_DGRAM) as client:
        client.settimeout(3)
        client.connect((IP, port))
        if tcp:
            client.sendall(struct.pack('!H', len(packet)) + packet)
            with client.makefile('rb') as stream:
                size, = struct.unpack('!H', stream.read(2))
                reply = stream.read(size)
                if len(reply) != size:
                    raise EOFError('truncated reply')
        else:
            client.send(packet)
            reply = client.recv(4096)
    ident, flags, count, answers, _, _ = struct.unpack_from('!6H', reply)
    if (ident, flags & 0xFA0F, count, reply[12:12 + len(question)]) != (1, 0x8000, 1, question):
        raise ValueError('invalid DNS reply')
    if answers == 0:
        return None
    offset = 12 + len(question)
    offset += 2 if reply[offset:].startswith(bytes.fromhex('c00c')) else len(name)
    record, category, _, length = struct.unpack_from('!HHIH', reply, offset)
    if (answers, record, category, length) != (1, kind, 1, 4 if kind == 1 else 16):
        raise ValueError('unexpected DNS record')
    return reply[offset + 10:offset + 10 + length]


# Frame a real A question and distinguish its intended receiver from the
# kernel's configured resolver by both the returned address and event log.
QUESTION = bytes.fromhex('000101000001000000000000') + b'\x03tcp\x07invalid\x00\x00\x01\x00\x01'
ANSWER = (bytes.fromhex('000181800001000100000000') + QUESTION[12:] +
          bytes.fromhex('c00c000100010000001e0004') + socket.inet_aton('127.0.0.9'))


def framed(data):
    return struct.pack('!H', len(data)) + data


class DnsDestination(socketserver.StreamRequestHandler):
    timeout = 3

    def handle(self):
        frame = self.rfile.read(len(QUESTION) + 2)
        self.server.events.append(frame)
        if frame == framed(QUESTION):
            self.wfile.write(framed(ANSWER))


def tunnel(mixed, receiver, payload, length):
    with socket.create_connection((IP, mixed), timeout=4) as sock, sock.makefile('rb') as stream:
        dest = f'{IP}:{receiver.server_address[1]}'
        sock.sendall(f'CONNECT {dest} HTTP/1.1\r\nHost: {dest}\r\n\r\n'.encode())
        status = stream.readline(1024).split()
        if len(status) < 2 or status[1] != b'200':
            raise ValueError('missing CONNECT handshake')
        while stream.readline(1024) not in (b'\r\n', b''):
            pass
        try:
            sock.sendall(payload)
            return stream.read(length)
        except (BrokenPipeError, ConnectionResetError):
            return b''


class RejectTunnel(socketserver.StreamRequestHandler):
    timeout = 2

    def handle(self):
        line = self.rfile.readline(1024)
        self.server.events.append(line.rsplit(b' ', 1)[0])
        while self.rfile.readline(1024) not in (b'\r\n', b''):
            pass
        self.wfile.write(b'HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n')


def ports(count):
    selected = set()
    while len(selected) < count:
        selected.add(dual_port(socket.AF_INET, IP))
    return selected


def kernels(root):
    pin = tomllib.loads(MANIFEST.read_text())['mihomo']
    asset = pin['assets']['linux-' + platform.machine()]
    archive = Path(os.environ['ZEPHYR_RELEASE_DIR']) / asset['name'].format(ver=pin['version'])
    unpack(archive, asset, root / 'mihomo')
    return pinned(Path(os.environ['ZEPHYR_SINGBOX_DIR']))


def render_pair(fixtures, target, control):
    subprocess.run([os.environ['ZEPHYR_RENDER_FIXTURE'], str(control), *fixtures],
                   check=True, timeout=300)
    for directory in fixtures:
        for command in ([directory.parent / 'mihomo', '-d', directory, '-f', directory / 'config.yaml'],
                        [target, 'run', '-c', 'config.json']):
            yield directory, command


@unittest.skipUnless(os.environ.get('ZEPHYR_RENDER_FIXTURE'), 'requires both pinned builds and renderer')
class Managed(unittest.TestCase):
    def test_pinned_same_source(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            target = kernels(root)
            dns = stack.enter_context(serve(socketserver.UDPServer((IP, 0), Upstream)))
            dns.answers = {1: socket.inet_aton('127.0.0.2'), 28: V6}
            web = stack.enter_context(serve(socketserver.TCPServer(('127.0.0.2', 0), Receiver)))
            service = web.server_address[1]
            local = stack.enter_context(serve(socketserver.TCPServer((IP, service), Receiver)))
            mixed, wire, control = ports(3)
            fixtures = []
            for scenario in ('ordinary', 'fake', 'hosts-off', 'node'):
                directory = root / scenario
                directory.mkdir()
                fake = scenario == 'fake'
                # IP-based filtering needs a real resolver. Exercise synthetic
                # answers independently from that guarded routing path.
                rules = ['MATCH,DIRECT'] if fake else [
                    'DOMAIN-SUFFIX,blocked.invalid,REJECT',
                    'IP-CIDR,127.0.0.1/32,REJECT',
                    'MATCH,DIRECT',
                ]
                if scenario == 'node':
                    rules = ['NETWORK,UDP,REJECT', 'MATCH,G']
                source = f'''mixed-port: {mixed}
external-controller: {IP}:{control}
secret: {SECRET}
ipv6: {str(fake).lower()}
rules: {json.dumps([HEALTH_RULE, *rules])}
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
                if scenario == 'hosts-off':
                    source += '  use-hosts: false\n  use-system-hosts: false\n'
                if scenario == 'node':
                    source += f'''  proxy-server-nameserver: ['{IP}:{dns.server_address[1]}']
proxies: [{{name: E, type: http, server: localhost, port: {service}}}]
proxy-groups: [{{name: G, type: select, proxies: [E]}}]
'''
                (directory / 'config.yaml').write_text(source)
                fixtures.append(directory)
            for directory, command in render_pair(fixtures, target, control):
                with self.subTest(case=directory.name, kernel=command[0].name), run(directory, command, control, mixed):
                    dns.events.clear()
                    web.events.clear()
                    local.events.clear()
                    if directory.name == 'node':
                        self.assertEqual(controller(control, '/proxies/G')['now'], 'E')
                        self.assertEqual(request(mixed, 'sample.invalid', 8081), 204)
                        self.assertEqual(local.events, [b'CONNECT', b'GET'])
                        self.assertEqual((dns.events, web.events), ([], []))
                        continue
                    if directory.name == 'hosts-off':
                        self.assertEqual(lookup(wire, b'localhost', 1), socket.inet_aton('127.0.0.2'))
                        self.assertEqual(len(dns.events), 1)
                        continue
                    self.assertEqual(lookup(wire, b'localhost', 1), socket.inet_aton(IP))
                    self.assertEqual(lookup(wire, b'LOCALHOST', 1, tcp=True), socket.inet_aton(IP))
                    self.assertIsNone(lookup(wire, b'localhost', tcp=True))
                    self.assertIsNone(lookup(wire, b'synthetic.invalid'))
                    self.assertEqual(dns.events, [])
                    if directory.name == 'fake':
                        self.assertEqual(lookup(wire, b'real.invalid'), V6)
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

    def test_pinned_enhanced_mode_case(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            target = kernels(root)
            dns = stack.enter_context(serve(socketserver.UDPServer((IP, 0), Upstream)))
            dns.answers = {1: socket.inet_aton('127.0.0.2'), 28: V6}
            mixed, wire, control = ports(3)
            fixtures = []
            for mode in ('fake-ip', 'Fake-IP', 'FAKE-IP', 'redir-host'):
                directory = root / mode
                directory.mkdir()
                source = {
                    'mixed-port': mixed, 'external-controller': f'{IP}:{control}', 'secret': SECRET,
                    'ipv6': True, 'rules': ['MATCH,DIRECT'],
                    'dns': {'enable': True, 'ipv6': True, 'listen': f'{IP}:{wire}',
                            'nameserver': [f'{IP}:{dns.server_address[1]}'], 'enhanced-mode': mode},
                }
                (directory / 'config.yaml').write_text(json.dumps(source))
                fixtures.append(directory)
            for directory, command in render_pair(fixtures, target, control):
                with self.subTest(mode=directory.name, kernel=command[0].name), run(directory, command, control, mixed):
                    dns.events.clear()
                    kinds = (1, 28, 64, 65)
                    answers = [lookup(wire, b'test.invalid', kind) for kind in kinds]
                    if directory.name == 'redir-host':
                        self.assertEqual(answers, [dns.answers.get(kind) for kind in kinds])
                        self.assertEqual(dns.events, [(b'\x04test\x07invalid\0', kind, 1) for kind in kinds])
                    else:
                        self.assertEqual(dns.events, [])
                        self.assertTrue(answers[0] and answers[0].startswith(bytes([198, 18])))
                        self.assertEqual(answers[1:], [None, None, None])

    def test_pinned_service_records(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            target = kernels(root)
            dns = stack.enter_context(serve(socketserver.UDPServer((IP, 0), Upstream)))
            dns.answers = {}
            mixed, wire, control = ports(3)
            fixtures = []
            for mode, domain in [('blacklist', 'real.invalid'), ('whitelist', 'synthetic.invalid')]:
                directory = root / mode
                directory.mkdir()
                source = f'''mixed-port: {mixed}
external-controller: {IP}:{control}
secret: {SECRET}
rules: ['MATCH,DIRECT']
dns:
  enable: true
  listen: '{IP}:{wire}'
  nameserver: ['{IP}:{dns.server_address[1]}']
  enhanced-mode: fake-ip
  fake-ip-filter-mode: {mode}
  fake-ip-filter: ['{domain}']
'''
                (directory / 'config.yaml').write_text(source)
                fixtures.append(directory)
            for directory, command in render_pair(fixtures, target, control):
                with self.subTest(mode=directory.name, kernel=command[0].name), run(directory, command, control, mixed):
                    dns.events.clear()
                    for kind in (64, 65):
                        self.assertIsNone(lookup(wire, b'synthetic.invalid', kind, tcp=kind == 65))
                    self.assertEqual(dns.events, [])
                    # The upstream also answers NOERROR with no records. Require
                    # exact wire observations to distinguish these two paths.
                    for kind in (64, 65):
                        self.assertIsNone(lookup(wire, b'real.invalid', kind, tcp=kind == 64))
                    self.assertIsNone(lookup(wire, b'synthetic.invalid', 16))
                    self.assertEqual(dns.events, [
                        (b'\x04real\x07invalid\0', 64, 1),
                        (b'\x04real\x07invalid\0', 65, 1),
                        (b'\x09synthetic\x07invalid\0', 16, 1),
                    ])

    def test_pinned_required_hop(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            target = kernels(root)
            first = stack.enter_context(serve(socketserver.TCPServer((IP, 0), RejectTunnel)))
            exit_node = stack.enter_context(serve(socketserver.TCPServer((IP, 0), Receiver)))
            direct = stack.enter_context(serve(socketserver.TCPServer((IP, 0), Receiver)))
            mixed, control = ports(2)
            via = {'name': 'B', 'type': 'http', 'server': IP, 'port': first.server_address[1]}
            endpoint = {'name': 'E', 'type': 'http', 'server': IP,
                        'port': exit_node.server_address[1], 'Dialer-Proxy': 'B'}
            fixtures = []
            for scenario in ('top', 'inline', 'file'):
                directory = root / scenario
                directory.mkdir()
                group = {'name': 'G', 'type': 'select'}
                source = {
                    'mixed-port': mixed, 'external-controller': f'{IP}:{control}', 'secret': SECRET,
                    'proxies': [via], 'proxy-groups': [group], 'rules': [HEALTH_RULE, 'NETWORK,UDP,REJECT', 'MATCH,G'],
                }
                if scenario == 'top':
                    source['proxies'].append(endpoint)
                    group['proxies'] = ['E']
                else:
                    group['use'] = ['P']
                    provider = {'type': scenario}
                    source['proxy-providers'] = {'P': provider}
                    if scenario == 'inline':
                        provider['payload'] = [endpoint]
                    else:
                        provider['path'] = './nodes.yaml'
                        (directory / 'nodes.yaml').write_text(json.dumps({'proxies': [endpoint]}))
                (directory / 'config.yaml').write_text(json.dumps(source))
                fixtures.append(directory)
            for directory, command in render_pair(fixtures, target, control):
                first.events.clear()
                exit_node.events.clear()
                direct.events.clear()
                with self.subTest(case=directory.name, kernel=command[0].name), run(directory, command, control, mixed):
                    self.assertEqual(controller(control, '/proxies/G')['now'], 'E')
                    try:
                        # The source retries rejected CONNECTs for several seconds.
                        status = request(mixed, IP, direct.server_address[1], timeout=12)
                    except http.client.RemoteDisconnected:
                        pass
                    else:
                        self.assertGreaterEqual(status, 400)
                    self.assertEqual(set(first.events), {f'CONNECT {IP}:{endpoint["port"]}'.encode()})
                    self.assertEqual((exit_node.events, direct.events), ([], []))

    def test_pinned_mixed_payload(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            target = kernels(root)
            dns = stack.enter_context(serve(socketserver.UDPServer((IP, 0), Upstream)))
            dns.answers = {1: socket.inet_aton('127.0.0.2')}
            dest = stack.enter_context(serve(socketserver.TCPServer((IP, 0), DnsDestination)))
            web = stack.enter_context(serve(socketserver.TCPServer((IP, 0), Receiver)))
            mixed, control = ports(2)
            fixtures = []
            for scenario, rules in {
                'direct': ['MATCH,DIRECT'],
                'reject': ['DOMAIN,sample.invalid,DIRECT', 'MATCH,REJECT'],
                'port': [f'DST-PORT,{dest.server_address[1]},REJECT', 'MATCH,DIRECT'],
            }.items():
                directory = root / scenario
                directory.mkdir()
                source = {
                    'mixed-port': mixed, 'external-controller': f'{IP}:{control}', 'secret': SECRET,
                    'dns': {'enable': True, 'nameserver': [f'{IP}:{dns.server_address[1]}']},
                    'rules': [HEALTH_RULE, *rules],
                }
                if scenario == 'port':
                    source['sniffer'] = {'enable': False}
                (directory / 'config.yaml').write_text(json.dumps(source))
                fixtures.append(directory)
            for directory, command in render_pair(fixtures, target, control):
                dns.events.clear()
                dest.events.clear()
                web.events.clear()
                with self.subTest(case=directory.name, kernel=command[0].name), run(directory, command, control, mixed):
                    answer = tunnel(mixed, dest, framed(QUESTION), len(ANSWER) + 2)
                    allow_dns = directory.name == 'direct'
                    self.assertEqual(answer, framed(ANSWER) if allow_dns else b'')
                    self.assertEqual(dest.events, [framed(QUESTION)] if allow_dns else [])
                    get = b'GET / HTTP/1.1\r\nHost: sample.invalid\r\nConnection: close\r\n\r\n'
                    status = tunnel(mixed, web, get, 12)
                    allow_web = directory.name != 'reject'
                    self.assertEqual(status, b'HTTP/1.1 204' if allow_web else b'')
                    self.assertEqual(web.events, [b'GET'] if allow_web else [])
                    self.assertEqual(dns.events, [])

    def test_pinned_upstream_hosts(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            root = Path(tmp)
            target = kernels(root)

            def bind(ip, answer, port=0):
                server = stack.enter_context(serve(socketserver.UDPServer((ip, port), Upstream)))
                server.answers = {1: socket.inet_aton(answer)}
                return server

            other = '127.0.0.2'
            primary = bind(IP, IP)
            port = primary.server_address[1]
            secondary = bind(other, other, port)
            bootstrap = bind(IP, other)
            mixed, wire, control = ports(3)
            fixtures = []
            for scenario, hostname in [('lower', 'localhost'), ('upper', 'LOCALHOST'),
                                       ('root', 'localhost.'), ('policy', 'LOCALHOST')]:
                directory = root / scenario
                directory.mkdir()
                dns = {
                    'enable': True, 'listen': f'{IP}:{wire}', 'nameserver': [f'{hostname}:{port}'],
                    'default-nameserver': [f'{IP}:{bootstrap.server_address[1]}'],
                }
                if scenario == 'policy':
                    dns['nameserver'] = [f'{other}:{port}']
                    dns['nameserver-policy'] = {'sample.invalid': f'{hostname}:{port}'}
                source = {
                    'mixed-port': mixed, 'external-controller': f'{IP}:{control}', 'secret': SECRET,
                    # The terminal rule already sends the numeric readiness
                    # probe to its dedicated receiver. Do not add an earlier
                    # direct bypass ahead of the split resolver policy.
                    'ipv6': False, 'dns': dns, 'rules': ['MATCH,DIRECT'],
                }
                (directory / 'config.yaml').write_text(json.dumps(source))
                fixtures.append(directory)
            for directory, command in render_pair(fixtures, target, control):
                for receiver in (primary, secondary, bootstrap):
                    receiver.events.clear()
                with self.subTest(case=directory.name, kernel=command[0].name), run(directory, command, control, mixed):
                    rooted = directory.name == 'root'
                    answer = lookup(wire, b'sample.invalid', 1)
                    self.assertEqual(answer, socket.inet_aton(other if rooted else IP))
                    expected = [(b'\x06sample\x07invalid\0', 1, 1)]
                    self.assertEqual(primary.events, [] if rooted else expected)
                    self.assertEqual(secondary.events, expected if rooted else [])
                    self.assertEqual(bootstrap.events, [(b'\x09localhost\0', 1, 1)] if rooted else [])
