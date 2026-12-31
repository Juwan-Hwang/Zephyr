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
COLD_LIMIT_NS = 10_000_000_000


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
        matches = [line.split() for line in (proc / name).read_text().splitlines() if line.startswith(wanted)]
        if len(matches) != 1 or len(matches[0]) != 3 or matches[0][2] != 'kB' or int(matches[0][1]) <= 0:
            raise ValueError('missing or invalid memory reading')
        result[wanted[:-1] + '_KiB'] = int(matches[0][1])
    return result


def confirmed(sample, sent, deadline):
    return sample['route'] == 'B' and sample['start'] >= sent and sample['end'] <= deadline


def request_ok(sample, sent, acknowledged):
    if acknowledged is not None and sample['start'] >= acknowledged:
        return sample['route'] == 'B'
    if sample['end'] < sent:
        return sample['route'] == 'A'
    return sample['route'] in ('A', 'B')


def coverage(samples, sent, acknowledged, stopped):
    # A delayed thread pool can queue requests across the whole outage and
    # only issue them once the new listener is ready. Keep those raw timings,
    # but never use such a round as evidence of uninterrupted service.
    if not samples or samples[0]['due'] >= sent or samples[-1]['due'] + PERIOD < stopped:
        return 'IncompleteWindow'
    for index, item in enumerate(samples):
        if item['due'] != samples[0]['due'] + index * PERIOD:
            return 'MissingTick'
        if not 0 <= item['start'] - item['due'] < PERIOD:
            return 'LateTick'
    if acknowledged is not None and not any(
            item['start'] >= acknowledged and item['route'] == 'B' for item in samples):
        return 'MissingAfterSample'
    return None


def handoff(samples, sent, acknowledged, deadline):
    for item in samples:
        item['ok'] = request_ok(item, sent, acknowledged)
    row = {'sent': sent, 'acknowledged': acknowledged, 'deadline': deadline,
           'failures': sum(not item['ok'] for item in samples), 'requests': samples}
    earliest = min((item['end'] for item in samples
                    if item['route'] == 'B' and item['start'] >= sent), default=None)
    if earliest is None:
        return dict(row, error='ReloadTimeout')
    previous = [item['end'] for item in samples if item['route'] == 'A' and item['end'] <= earliest]
    if earliest > deadline:
        # A late reply measures recovery, not compliance with the handoff budget.
        row.update(error='ReloadTimeout', late_reload_ms=(earliest - sent) / 1e6)
        if previous and min(previous) < sent:
            row['late_gap_ms'] = (earliest - max(previous)) / 1e6
        return row
    if not previous or min(previous) >= sent:
        return dict(row, error='MissingBeforeSample')
    return dict(row, reload_ms=(earliest - sent) / 1e6, gap_ms=(earliest - max(previous)) / 1e6)


def cold_start(process, proxy, dest, start):
    cold_attempts = 0
    deadline = start + COLD_LIMIT_NS
    while clock() < deadline and process.poll() is None:
        cold_attempts += 1
        first = sample(proxy, dest, clock())
        if first['route'] == 'A':
            if first['end'] <= deadline:
                return first, cold_attempts
            break
        if first['route'] != 'failed':
            raise ValueError('wrong initial route')
        time.sleep(0.005)
    raise TimeoutError


def measure(process, proxy, control, secret, updated, dest, start, force):
    first, cold_attempts = cold_start(process, proxy, dest, start)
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
            deadline = sent + 2_000_000_000
            ack = {}
            acknowledged = None
            try:
                replace(control, secret, updated, force)
                acknowledged = clock()
                ack['ack_ms'] = (acknowledged - sent) / 1e6
            except (OSError, ValueError, http.client.HTTPException) as error:
                ack['control_error'] = type(error).__name__
            while clock() < deadline:
                if any(f.done() and confirmed(f.result(), sent, deadline) for f in tuple(pending)):
                    break
                time.sleep(0.005)
            time.sleep(0.12)
            try:
                survived = request(old) == 'A'
            except (OSError, ValueError, EOFError):
                survived = False
        finally:
            stopped = clock()
            stop.set()
            worker.join()
    samples = [future.result() for future in pending]
    invalid = coverage(samples, sent, acknowledged, stopped)
    if invalid:
        ack['sampling_error'] = invalid
    try:
        usage = resources(process.pid)
    except (OSError, ValueError, IndexError) as error:
        usage = {'resource_error': type(error).__name__}
    return {
        'cold_ms': (first['end'] - start) / 1e6, 'cold_attempts': cold_attempts,
        **ack, 'survived': survived,
        **handoff(samples, sent, acknowledged, deadline), **usage,
    }


def run(binary, force):
    # The fixture must not close the old tunnel while the 2 s reload deadline
    # and the before/after sample windows elapse. Client timeouts stay fixed.
    with tempfile.TemporaryDirectory() as home, receiver(b'D') as direct, \
            receiver(b'A', direct.port, idle_timeout=3 * TIMEOUT) as a, receiver(b'B', direct.port) as b:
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
            result = {'error': type(error).__name__, 'failures': 0}
        result.update(bypass=direct.connections, rejected=a.rejected + b.rejected)
        return result


def summarize(rows):
    def stats(values):
        data = sorted(values)
        if not data:
            return None
        return {f'p{p}': data[math.ceil(len(data) * p / 100) - 1] for p in (50, 95)}

    def incomplete(row):
        return any(key in row for key in ('error', 'control_error', 'resource_error', 'sampling_error'))

    def success(row):
        return (not incomplete(row) and row.get('survived') and not row['failures']
                and not row['rejected'] and not row['bypass']
                and all(item['ok'] for item in row.get('requests', [])))

    def distribution(group):
        values = {key: stats(row[key] for row in group if key in row)
                  for key in ('cold_ms', 'ack_ms', 'reload_ms', 'gap_ms', 'late_reload_ms',
                              'late_gap_ms', 'cpu_ms', 'Pss_KiB', 'VmHWM_KiB')}
        values['request_ms'] = stats((s['end'] - s['start']) / 1e6 for row in group
                                     for s in row.get('requests', []))
        return values

    good = [row for row in rows if success(row)]
    summary = {'all': distribution(rows), 'success': distribution(good), 'successful_rounds': len(good)}
    for key in ('bypass', 'rejected', 'failures'):
        summary[key] = sum(row[key] for row in rows)
    summary['survived'] = sum(row.get('survived', False) for row in rows)
    summary['incomplete_rounds'] = sum(incomplete(row) for row in rows)
    summary['sampling_errors'] = sum('sampling_error' in row for row in rows)
    summary['reload_timeouts'] = sum(row.get('error') == 'ReloadTimeout' for row in rows)
    summary['late_responses'] = sum('late_reload_ms' in row for row in rows)
    summary['failed_rounds'] = len(rows) - len(good)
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
    raise SystemExit(int(totals['failed_rounds'] > 0))
