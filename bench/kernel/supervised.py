"""Run the Linux supervisor fixture serially. This report cannot enable federation."""
import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import tomllib

from federation import percentile


SLOTS = (0, 1, 10, 100)
MODE = 'linux-ordinary-rule-tcp4'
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


def metrics(row, slots, builds):
    require(row['mode'] == MODE and integer(row['slots'], 0) == slots)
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
    require(traffic['reclaimed'] is True and traffic['native_survived'] is True)
    require(integer(row['helpers_reclaimed'], 0) == 0 and 60_000 <= integer(row['release_ms']) <= 70_000)
    for key in ('cold_spawn_us', 'first_request_us', 'recovery_ms', 'cold_pair_ms'):
        result[key] = [integer(traffic[key])]
    require(traffic['cold_spawn_us'] <= traffic['first_request_us'] < (traffic['cold_pair_ms'] + 1) * 1000)
    result['idle_rss_kib'] = [integer(row['idle_rss_kib'])]
    for key in ('primary_peak_kib', 'primary_pss_kib', 'helper_peak_kib', 'helper_pss_kib'):
        result[key] = [integer(paired[key])]
    pairs = paired['warm_pairs_ns']
    require(isinstance(pairs, list) and len(pairs) == 30)
    result['warm_added_ns'] = [integer(b) - integer(a) for a, b in pairs]
    result['warm_native_ns'] = [a for a, _ in pairs]
    result['warm_assisted_ns'] = [b for _, b in pairs]
    hz = integer(paired['ticks_per_second'])
    for path in ('native', 'assisted'):
        bulk = paired[path]
        size = integer(bulk['bytes'])
        require(size == 128 * 1024**2)
        cpu = integer(bulk['cpu_ticks'])
        elapsed = integer(bulk['elapsed_ns'])
        result[path + '_cpu_seconds_per_gib'] = [cpu * 1024**3 / (hz * size)]
        result[path + '_mib_s'] = [size * 1e9 / (elapsed * 1024**2)]
    a, b = paired['native'], paired['assisted']
    result['throughput_loss_pct'] = [100 * (b['elapsed_ns'] - a['elapsed_ns']) / b['elapsed_ns']]
    result['cpu_increase_pct'] = [100 * (b['cpu_ticks'] - a['cpu_ticks']) / a['cpu_ticks']]
    return result


def summarize(samples, rounds, builds):
    groups = []
    for slots in SLOTS:
        values = defaultdict(list)
        failures = 0
        for index in range(rounds):
            try:
                result = metrics(samples[slots, index], slots, builds)
            except (KeyError, TypeError, ValueError):
                failures += 1
                continue
            for key, measurements in result.items():
                values[key].extend(measurements)
        quantiles = {k: {f'p{q}': percentile(v, q) for q in (50, 95)} for k, v in values.items()}
        exceeded = [k for k, limit in LIMITS.items() if k in quantiles and quantiles[k]['p95'] > limit]
        enough = rounds >= 30 and failures == 0 and (slots == 0 or LIMITS.keys() <= quantiles.keys())
        groups.append({'slots': slots, 'failed_or_missing': failures, 'metrics': quantiles,
                       'exceeded': exceeded, 'within_measured_budgets': enough and not exceeded})
    return {'groups': groups, 'rounds': rounds, 'mode': MODE, 'pins': builds, 'default_on': False,
            'unverified': ['controlled runner', 'single-kernel baseline', 'complete leak and continuity matrix',
                           'multi-UA protocol coverage', 'whole application CPU and memory']}


def trial(binary, slots):
    env = dict(os.environ, ZEPHYR_BRIDGE_SLOTS=str(slots), ZEPHYR_BRIDGE_MEASURE='1', ZEPHYR_VERIFY_RECLAIM='1')
    try:
        proc = subprocess.run([binary, 'official_supervised_federation', '--ignored', '--nocapture',
                               '--test-threads=1'], env=env, capture_output=True, timeout=360)
    except subprocess.TimeoutExpired:
        return {'failure': 'timeout'}
    if proc.returncode:
        for stage in ('initial native request', 'first helper request', 'warm request', 'recovery request'):
            if stage.encode() in proc.stderr + proc.stdout:
                return {'failure': stage}
        return {'failure': 'fixture'}
    records = [line.partition(b'B16_SAMPLE ')[2] for line in proc.stdout.splitlines() if b'B16_SAMPLE ' in line]
    if len(records) != 1:
        return {'failure': 'sample count'}
    try:
        return json.loads(records[0])
    except ValueError:
        return {'failure': 'invalid sample'}


def revision(info):
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('test_binary', type=Path)
    parser.add_argument('--rounds', type=int, default=30)
    args = parser.parse_args()
    if args.rounds < 1 or platform.system() != 'Linux':
        parser.error('requires Linux and positive rounds')
    for key in ('ZEPHYR_BRIDGE_LOCAL_IP', 'ZEPHYR_RELEASE_DIR'):
        if not os.environ.get(key):
            parser.error('missing ' + key)
    binary = args.test_binary.resolve(strict=True)
    builds = pins(platform.machine())
    with binary.open('rb') as stream:
        initial = revision(os.fstat(stream.fileno()))
        digest = hashlib.file_digest(stream, 'sha256').hexdigest()
    print(json.dumps({'runner_sha256': digest, 'os': platform.release(), 'arch': platform.machine(),
                      'rounds': args.rounds, 'pins': builds, 'mode': MODE}), flush=True)
    samples = {}
    for index in range(args.rounds):
        for slots in SLOTS:
            if revision(binary.stat()) != initial:
                raise SystemExit('test binary changed during benchmark')
            row = trial(binary, slots)
            if revision(binary.stat()) != initial:
                raise SystemExit('test binary changed during benchmark')
            samples[slots, index] = row
            print(json.dumps({'round': index, 'slots': slots, 'result': row}), flush=True)
    summary = summarize(samples, args.rounds, builds)
    print(json.dumps(summary))
    if any(g['failed_or_missing'] or g['exceeded'] for g in summary['groups']):
        return 1
    return 0 if args.rounds >= 30 else 2


if __name__ == '__main__':
    raise SystemExit(main())
