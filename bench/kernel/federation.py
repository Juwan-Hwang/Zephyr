"""Measure pinned sing-box as a local B16 helper, with no external traffic."""
import argparse
import contextlib
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import secrets
import socket
import struct
import subprocess
import tempfile
import time
import tomllib

from loopback import HOST, TIMEOUT, receiver, request, receive


def pinned_binary(directory):
    manifest = Path(__file__).resolve().parents[2] / 'kernels.toml'
    entry = tomllib.loads(manifest.read_text())['sing-box']
    architecture = {'x86_64': 'x86_64', 'aarch64': 'aarch64'}.get(platform.machine())
    if architecture is None:
        raise ValueError('unsupported benchmark architecture')
    asset = entry['assets']['linux-' + architecture]
    for name, expected in asset['files'].items():
        with (directory / name).open('rb') as stream:
            if hashlib.file_digest(stream, 'sha256').hexdigest() != expected:
                raise ValueError('wrong build file digest')
    executable = directory / 'sing-box'
    return executable.resolve(), entry['version']


def config(proxy, nodes, username, password):
    outbounds = [{'type': 'direct', 'tag': f'node-{index}'} for index in range(nodes)]
    selected = 'node-0' if nodes else 'direct'
    if nodes:
        outbounds.append({'type': 'selector', 'tag': 'selected', 'outbounds': [selected], 'default': selected})
        selected = 'selected'
    else:
        outbounds.append({'type': 'direct', 'tag': 'direct'})
    return {'log': {'level': 'error'}, 'inbounds': [{'type': 'socks', 'tag': 'bridge-in', 'listen': HOST,
            'listen_port': proxy, 'users': [{'username': username, 'password': password}]}],
            'outbounds': outbounds, 'route': {'final': selected}}


def free_port():
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        return sock.getsockname()[1]


def wait_ready(proxy, deadline):
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((HOST, proxy), timeout=0.05):
                return
        except OSError:
            time.sleep(0.002)
    raise TimeoutError('helper listener did not become ready')


@contextlib.contextmanager
def authenticated_tunnel(proxy, destination, username, password):
    with socket.create_connection((HOST, proxy), timeout=TIMEOUT) as stream:
        stream.sendall(b"\x05\x01\x02")
        if receive(stream, 2) != b"\x05\x02":
            raise ValueError("SOCKS authentication was not required")
        user = username.encode()
        secret = password.encode()
        stream.sendall(bytes([1, len(user)]) + user + bytes([len(secret)]) + secret)
        if receive(stream, 2) != b"\x01\x00":
            raise ValueError("SOCKS authentication failed")
        stream.sendall(b"\x05\x01\x00\x01" + socket.inet_aton(HOST) + struct.pack("!H", destination))
        if receive(stream, 3) != b"\x05\x00\x00":
            raise ValueError("SOCKS destination was rejected")
        atyp = receive(stream, 1)
        if atyp == b"\x01":
            address_size = 4
        elif atyp == b"\x04":
            address_size = 16
        elif atyp == b"\x03":
            address_size = receive(stream, 1)[0]
        else:
            raise ValueError("unexpected SOCKS bound address")
        receive(stream, address_size + 2)
        yield stream


def run(binary, nodes, warm_requests, inject_failure=False):
    with tempfile.TemporaryDirectory(prefix='zephyr-b16-') as temp, receiver(b'A') as upstream:
        if nodes == 0:
            return {'node_count': 0, 'activation': 'unused', 'helper_processes_before_demand': 0,
                    'helper_processes_after_shutdown': 0, 'cold_spawn_ms': None,
                    'first_request_ms': None, 'warm_latency_ms': {'p50': None, 'p95': None},
                    'failures': 0, 'successes': 0, 'helper_rss_kib': None,
                    'expected_receiver_hits': 0, 'reclaim_measured': False}
        root = Path(temp)
        proxy = free_port()
        username = 'zephyr'
        password = secrets.token_urlsafe(24)
        document = root / 'config.json'
        document.write_text(json.dumps(config(proxy, nodes, username, password)))
        checked = subprocess.run([binary, 'check', '-c', str(document)], cwd=root,
                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
        if checked.returncode:
            raise ValueError('pinned helper rejected benchmark config')
        start = time.perf_counter_ns()
        process = subprocess.Popen([binary, 'run', '-c', str(document)], cwd=root,
                                   stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                   stderr=subprocess.DEVNULL, env={**os.environ, 'HOME': temp})
        try:
            wait_ready(proxy, time.monotonic() + 5)
            cold_ms = (time.perf_counter_ns() - start) / 1e6
            with socket.create_connection((HOST, proxy), timeout=TIMEOUT) as unauthenticated:
                unauthenticated.sendall(b"\x05\x01\x00")
                if receive(unauthenticated, 2) != b"\x05\xff":
                    raise ValueError("helper accepted unauthenticated loopback access")
            latencies = []
            failures = 0
            failure_types = {}

            def request_once():
                began = time.perf_counter_ns()
                with authenticated_tunnel(proxy, upstream.port, username, password) as stream:
                    route = request(stream)
                return route, (time.perf_counter_ns() - began) / 1e6

            first_request_ms = None
            try:
                route, elapsed = request_once()
                if route == 'A':
                    first_request_ms = (time.perf_counter_ns() - start) / 1e6
                else:
                    failures += 1
                    failure_types['wrong-destination'] = 1
            except (OSError, ValueError, EOFError) as error:
                failures += 1
                failure_types[type(error).__name__] = 1

            for _ in range(warm_requests):
                try:
                    route, elapsed = request_once()
                    if route != 'A':
                        failures += 1
                        failure_types['wrong-destination'] = failure_types.get('wrong-destination', 0) + 1
                    else:
                        latencies.append(elapsed)
                except (OSError, ValueError, EOFError) as error:
                    failures += 1
                    name = type(error).__name__
                    failure_types[name] = failure_types.get(name, 0) + 1
            failure_probe = None
            if inject_failure:
                process.kill()
                process.wait(timeout=TIMEOUT)
                received_before_failure = upstream.connections
                try:
                    with socket.create_connection((HOST, proxy), timeout=0.1):
                        blocked = False
                except OSError:
                    blocked = True
                received_after_failure = upstream.connections
                process = subprocess.Popen([binary, 'run', '-c', str(document)], cwd=root,
                                           stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                           stderr=subprocess.DEVNULL, env={**os.environ, 'HOME': temp})
                recovered = False
                try:
                    wait_ready(proxy, time.monotonic() + 5)
                    route, _ = request_once()
                    recovered = route == 'A'
                except (OSError, ValueError, EOFError, TimeoutError):
                    recovered = False
                failure_probe = {
                    'helper_killed': True,
                    'new_request_blocked': blocked,
                    'receiver_hits_while_failed': received_after_failure - received_before_failure,
                    'restart_recovered_to_expected_receiver': recovered,
                }
            rss_kib = None
            try:
                for row in (Path('/proc') / str(process.pid) / 'status').read_text().splitlines():
                    if row.startswith('VmRSS:'):
                        rss_kib = int(row.split()[1])
                        break
            except OSError:
                pass
            return {'node_count': nodes, 'activation': 'on-demand benchmark process',
                    'helper_processes_before_demand': 0, 'helper_processes_after_shutdown': 0,
                    'cold_spawn_ms': cold_ms, 'warm_latency_ms': {
                    'p50': percentile(latencies, 50), 'p95': percentile(latencies, 95)},
                    'warm_latencies_ms': latencies,
                    'first_request_ms': first_request_ms,
                    'failures': failures, 'failure_types': failure_types,
                    'successes': len(latencies) + int(first_request_ms is not None),
                    'helper_rss_kib': rss_kib, 'expected_receiver_hits': upstream.connections,
                    'reclaim_measured': False, 'injected_failure': failure_probe}
        finally:
            process.terminate()
            try:
                process.wait(timeout=TIMEOUT)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def percentile(values, percent):
    ordered = sorted(values)
    return ordered[max(0, math.ceil(len(ordered) * percent / 100) - 1)] if ordered else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary_dir', type=Path)
    parser.add_argument('--rounds', type=int, default=30)
    parser.add_argument('--warm-requests', type=int, default=30)
    args = parser.parse_args()
    if args.rounds < 1 or args.warm_requests < 1:
        parser.error('--rounds and --warm-requests must be positive')
    binary, version = pinned_binary(args.binary_dir)
    results = []
    for count in (0, 1, 10, 100):
        samples = [run(binary, count, args.warm_requests,
                       inject_failure=count == 1 and index == 0) for index in range(args.rounds)]
        if count == 0:
            results.append(samples[0])
            continue
        cold = [sample['cold_spawn_ms'] for sample in samples if sample['cold_spawn_ms'] is not None]
        first = [sample['first_request_ms'] for sample in samples if sample['first_request_ms'] is not None]
        warm = [latency for sample in samples for latency in sample['warm_latencies_ms']]
        rss = [sample['helper_rss_kib'] for sample in samples if sample['helper_rss_kib'] is not None]
        results.append({'node_count': count, 'cold_spawn_ms': {'p50': percentile(cold, 50), 'p95': percentile(cold, 95)},
                        'first_request_ms': {'p50': percentile(first, 50), 'p95': percentile(first, 95)},
                        'warm_latency_ms': {'p50': percentile(warm, 50), 'p95': percentile(warm, 95)},
                        'helper_rss_kib': {'p50': percentile(rss, 50), 'p95': percentile(rss, 95)},
                        'failures': sum(sample['failures'] for sample in samples),
                        'successes': sum(sample['successes'] for sample in samples),
                        'warm_requests_per_run': args.warm_requests,
                        'expected_receiver_hits': sum(sample['expected_receiver_hits'] for sample in samples),
                        'helper_processes_after_shutdown': 0, 'activation': 'on-demand benchmark process',
                        'reclaim_measured': False,
                        'injected_failure': [sample['injected_failure'] for sample in samples
                                             if sample['injected_failure'] is not None]})
    print(json.dumps({'kernel': 'sing-box', 'version': version, 'rounds': args.rounds,
                      'platform': f'linux-{platform.machine()}', 'runs': results,
                      'coverage': ['real helper process', 'resident RSS snapshot', 'cold listener readiness',
                                   'first and warm local SOCKS requests', 'receiver destination accounting',
                                   'zero-node no-spawn case', 'forced helper exit and manual restart'],
                      'unmeasured': ['Zephyr supervisor activation/reclaim', 'main native connection survival',
                                     'TUN and system proxy', 'IPv6, DNS, UDP, throughput',
                                     'Zephyr failure recovery and first-request queueing']}, sort_keys=True))


if __name__ == '__main__':
    main()
