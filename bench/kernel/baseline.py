"""Measure bare pinned mihomo on Linux. No GUI or remote target is involved."""
import argparse
import contextlib
import gzip
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import platform
import secrets
import socket
import subprocess
import tempfile
import threading
import time
import tomllib
from concurrent.futures import ThreadPoolExecutor

from loopback import HOST, TIMEOUT, receiver, request, tunnel

clock = time.monotonic_ns
PERIOD = 20_000_000


def pinned(directory):
    manifest = Path(__file__).resolve().parents[2] / 'kernels.toml'
    entry = tomllib.loads(manifest.read_text())['mihomo']
    key = f'linux-{platform.machine()}'
    asset = entry['assets'][key]
    archive = directory / asset['name'].replace('{ver}', entry['version'])
    executable = directory / 'mihomo'
    if archive.stat().st_size != asset['size']:
        raise ValueError('wrong archive size')
    with archive.open('rb') as stream:
        if hashlib.file_digest(stream, 'sha256').hexdigest() != asset['sha256']:
            raise ValueError('wrong archive digest')
    with gzip.open(archive, 'rb') as expected, executable.open('rb') as actual:
        if hashlib.file_digest(expected, 'sha256').digest() != hashlib.file_digest(actual, 'sha256').digest():
            raise ValueError('wrong executable digest')
    return executable.resolve(), entry['version']


def config(proxy, control, secret, nodes, target):
    return json.dumps({
        'socks-port': proxy, 'allow-lan': False, 'bind-address': HOST,
        'mode': 'rule', 'log-level': 'silent', 'ipv6': False,
        'external-controller': f'{HOST}:{control}', 'secret': secret,
        'dns': {'enable': False}, 'tun': {'enable': False},
        'proxies': [{'name': node.label.decode(), 'type': 'socks5', 'server': HOST,
                     'port': node.port} for node in nodes],
        'rules': [f'IP-CIDR,{HOST}/32,{target},no-resolve', 'MATCH,REJECT'],
    })


def replace(port, secret, payload, force):
    with contextlib.closing(http.client.HTTPConnection(HOST, port, timeout=TIMEOUT)) as client:
        client.request('PUT', f'/configs?force={str(force).lower()}', json.dumps({'payload': payload}),
                       {'Authorization': f'Bearer {secret}', 'Content-Type': 'application/json'})
        response = client.getresponse()
        if response.status != 204:
            raise ValueError('reload rejected')


def sample(proxy, dest, due):
    started = clock()
    failure = None
    try:
        with tunnel(proxy, dest) as stream:
            route = request(stream)
    except (OSError, ValueError, KeyError, EOFError) as error:
        route = 'failed'
        failure = type(error).__name__
    return {'due': due, 'start': started, 'end': clock(), 'route': route, 'failure': failure}


def tick(proxy, dest, pending, stop):
    # A stalled request cannot prevent later requests from being scheduled.
    with ThreadPoolExecutor(max_workers=16) as workers:
        due = clock()
        while not stop.wait(max(0, due - clock()) / 1e9):
            pending.append(workers.submit(sample, proxy, dest, due))
            due += PERIOD


def resources(pid):
    proc = Path('/proc') / str(pid)
    fields = (proc / 'stat').read_text().rsplit(')', 1)[1].split()
    result = {'cpu_ms': (int(fields[11]) + int(fields[12])) * 1000 / os.sysconf('SC_CLK_TCK')}
    for name, wanted in [('status', 'VmHWM:'), ('smaps_rollup', 'Pss:')]:
        for line in (proc / name).read_text().splitlines():
            if line.startswith(wanted):
                result[wanted[:-1] + '_KiB'] = int(line.split()[1])
    return result


def measure(process, proxy, control, secret, updated, dest, start, force):
    cold_attempts = 0
    while clock() - start < 10_000_000_000 and process.poll() is None:
        cold_attempts += 1
        first = sample(proxy, dest, clock())
        if first['route'] == 'A':
            break
        if first['route'] != 'failed':
            raise ValueError('wrong initial route')
        time.sleep(0.005)
    else:
        raise TimeoutError
    pending = []
    stop = threading.Event()
    with tunnel(proxy, dest) as old:
        if request(old) != 'A':
            raise ValueError('wrong persistent connection')
        worker = threading.Thread(target=tick, args=(proxy, dest, pending, stop))
        worker.start()
        try:
            time.sleep(0.12)
            sent = clock()
            replace(control, secret, updated, force)
            acknowledged = clock()
            try:
                survived = request(old) == 'A'
            except (OSError, ValueError, EOFError):
                survived = False
            deadline = clock() + 2_000_000_000
            while clock() < deadline:
                if any(f.done() and f.result()['route'] == 'B' for f in tuple(pending)):
                    break
                time.sleep(0.005)
            time.sleep(0.12)
        finally:
            stop.set()
            worker.join()
    samples = [future.result() for future in pending]
    successes = [s for s in samples if s['route'] == 'B' and s['start'] >= sent]
    if not successes:
        raise TimeoutError
    earliest = min(s['end'] for s in successes)
    previous = [s['end'] for s in samples if s['route'] == 'A' and s['end'] <= earliest]
    if not previous:
        raise ValueError('missing before sample')
    failures = sum(s['route'] not in ('A', 'B') or
                   (s['start'] >= acknowledged and s['route'] != 'B') or
                   (s['end'] < sent and s['route'] != 'A') for s in samples)
    return {
        'cold_ms': (first['end'] - start) / 1e6, 'cold_attempts': cold_attempts,
        'reload_ms': (earliest - sent) / 1e6, 'ack_ms': (acknowledged - sent) / 1e6,
        'gap_ms': (earliest - max(previous)) / 1e6, 'survived': survived,
        'sent': sent, 'acknowledged': acknowledged,
        'failures': failures, 'requests': samples, **resources(process.pid),
    }


def run(binary, force):
    with tempfile.TemporaryDirectory() as home, receiver(b'D') as direct, \
            receiver(b'A', direct.port) as a, receiver(b'B', direct.port) as b:
        try:
            with socket.socket() as p, socket.socket() as c:
                p.bind((HOST, 0))
                c.bind((HOST, 0))
                proxy, control = p.getsockname()[1], c.getsockname()[1]
                secret = secrets.token_hex(32)
                initial, updated = (config(proxy, control, secret, [a, b], tag) for tag in 'AB')
                path = Path(home) / 'config.yaml'
                path.write_text(initial)
            start = clock()
            process = subprocess.Popen([binary, '-d', home, '-f', path], cwd=home, env={'HOME': home},
                                       stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                       stderr=subprocess.DEVNULL)
            try:
                result = measure(process, proxy, control, secret, updated, direct.port, start, force)
            finally:
                process.terminate()
                try:
                    process.wait(timeout=TIMEOUT)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
        except (OSError, EOFError, ValueError, KeyError, http.client.HTTPException) as error:
            result = {'error': type(error).__name__, 'failures': 1}
        result.update(bypass=direct.connections, rejected=a.rejected + b.rejected)
        return result


def summarize(rows):
    def stats(values):
        data = sorted(values)
        if not data:
            return None
        return {f'p{p}': data[math.ceil(len(data) * p / 100) - 1] for p in (50, 95)}
    summary = {key: stats(row[key] for row in rows if key in row)
               for key in ('cold_ms', 'reload_ms', 'gap_ms', 'cpu_ms', 'Pss_KiB', 'VmHWM_KiB')}
    summary['request_ms'] = stats((s['end'] - s['start']) / 1e6 for row in rows
                                  for s in row.get('requests', []) if s['route'] in ('A', 'B'))
    for key in ('bypass', 'rejected', 'failures'):
        summary[key] = sum(row[key] for row in rows)
    summary['survived'] = sum(row.get('survived', False) for row in rows)
    summary['incomplete_rounds'] = sum('error' in row for row in rows)
    summary['failed_rounds'] = sum(bool(row['failures'] or row['rejected'] or row['bypass']
                                        or not row.get('survived')) for row in rows)
    return summary


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('directory', type=Path)
    parser.add_argument('--rounds', type=int, default=30)
    parser.add_argument('--force', action=argparse.BooleanOptionalAction, default=True)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error('rounds must be positive')
    core, version = pinned(args.directory)
    print(json.dumps({'reference': 'bare-mihomo', 'version': version,
                      'os': platform.platform(), 'period_ms': 20, 'force': args.force}), flush=True)
    rows = []
    for index in range(args.rounds):
        rows.append(run(core, args.force))
        print(json.dumps({'round': index + 1, **rows[-1]}), flush=True)
    totals = summarize(rows)
    print(json.dumps({'summary': totals}), flush=True)
    raise SystemExit(int(any(totals[key] for key in ('failures', 'bypass', 'rejected'))
                         or totals['survived'] != args.rounds))
