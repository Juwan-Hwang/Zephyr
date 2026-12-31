"""Sample a stable Linux GUI process tree. Never emit argv or paths."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import time


def counters(proc):
    # comm can include whitespace, unmatched parentheses and non-UTF8 bytes.
    fields = (proc / 'stat').read_bytes().rsplit(b') ', 1)[1].split()
    return int(fields[19]), int(fields[11]) + int(fields[12])


def tree(root):
    pending = [root]
    result = {}
    while pending:
        proc = pending.pop()
        if proc in result:
            raise ValueError('unstable ownership')
        result[proc] = counters(proc)[0]
        # A renderer or a kernel may be launched by any thread, not just the leader.
        for task in (proc / 'task').iterdir():
            for child in (task / 'children').read_bytes().split():
                pending.append(root.parent / str(int(child)))
    return result


def listener(members, port):
    # Do not attribute an external service or another application's traffic
    # to a GUI tree. Only an exclusive IPv4 loopback listener is comparable.
    lines = Path('/proc/net/tcp').read_bytes().splitlines()[1:]
    address = f'0100007F:{port:04X}'.encode()
    sockets = [row[9] for row in map(bytes.split, lines) if row[1] == address and row[3] == b'0A']
    if len(sockets) != 1:
        raise ValueError('no unique loopback listener')
    for proc in members:
        for fd in (proc / 'fd').iterdir():
            try:
                target = os.readlink(bytes(fd))
            except FileNotFoundError:
                continue
            if target == b'socket:[' + sockets[0] + b']':
                return proc, sockets[0]
    raise ValueError('unowned listener')


def sample(root, expected):
    if tree(root) != expected:
        raise ValueError('process tree changed')
    ticks = rss = pss = 0
    for proc, started in expected.items():
        totals = {}
        for line in (proc / 'smaps_rollup').read_bytes().splitlines():
            if line.startswith((b'Rss:', b'Pss:')):
                key, value, unit = line.split()
                if unit != b'kB' or int(value) < 0 or key in totals:
                    raise ValueError('invalid rollup')
                totals[key] = int(value)
        rss += totals[b'Rss:']
        pss += totals[b'Pss:']
        identity, used = counters(proc)
        if identity != started:
            raise ValueError('pid reused')
        ticks += used
    if tree(root) != expected:
        raise ValueError('process tree changed')
    return {'at_ns': time.monotonic_ns(), 'members': len(expected), 'cpu_ticks': ticks,
            'rss_kib': rss, 'pss_kib': pss}


def validate_readings(rows):
    for row in rows:
        if (not isinstance(row, dict) or row.keys() != {'at_ns', 'members', 'cpu_ticks', 'rss_kib', 'pss_kib'}
                or any(type(v) is not int or not 0 <= v < 2**63 for v in row.values())
                or not row['members'] or not 0 < row['pss_kib'] <= row['rss_kib']):
            raise ValueError('invalid sample')
    for prev, row in zip(rows, rows[1:]):
        if (row['at_ns'] <= prev['at_ns']
                or row['cpu_ticks'] < prev['cpu_ticks'] or row['members'] != prev['members']):
            raise ValueError('invalid interval')


def summarize(rows, hz):
    if len(rows) != 301 or type(hz) is not int or hz <= 0:
        raise ValueError('incomplete window')
    validate_readings(rows)
    for prev, row in zip(rows, rows[1:]):
        if not 500_000_000 <= row['at_ns'] - prev['at_ns'] <= 1_500_000_000:
            raise ValueError('invalid interval')
    elapsed = (rows[-1]['at_ns'] - rows[0]['at_ns']) / 1e9
    if abs(elapsed - 300) > 0.5:
        raise ValueError('invalid duration')
    cpu = (rows[-1]['cpu_ticks'] - rows[0]['cpu_ticks']) / hz
    result = {'seconds': elapsed, 'cpu_seconds': cpu, 'cpu_one_core_pct': cpu * 100 / elapsed}
    for key in ('rss_kib', 'pss_kib'):
        values = sorted(row[key] for row in rows)
        result[key] = {f'p{q}': values[math.ceil(len(values) * q / 100) - 1] for q in (50, 95)}
        result[key]['peak'] = values[-1]
    return result


def executable_digest(root):
    with (root / 'exe').open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def identity(root, scenario_path):
    with scenario_path.open('rb') as stream:
        if not os.fstat(stream.fileno()).st_size:
            raise ValueError('empty scenario')
        scenario = hashlib.file_digest(stream, 'sha256').hexdigest()
    boot = Path('/proc/sys/kernel/random/boot_id').read_bytes()
    return {'scenario': scenario, 'build': executable_digest(root), 'hz': os.sysconf('SC_CLK_TCK'),
            'session': hashlib.sha256(scenario.encode() + boot).hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('pid', type=int)
    parser.add_argument('--scenario', type=Path, help='fixed runner and workload manifest, hashed only')
    parser.add_argument('--proxy', type=int, help='loopback SOCKS port for paired comparisons')
    args = parser.parse_args()
    if ((args.proxy is None) != (args.scenario is None)
            or args.proxy is not None and not 0 < args.proxy < 65536):
        parser.error('comparison requires both --scenario and a valid --proxy')
    root = Path('/proc') / str(args.pid)
    try:
        start = counters(root)[0]
        hz = os.sysconf('SC_CLK_TCK')
        if args.scenario:
            header = identity(root, args.scenario)
        time.sleep(60)
        expected = tree(root)
        if expected[root] != start or root.parent / str(os.getpid()) in expected:
            raise ValueError('invalid root')
        if args.scenario:
            owner, inode = listener(expected, args.proxy)
            kernel = executable_digest(owner)
            print(json.dumps({**header, 'kernel': kernel}), flush=True)
        rows = []
        begin = time.monotonic()
        for index in range(301):
            time.sleep(max(0, begin + index - time.monotonic()))
            rows.append(sample(root, expected))
            print(json.dumps(rows[-1]), flush=True)
        if args.scenario and (identity(root, args.scenario) != header or executable_digest(owner) != kernel
                              or listener(expected, args.proxy) != (owner, inode) or tree(root) != expected):
            raise ValueError('executable changed')
        print(json.dumps({'summary': summarize(rows, hz)}))
    except (OSError, ValueError, IndexError, KeyError) as error:
        print(json.dumps({'failed': type(error).__name__}))
        return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
