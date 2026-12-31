"""Observe inbound AAAA, internal lookups and the actual loopback receiver."""
import contextlib
import errno
import http.client
import json
import os
from pathlib import Path
import socket
import socketserver
import struct
import tempfile
import threading
import unittest

from test_dns import dual_port, pinned, running


IP = '127.0.0.1'
V6 = socket.inet_pton(socket.AF_INET6, '::1')
WIRE = bytes.fromhex('000101000001000000000000') + b'\x03udp\x07invalid\0\0\x1c\0\1'


class Upstream(socketserver.BaseRequestHandler):
    """The only address we can answer with is the fixture's loopback."""
    def handle(self):
        packet, sock = self.request
        end = packet.index(b'\0', 12) + 5
        question = packet[12:end]
        kind, category = struct.unpack('!HH', question[-4:])
        self.server.events.append((question[:-4], kind, category))
        addr = self.server.answers.get(kind, b'')
        header = packet[:2] + struct.pack('!5H', 0x8180, 1, bool(addr), 0, 0)
        record = b'\xc0\x0c' + struct.pack('!HHIH', kind, 1, 30, len(addr)) + addr
        sock.sendto(header + question + (record if addr else b''), self.client_address)


class Receiver(socketserver.StreamRequestHandler):
    timeout = 2

    def handle(self):
        for _ in range(2):
            line = self.rfile.readline(1024)
            self.server.events.append(line.split(b' ', 1)[0])
            while self.rfile.readline(1024) not in (b'\r\n', b''):
                pass
            if line.startswith(b'CONNECT '):
                self.wfile.write(b'HTTP/1.1 200 Connection established\r\n\r\n')
                continue
            self.wfile.write(b'HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n')
            return


class V6Server(socketserver.TCPServer):
    address_family = socket.AF_INET6


@contextlib.contextmanager
def serve(server):
    with server:
        server.events = []
        thread = threading.Thread(target=server.serve_forever, args=(0.05,))
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


@contextlib.contextmanager
def managed(executable, upstream, configure):
    with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
        for attempt in range(4):
            try:
                wire = dual_port(socket.AF_INET, IP)
                mixed = dual_port(socket.AF_INET, IP)
                if wire == mixed:
                    raise OSError(errno.EADDRINUSE, 'reused listener port')
                config = {
                    'dns': {'servers': [{'type': 'udp', 'tag': 'dns-0', 'server': IP,
                                         'server_port': upstream.server_address[1]}], 'final': 'dns-0'},
                    'inbounds': [{'type': 'direct', 'tag': 'dns-in', 'listen': IP, 'listen_port': wire},
                                 {'type': 'mixed', 'tag': 'mixed', 'listen': IP, 'listen_port': mixed}],
                    'route': {'rules': [{'inbound': ['dns-in'], 'action': 'hijack-dns'},
                                        {'action': 'sniff'}, {'protocol': 'dns', 'action': 'hijack-dns'}],
                              'default_domain_resolver': 'dns-0'},
                    'outbounds': [{'type': 'direct', 'tag': 'DIRECT'}],
                }
                configure(config)
                (Path(directory) / 'config.json').write_text(json.dumps(config))
                stack.enter_context(running(executable, directory, IP, wire, require_udp=True))
                break
            except OSError as error:
                if error.errno != errno.EADDRINUSE or attempt == 3:
                    raise
        yield wire, mixed


def request(port, host, service, *, timeout=3):
    with contextlib.closing(http.client.HTTPConnection(IP, port, timeout=timeout)) as connection:
        connection.request('GET', f'http://{host}:{service}/')
        with connection.getresponse() as response:
            response.read()
            return response.status


@unittest.skipUnless(os.environ.get('ZEPHYR_SINGBOX_DIR'), 'requires pinned Linux build')
class Resolution(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.exe = pinned(Path(os.environ['ZEPHYR_SINGBOX_DIR']))

    def check_wire(self, wire, enabled):
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
            client.settimeout(2)
            client.connect((IP, wire))
            client.send(WIRE)
            reply = client.recv(4096)
        ident, flags, questions, answers, authority, extra = struct.unpack_from('!6H', reply)
        self.assertEqual((ident, flags & 0xFA0F, questions, answers, authority, extra),
                         (1, 0x8000, 1, int(enabled), 0, 0))
        self.assertEqual(reply[12:len(WIRE)], WIRE[12:])
        if enabled:
            answer = reply[len(WIRE):]
            offset = 2 if answer.startswith(b'\xc0\x0c') else len(WIRE[12:-4])
            if offset != 2:
                self.assertEqual(answer[:offset], WIRE[12:-4])
            kind, category, _, size, addr = struct.unpack('!HHIH16s', answer[offset:])
            self.assertEqual((kind, category, size, addr), (28, 1, 16, V6))
        else:
            self.assertEqual(len(reply), len(WIRE))

    def test_pinned_independent_aaaa_and_dials(self):
        with serve(socketserver.UDPServer((IP, 0), Upstream)) as dns, serve(V6Server(('::1', 0), Receiver)) as web:
            dns.answers = {28: V6}
            for incoming in (True, False):
                for dial in (True, False):
                    for mode in ('direct', 'resolve', 'node'):
                        with self.subTest(incoming=incoming, dial=dial, mode=mode):
                            self.check_path(dns, web, incoming, dial, mode)

    def check_path(self, dns, web, incoming, dial, mode):
        service = web.server_address[1]

        def configure(config):
            if not incoming:
                config['dns']['rules'] = [
                    {**match, 'query_type': ['AAAA'], 'action': 'predefined', 'rcode': 'NOERROR'}
                    for match in [{'inbound': ['dns-in']}, {'protocol': ['dns']}]]
            resolver = 'dns-0' if dial else {'server': 'dns-0', 'strategy': 'ipv4_only'}
            config['route']['default_domain_resolver'] = resolver
            if mode == 'resolve':
                rule = {'action': 'resolve'}
                if not dial:
                    rule['strategy'] = 'ipv4_only'
                config['route']['rules'].append(rule)
            if mode == 'node':
                config['outbounds'] = [{'type': 'http', 'tag': 'hop', 'server': 'hop.invalid',
                                        'server_port': service, 'domain_resolver': resolver}]

        dns.events.clear()
        web.events.clear()
        with managed(self.exe, dns, configure) as (wire, mixed):
            self.check_wire(wire, incoming)
            self.assertEqual(request(mixed, 'web.invalid', service), 204 if dial else 502)
        name = b'\x03' + (b'hop' if mode == 'node' else b'web') + b'\x07invalid\0'
        expected = [(name, 1, 1)]
        if incoming:
            expected.append((WIRE[12:-4], 28, 1))
        if dial:
            expected.append((name, 28, 1))
        self.assertCountEqual(dns.events, expected)
        methods = [b'CONNECT', b'GET'] if mode == 'node' else [b'GET']
        self.assertEqual(web.events, methods if dial else [])

    def test_pinned_root_dot_and_rejection(self):
        with serve(socketserver.UDPServer((IP, 0), Upstream)) as dns, \
                serve(socketserver.TCPServer((IP, 0), Receiver)) as web:
            dns.answers = {1: socket.inet_aton(IP)}
            for field, values, root, child in [
                ('domain', ['foo.invalid', 'foo.invalid.'], True, False),
                ('domain_suffix', ['foo.invalid', 'foo.invalid.'], True, True),
                ('domain_suffix', ['.foo.invalid', '.foo.invalid.'], False, True),
                ('domain_keyword', ['foo'], True, True),
                ('domain_regex', [r'(?i)^FoO\.invalid[.]?$'], True, False),
            ]:
                for inline in (False, True):
                    with self.subTest(field=field, values=values, inline=inline):
                        self.check_reject(dns, web, {field: values}, inline, root, child)
            self.check_reject(dns, web, None, False, True, False)

    def check_reject(self, dns, web, predicate, inline, root, child):
        def configure(config):
            route = config['route']
            if predicate is None:
                config['dns']['servers'].append({'type': 'hosts', 'tag': 'local-hosts',
                                                 'predefined': {'localhost': IP}})
                route['rules'].extend([
                    {'domain': ['localhost', 'localhost.'], 'action': 'resolve', 'server': 'local-hosts'},
                    {'ip_cidr': ['127.0.0.0/8'], 'action': 'reject'}])
            elif inline:
                route['rule_set'] = [{'type': 'inline', 'tag': 'list', 'rules': [predicate]}]
                route['rules'].append({'rule_set': ['list'], 'action': 'reject'})
            else:
                route['rules'].append({**predicate, 'action': 'reject'})

        name = 'foo.invalid' if predicate else 'localhost'
        cases = [(name, root), (name + '.', root), (name.upper() + '.', root), ('other.invalid', False)]
        if predicate:
            cases.append(('a.foo.invalid.', child))
        with managed(self.exe, dns, configure) as (_, mixed):
            for host, denied in cases:
                with self.subTest(host=host):
                    web.events.clear()
                    dns.events.clear()
                    self.assertEqual(request(mixed, host, web.server_address[1]), 502 if denied else 204)
                    self.assertEqual(web.events, [] if denied else [b'GET'])
                    if denied:
                        self.assertFalse(dns.events)

    def test_pinned_local_address_survives_resolution(self):
        with serve(socketserver.UDPServer((IP, 0), Upstream)) as dns, \
                serve(socketserver.TCPServer((IP, 0), Receiver)) as local, \
                serve(socketserver.TCPServer(('127.0.0.2', local.server_address[1]), Receiver)) as other:
            dns.answers = {1: socket.inet_aton('127.0.0.2')}
            for mode in ('rule', 'direct', 'split', 'plain'):
                with self.subTest(mode=mode):
                    self.check_local(dns, local, other, mode)

    def check_local(self, dns, local, other, mode):
        def configure(config):
            config['dns']['servers'].append({'type': 'hosts', 'tag': 'local-hosts',
                                             'predefined': {'localhost': IP}})
            rules = config['route']['rules']
            names = ['localhost', 'localhost.']
            rules.insert(2, {'domain': names, 'action': 'resolve', 'server': 'local-hosts'})
            remote = {'domain': names, 'invert': True}
            if mode == 'split':
                config['experimental'] = {'clash_api': {'default_mode': 'direct'}}
                rules.append({'type': 'logical', 'mode': 'and', 'action': 'resolve',
                              'rules': [{'clash_mode': 'direct'}, remote]})
            elif mode != 'plain':
                rules.append({**remote, 'action': 'resolve'})
            if mode == 'rule':
                rules.append({'ip_cidr': ['127.0.0.1/32'], 'action': 'reject'})

        service = local.server_address[1]
        with managed(self.exe, dns, configure) as (_, mixed):
            for name in ['localhost', 'localhost.', 'LOCALHOST', 'LOCALHOST.']:
                dns.events.clear()
                local.events.clear()
                other.events.clear()
                self.assertEqual(request(mixed, name, service), 502 if mode == 'rule' else 204)
                self.assertEqual(local.events, [] if mode == 'rule' else [b'GET'])
                self.assertFalse(other.events)
                self.assertFalse(dns.events)
            local.events.clear()
            self.assertEqual(request(mixed, 'other.invalid', service), 204)
            self.assertFalse(local.events)
            self.assertEqual(other.events, [b'GET'])
            self.assertIn((b'\x05other\x07invalid\0', 1, 1), dns.events)
