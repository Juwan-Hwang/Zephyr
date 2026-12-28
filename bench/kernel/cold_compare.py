"""Recompute two independent cold launch pairs on one Linux runner."""
import argparse
import json
from pathlib import Path
import re
from typing import NamedTuple

from baseline import COLD_LIMIT_NS
from idle_tree import validate_readings


class Window(NamedTuple):
    identity: dict
    start: int
    end: int
    summary: dict


def read_window(path):
    hashes = {'scenario', 'session', 'kernel', 'build'}
    numbers = {'hz', 'round', 'rounds', 'start_ns', 'first_ns', 'attempts'}
    durations = []
    usage = []
    end = 0
    with path.open('rb') as stream:
        for index, line in enumerate(stream, 1):
            row = json.loads(line)
            if (index > 1000 or not isinstance(row, dict) or row.keys() != hashes | numbers | {'usage'}
                    or any(not isinstance(row[k], str) or not re.fullmatch('[0-9a-f]{64}', row[k])
                           for k in hashes)
                    or any(type(row[k]) is not int or not 0 < row[k] < 2**63 for k in numbers)
                    or row['round'] != index or row['hz'] >= 2**32):
                raise ValueError('invalid launch')
            current = {key: row[key] for key in hashes | {'hz', 'rounds'}}
            if index == 1:
                identity, start = current, row['start_ns']
            # Each trial launches a new process tree, with independent CPU counters.
            validate_readings([row['usage']])
            elapsed = row['first_ns'] - row['start_ns']
            if (current != identity or row['start_ns'] <= end or not 0 < elapsed <= COLD_LIMIT_NS
                    or row['usage']['at_ns'] < row['first_ns']):
                raise ValueError('inconsistent launch')
            end = row['usage']['at_ns']
            durations.append(elapsed)
            usage.append(row['usage'])
    count = len(durations)
    if count < 30 or count != identity['rounds']:
        raise ValueError('incomplete window')
    durations.sort()
    summary = {f'p{q}_ns': durations[(count * q + 99) // 100 - 1] for q in (50, 95)}
    summary.update(rounds=count, cpu_seconds=sum(u['cpu_ticks'] for u in usage) / identity['hz'],
                   sampled_rss_kib=max(u['rss_kib'] for u in usage),
                   sampled_pss_kib=max(u['pss_kib'] for u in usage))
    return Window(identity, start, end, summary)


def compare(paths):
    a, b, c, d = windows = [read_window(path) for path in paths]
    if (a.identity != c.identity or b.identity != d.identity or a.identity['build'] == b.identity['build']
            or dict(a.identity, build=b.identity['build']) != b.identity
            or any(left.end >= right.start for left, right in zip(windows, windows[1:]))):
        raise ValueError('unmatched measurements')
    batches = []
    for baseline, candidate in ((a, b), (c, d)):
        old, new = baseline.summary['p95_ns'], candidate.summary['p95_ns']
        batches.append({'baseline': baseline.summary, 'candidate': candidate.summary,
                        'p95_delta_pct': (new - old) * 100 / old, 'exceeded': new * 100 > old * 105})
    failed = sum(batch['exceeded'] for batch in batches)
    return {'scenario': a.identity['scenario'], 'kernel': a.identity['kernel'],
            'baseline_build': a.identity['build'], 'candidate_build': b.identity['build'],
            'batches': batches, 'cold_only': ('within_limits', 'retest', 'blocked')[failed]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('windows', type=Path, nargs=4)
    args = parser.parse_args()
    try:
        report = compare(args.windows)
    except (OSError, ValueError, RecursionError):
        print(json.dumps({'cold_only': 'invalid'}))
        return 2
    print(json.dumps(report))
    return {'within_limits': 0, 'retest': 2, 'blocked': 1}[report['cold_only']]


if __name__ == '__main__':
    raise SystemExit(main())
