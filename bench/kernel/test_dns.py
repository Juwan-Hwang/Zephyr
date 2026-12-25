"""Loopback DNS oracle. No query is forwarded to another resolver."""
import contextlib
import hashlib
import json
import os
from pathlib import Path
import platform
import socket
import struct
import subprocess
import tempfile
import threading
import time
import tomllib
import unittest


QUESTIONS = {kind: b'\x03' + kind.encode() + b'\x07invalid\x00\x00\x01\x00\x01'
             for kind in ('udp', 'tcp')}
ANSWER = bytes.fromhex('c00c000100010000001e0004c0000201')


@contextlib.contextmanager
def resolver(family, ip):
    """Accept two fixed .invalid A questions, record unexpected traffic too."""
    received = []
    done = threading.Event()
    with socket.socket(family, socket.SOCK_DGRAM) as upstream:
        upstream.bind((ip, 0))
        upstream.settimeout(0.1)

        def serve():
            while not done.is_set():
                try:
                    data, peer = upstream.recvfrom(4096)
                except TimeoutError:
                    continue
                for kind, question in QUESTIONS.items():
                    if data[4:6] == b'\0\1' and data[12:].startswith(question):
                        received.append(kind)
                        header = data[:2] + bytes.fromhex('81800001000100000000')
                        upstream.sendto(header + question + ANSWER, peer)
                        break
                else:
                    received.append('unexpected')

        worker = threading.Thread(target=serve)
        worker.start()
        try:
            yield upstream.getsockname()[1], received
        finally:
            done.set()
            worker.join()


def query(family, ip, port, kind):
    header = bytes.fromhex('000101000001000000000000')
    request = header + QUESTIONS[kind]
    transport = socket.SOCK_STREAM if kind == 'tcp' else socket.SOCK_DGRAM
    with socket.socket(family, transport) as client:
        client.settimeout(2)
        client.connect((ip, port))
        if kind == 'tcp':
            client.sendall(struct.pack('!H', len(request)) + request)
            with client.makefile('rb') as stream:
                length, = struct.unpack('!H', stream.read(2))
                reply = stream.read(length)
                if len(reply) != length:
                    raise EOFError('short DNS reply')
        else:
            client.send(request)
            reply = client.recv(4096)
    if (reply[:2] != header[:2] or reply[6:8] != b'\0\1'
            or not reply[12:].startswith(QUESTIONS[kind]) or not reply.endswith(ANSWER[-4:])):
        raise ValueError('wrong DNS answer')


def pinned(directory):
    manifest = Path(__file__).resolve().parents[2] / 'kernels.toml'
    asset = tomllib.loads(manifest.read_text())['sing-box']['assets']['linux-' + platform.machine()]
    for name, expected in asset['files'].items():
        path = directory / name
        if path.is_symlink() or not path.is_file():
            raise ValueError('expected regular build member')
        with path.open('rb') as stream:
            if hashlib.file_digest(stream, 'sha256').hexdigest() != expected:
                raise ValueError('wrong build member digest')
    return (directory / 'sing-box').resolve()


@contextlib.contextmanager
def running(executable, directory, ip, port):
    command = [executable, 'check', '-c', 'config.json']
    subprocess.run(command, cwd=directory, timeout=10, check=True, capture_output=True)
    command[1] = 'run'
    with subprocess.Popen(command, cwd=directory, stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL) as child:
        try:
            deadline = time.monotonic() + 5
            while child.poll() is None:
                try:
                    with socket.create_connection((ip, port), timeout=0.1):
                        break
                except OSError:
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(0.02)
            else:
                raise RuntimeError('DNS listener failed to start')
            yield
        finally:
            child.terminate()
            try:
                child.wait(3)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


class DnsOracle(unittest.TestCase):
    def test_receiver_reports_only_observed_questions(self):
        with resolver(socket.AF_INET, '127.0.0.1') as (port, received):
            query(socket.AF_INET, '127.0.0.1', port, 'udp')
        self.assertEqual(received, ['udp'])

    @unittest.skipUnless(os.environ.get('ZEPHYR_SINGBOX_DIR'), 'requires pinned Linux build')
    def test_pinned_dns_inbound(self):
        executable = pinned(Path(os.environ['ZEPHYR_SINGBOX_DIR']))
        for family, ip in [(socket.AF_INET, '127.0.0.1'), (socket.AF_INET6, '::1')]:
            with self.subTest(ip=ip), tempfile.TemporaryDirectory() as directory, resolver(family, ip) as upstream:
                with socket.socket(family, socket.SOCK_STREAM) as available:
                    available.bind((ip, 0))
                    port = available.getsockname()[1]
                config = {
                    'dns': {'servers': [{'type': 'udp', 'tag': 'dns-0', 'server': ip,
                                         'server_port': upstream[0]}], 'final': 'dns-0'},
                    'inbounds': [{'type': 'direct', 'tag': 'dns-in', 'listen': ip, 'listen_port': port}],
                    'route': {'rules': [{'inbound': ['dns-in'], 'action': 'hijack-dns'},
                                        {'action': 'sniff'}, {'protocol': 'dns', 'action': 'hijack-dns'}]},
                }
                (Path(directory) / 'config.json').write_text(json.dumps(config))
                with running(executable, directory, ip, port):
                    for kind in QUESTIONS:
                        query(family, ip, port, kind)
                self.assertEqual(upstream[1], ['udp', 'tcp'])
