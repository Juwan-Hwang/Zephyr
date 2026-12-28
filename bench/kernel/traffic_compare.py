"""Check two independent warm load pairs on a single Linux performance runner."""
import argparse
import json
from pathlib import Path
import re

from traffic import BURST, CHUNK, CHUNKS, summarize


def read(path):
    with path.open('rb') as stream:
        header = json.loads(stream.readline())
        hashes = {'scenario', 'session', 'kernel', 'build'}
        if (not isinstance(header, dict) or header.keys() != hashes | {'hz', 'rounds', 'burst', 'bytes'}
                or any(not isinstance(header[k], str) or not re.fullmatch('[0-9a-f]{64}', header[k])
                       for k in hashes)
                or any(type(header[k]) is not int for k in header.keys() - hashes)
                or not 30 <= header['rounds'] <= 1000 or not 0 < header['hz'] < 2**32
                or header['burst'] != BURST or header['bytes'] != len(CHUNK) * CHUNKS):
            raise ValueError('invalid load identity')
        rows = [json.loads(stream.readline()) for _ in range(header['rounds'])]
        result = summarize(rows, header['hz'])
        if json.loads(stream.readline()) != {'summary': result} or stream.read(1):
            raise ValueError('inconsistent summary')
    return header, rows, result


def compare(paths):
    windows = [read(path) for path in paths]
    a, b, c, d = [entry[0] for entry in windows]
    if (a != c or b != d or a['build'] == b['build'] or dict(a, build=b['build']) != b
            or any(first[1][-1]['after']['at_ns'] >= second[1][0]['before']['at_ns']
                   for first, second in zip(windows, windows[1:]))):
        raise ValueError('unmatched runs')
    batches = []
    for baseline, candidate in (windows[:2], windows[2:]):
        base, new = (sum(row['bulk_ns'] for row in run[1]) for run in (baseline, candidate))
        # Compare the integer timings at the nearest-rank percentile, not rounded ms.
        rank = (a['rounds'] * BURST * 95 + 99) // 100
        old_ns, new_ns = (sorted(ns for row in run[1] for ns in row['latency_ns'])[rank - 1]
                          for run in (baseline, candidate))
        exceeded = []
        if new_ns - old_ns > 300_000:
            exceeded.append('request_p95')
        # Equal bytes per run: candidate/base throughput = base/new elapsed time.
        if base * 100 < new * 97:
            exceeded.append('throughput')
        batches.append({'baseline': baseline[2], 'candidate': candidate[2], 'exceeded': exceeded,
                        'latency_delta_ns': new_ns - old_ns, 'throughput_loss_pct': (new - base) * 100 / new})
    failures = sum(bool(batch['exceeded']) for batch in batches)
    return {'scenario': a['scenario'], 'kernel': a['kernel'], 'baseline_build': a['build'],
            'candidate_build': b['build'], 'batches': batches,
            'warm_only': ('within_limits', 'retest', 'blocked')[failures]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('windows', type=Path, nargs=4)
    args = parser.parse_args()
    try:
        report = compare(args.windows)
    except (OSError, ValueError, RecursionError):
        print(json.dumps({'warm_only': 'invalid'}))
        return 2
    print(json.dumps(report))
    return {'within_limits': 0, 'retest': 2, 'blocked': 1}[report['warm_only']]


if __name__ == '__main__':
    raise SystemExit(main())
