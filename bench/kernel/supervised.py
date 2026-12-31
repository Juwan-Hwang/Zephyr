"""Run the Linux supervisor fixture serially. This report cannot enable federation."""
import argparse
from collections import Counter, defaultdict
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import time
import tomllib

from federation import percentile


SLOTS = (0, 1, 10, 100)
MAX_RECORD = 64 * 1024
MODE = 'linux-ordinary-rule-tcp4-v4'
MULTI_UA = 'linux-ordinary-multi-ua-select-naive-tcp4-v5'
FIXTURES = {MODE: 'official_supervised_federation', MULTI_UA: 'official_supervised_multi_ua'}
STAGES = ('initial native request', 'first helper request', 'warm request', 'recovery request')
SAMPLING_ERRORS = (b'no CONNECT in 20 ms window at +', b'missing CONNECT write',
                   b'initial CONNECT not sent', b'no sampling window')
FAILURES = (*STAGES, 'sampling gap', 'fixture', 'timeout', 'sample count', 'invalid sample')
LIMITS = {'cold_spawn_us': 500_000, 'idle_rss_kib': 64 * 1024,
          'warm_added_ns': 1_000_000, 'throughput_loss_pct': 10, 'cpu_increase_pct': 20}


def pins(arch):
    manifest = tomllib.loads((Path(__file__).resolve().parents[2] / 'kernels.toml').read_text())
    builds = []
    for name, exe in [('mihomo', 'zephyr-mihomo'), ('sing-box', 'sing-box')]:
        asset = manifest[name]['assets']['linux-' + arch]
        builds.append({'kind': name, 'platform': 'linux', 'executable_sha256': asset['files'][exe],
                       'archive_sha256': asset['sha256']})
    return builds


def require(ok):
    if not ok:
        raise ValueError('missing or inconsistent evidence')


def integer(value, minimum=1):
    require(type(value) is int and minimum <= value < 2**63)
    return value


def metrics(row, slots, builds, mode=MODE):
    fields = {'mode', 'slots', 'primary', 'helper', 'helpers_before', 'native_first_us'}
    if slots:
        fields.update(('traffic', 'paired', 'idle_rss_kib', 'release_ms', 'helpers_reclaimed'))
    require(isinstance(row, dict) and row.keys() == fields)
    require(mode in FIXTURES and row['mode'] == mode and integer(row['slots'], 0) == slots)
    require(integer(row['helpers_before'], 0) == 0)
    for actual, expected in zip([row['primary'], row['helper']], builds, strict=True):
        if not slots and expected['kind'] == 'sing-box':
            require(actual is None)
        else:
            require(all(actual[k] == value for k, value in expected.items()))
    result = {'native_first_us': [integer(row['native_first_us'])]}
    if not slots:
        return result
    traffic, paired = row['traffic'], row['paired']
    times = ('cold_spawn_us', 'first_request_us', 'fault_us', 'recovery_ms',
             'cold_pair_ms', 'warm_us', 'reactivation_us')
    counters = ('cold_native_requests', 'reactivation_native_requests', 'fault_native_requests')
    require(isinstance(traffic, dict) and traffic.keys() == {
        *times, *counters, 'reclaimed', 'native_survived'})
    memory = ('primary_peak_kib', 'primary_pss_kib', 'helper_peak_kib', 'helper_pss_kib')
    require(isinstance(paired, dict) and paired.keys() == {
        *memory, 'native', 'assisted', 'ticks_per_second', 'warm_pairs_ns'})
    require(traffic['reclaimed'] is True and traffic['native_survived'] is True)
    require(integer(row['helpers_reclaimed'], 0) == 0 and 60_000 <= integer(row['release_ms']) <= 70_000)
    for key in times:
        result[key] = [integer(traffic[key])]
    require(traffic['fault_us'] >= traffic['recovery_ms'] * 1000)
    windows_us = (max(traffic['cold_pair_ms'] * 1000, traffic['first_request_us']),
                  traffic['reactivation_us'], traffic['fault_us'])
    for counter, duration in zip(counters, windows_us, strict=True):
        requests = integer(traffic[counter], 2)
        # Opening and closing writes cannot cover an in-operation slot.
        require(requests >= 2 + duration // 20_000)
        result[counter] = [requests]
    require(traffic['cold_spawn_us'] <= traffic['first_request_us'] < (traffic['cold_pair_ms'] + 1) * 1000)
    result['idle_rss_kib'] = [integer(row['idle_rss_kib'])]
    for key in memory:
        result[key] = [integer(paired[key])]
    pairs = paired['warm_pairs_ns']
    require(isinstance(pairs, list) and len(pairs) == 30)
    require(all(isinstance(pair, list) and len(pair) == 2 for pair in pairs))
    result['warm_native_ns'] = [integer(a) for a, _ in pairs]
    result['warm_assisted_ns'] = [integer(b) for _, b in pairs]
    hz = integer(paired['ticks_per_second'])
    for path in ('native', 'assisted'):
        bulk = paired[path]
        require(isinstance(bulk, dict) and bulk.keys() == {'bytes', 'cpu_ticks', 'elapsed_ns'})
        size = integer(bulk['bytes'])
        require(size == 128 * 1024**2)
        cpu = integer(bulk['cpu_ticks'])
        elapsed = integer(bulk['elapsed_ns'])
        result[path + '_cpu_seconds_per_gib'] = [cpu * 1024**3 / (hz * size)]
        result[path + '_mib_s'] = [size * 1e9 / (elapsed * 1024**2)]
    # Only the synthetic fixture has the same outbound protocol on both paths.
    if mode == MODE:
        result['warm_added_ns'] = [b - a for a, b in pairs]
        a, b = paired['native'], paired['assisted']
        result['throughput_loss_pct'] = [100 * (b['elapsed_ns'] - a['elapsed_ns']) / b['elapsed_ns']]
        result['cpu_increase_pct'] = [100 * (b['cpu_ticks'] - a['cpu_ticks']) / a['cpu_ticks']]
    return result


def public_sample(row, slots, builds, mode=MODE):
    # Never forward raw runner output, even on a successful exit. The build
    # includes a free-form version token; publish only the verified pins.
    if isinstance(row, dict) and row.get('failure') in FAILURES:
        return {'failure': row['failure']}
    try:
        metrics(row, slots, builds, mode)
    except (KeyError, TypeError, ValueError):
        return {'failure': 'invalid sample'}
    return {**row, 'primary': builds[0], 'helper': builds[1] if slots else None}


def timed_sample(row, slots, builds, elapsed_ns, mode=MODE):
    row = public_sample(row, slots, builds, mode)
    if 'failure' in row:
        return row
    minimum = row['native_first_us'] * 1000
    if slots:
        traffic, paired = row['traffic'], row['paired']
        # Startup and first response overlap the concurrent cold pair. All
        # warm requests, transfers, the quiet stream and recovery are serial.
        minimum += max(traffic['cold_pair_ms'] * 1_000_000, traffic['first_request_us'] * 1000)
        minimum += (traffic['warm_us'] + traffic['reactivation_us']) * 1000
        minimum += sum(a + b for a, b in paired['warm_pairs_ns'])
        minimum += paired['native']['elapsed_ns'] + paired['assisted']['elapsed_ns']
        minimum += (62_000 + row['release_ms']) * 1_000_000 + traffic['fault_us'] * 1000
    return row if elapsed_ns >= minimum else {'failure': 'invalid sample'}


def summarize(samples, rounds, builds, mode=MODE):
    groups = []
    for slots in SLOTS:
        values = defaultdict(list)
        reasons = Counter()
        for index in range(rounds):
            if (slots, index) not in samples:
                reasons['missing'] += 1
                continue
            row = public_sample(samples[slots, index], slots, builds, mode)
            if 'failure' in row:
                reasons[row['failure']] += 1
                continue
            result = metrics(row, slots, builds, mode)
            for key, measurements in result.items():
                values[key].extend(measurements)
        quantiles = {k: {f'p{q}': percentile(v, q) for q in (50, 95)} for k, v in values.items()}
        exceeded = [k for k, limit in LIMITS.items() if k in quantiles and quantiles[k]['p95'] > limit]
        enough = mode == MODE and rounds >= 30 and not reasons and (slots == 0 or LIMITS.keys() <= quantiles.keys())
        groups.append({'slots': slots, 'failed_or_missing': reasons.total(), 'failure_counts': reasons,
                       'metrics': quantiles,
                       'exceeded': exceeded, 'within_measured_budgets': enough and not exceeded})
    gap = 'multi-UA protocol coverage' if mode == MODE else 'same-protocol bridge overhead'
    return {'groups': groups, 'rounds': rounds, 'mode': mode, 'pins': builds, 'default_on': False,
            'unverified': ['controlled runner', 'single-kernel baseline', 'complete leak and continuity matrix',
                           gap, 'whole application CPU and memory']}


def trial(binary, slots, mode=MODE):
    env = dict(os.environ, ZEPHYR_BRIDGE_SLOTS=str(slots), ZEPHYR_BRIDGE_MEASURE='1', ZEPHYR_VERIFY_RECLAIM='1')
    try:
        proc = subprocess.run([binary, FIXTURES[mode], '--ignored', '--nocapture',
                               '--test-threads=1'], env=env, capture_output=True, timeout=360)
    except subprocess.TimeoutExpired:
        return {'failure': 'timeout'}
    if proc.returncode:
        output = proc.stderr + b'\n' + proc.stdout
        for stage in STAGES:
            if stage.encode() in output:
                return {'failure': stage}
        if any(marker in output for marker in SAMPLING_ERRORS):
            return {'failure': 'sampling gap'}
        return {'failure': 'fixture'}
    records = [line.partition(b'B16_SAMPLE ')[2] for line in proc.stdout.splitlines() if b'B16_SAMPLE ' in line]
    if len(records) != 1:
        return {'failure': 'sample count'}
    try:
        return parse_record(records[0])
    except (ValueError, RecursionError):
        return {'failure': 'invalid sample'}


def revision(info):
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def distinct_object(items):
    obj = dict(items)
    require(len(items) == len(obj))
    return obj


def parse_record(line):
    require(len(line) < MAX_RECORD)
    record = json.loads(line, object_pairs_hook=distinct_object)
    require(isinstance(record, dict))
    return record


def replay(stream, identity):
    def read():
        line = stream.readline(MAX_RECORD)
        require(line.endswith(b'\n'))
        return parse_record(line[:-1])

    def same(actual, expected):
        # JSON booleans must not stand in for integer counters or vice versa.
        require(json.dumps(actual, sort_keys=True, allow_nan=False)
                == json.dumps(expected, sort_keys=True, allow_nan=False))

    same(read(), identity)
    builds, rounds, mode = identity['pins'], identity['rounds'], identity['mode']
    require(mode in FIXTURES)
    samples = {}
    end = 0
    for index in range(rounds):
        for slots in SLOTS:
            record = read()
            require(isinstance(record, dict) and record.keys() == {
                'round', 'slots', 'start_ns', 'end_ns', 'result'})
            require(integer(record['round'], 0) == index and integer(record['slots'], 0) == slots)
            start = integer(record['start_ns'])
            require(start > end)
            end = integer(record['end_ns'])
            require(end > start)
            row = timed_sample(record['result'], slots, builds, end - start, mode)
            same(record['result'], row)
            samples[slots, index] = row
    summary = summarize(samples, rounds, builds, mode)
    same(read(), summary)
    require(not stream.read(1))
    return summary


def report(summary):
    print(json.dumps(summary))
    if any(g['failed_or_missing'] or g['exceeded'] for g in summary['groups']):
        return 1
    return 0 if all(g['within_measured_budgets'] for g in summary['groups']) else 2


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('test_binary', type=Path)
    parser.add_argument('--rounds', type=int, default=30)
    parser.add_argument('--multi-ua', action='store_true', help='measure Naive selector traffic, not HTTP bridge deltas')
    parser.add_argument('--verify', type=Path, help='recompute a saved JSONL run without executing the fixture')
    args = parser.parse_args()
    if args.rounds < 1 or platform.system() != 'Linux':
        parser.error('requires Linux and positive rounds')
    binary = args.test_binary.resolve(strict=True)
    mode = MULTI_UA if args.multi_ua else MODE
    builds = pins(platform.machine())
    with binary.open('rb') as stream:
        initial = revision(os.fstat(stream.fileno()))
        digest = hashlib.file_digest(stream, 'sha256').hexdigest()
    identity = {'runner_sha256': digest, 'os': platform.release(), 'arch': platform.machine(),
                'rounds': args.rounds, 'pins': builds, 'mode': mode}
    if args.verify:
        try:
            with args.verify.open('rb') as stream:
                summary = replay(stream, identity)
            require(revision(binary.stat()) == initial)
        except (OSError, ValueError, RecursionError):
            print(json.dumps({'evidence': 'invalid', 'default_on': False}))
            return 2
        return report(summary)
    if args.multi_ua and not os.environ.get('ZEPHYR_NAIVE_CERTS'):
        parser.error('run multi-UA measurements under isolated.sh')
    for key in ('ZEPHYR_BRIDGE_LOCAL_IP', 'ZEPHYR_RELEASE_DIR'):
        if not os.environ.get(key):
            parser.error('missing ' + key)
    print(json.dumps(identity), flush=True)
    samples = {}
    for index in range(args.rounds):
        for slots in SLOTS:
            if revision(binary.stat()) != initial:
                raise SystemExit('test binary changed during benchmark')
            start = time.monotonic_ns()
            result = trial(binary, slots, mode)
            end = time.monotonic_ns()
            row = timed_sample(result, slots, builds, end - start, mode)
            if revision(binary.stat()) != initial:
                raise SystemExit('test binary changed during benchmark')
            samples[slots, index] = row
            print(json.dumps({'round': index, 'slots': slots, 'start_ns': start,
                              'end_ns': end, 'result': row}), flush=True)
    return report(summarize(samples, args.rounds, builds, mode))


if __name__ == '__main__':
    raise SystemExit(main())
