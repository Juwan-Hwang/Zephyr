"""Compare two consecutive baseline/candidate idle pairs on one Linux runner."""
import argparse
from fractions import Fraction
import json
from pathlib import Path
import re
from typing import NamedTuple

from idle_tree import summarize


class Window(NamedTuple):
    header: dict
    start: int
    end: int
    cpu: Fraction
    summary: dict


def read_window(path):
    with path.open('rb') as stream:
        header = json.loads(stream.readline())
        if (not isinstance(header, dict) or header.keys() != {'scenario', 'session', 'build', 'hz'}
                or not all(isinstance(header[k], str) and re.fullmatch('[0-9a-f]{64}', header[k])
                           for k in ('scenario', 'session', 'build'))):
            raise ValueError('missing identity')
        rows = [json.loads(stream.readline()) for _ in range(301)]
        summary = summarize(rows, header['hz'])
        if json.loads(stream.readline()) != {'summary': summary} or stream.read(1):
            raise ValueError('inconsistent summary')
    start, end = rows[0]['at_ns'], rows[-1]['at_ns']
    cpu = Fraction((rows[-1]['cpu_ticks'] - rows[0]['cpu_ticks']) * 100 * 10**9,
                   header['hz'] * (end - start))
    return Window(header, start, end, cpu, summary)


def compare(paths):
    first, second, third, fourth = windows = [read_window(path) for path in paths]
    if (first.header != third.header or second.header != fourth.header
            or any(first.header[k] != second.header[k] for k in ('scenario', 'session', 'hz'))
            or first.header['build'] == second.header['build']
            or any(a.end >= b.start for a, b in zip(windows, windows[1:]))):
        raise ValueError('unmatched measurements')
    batches = []
    for baseline, candidate in ((first, second), (third, fourth)):
        pss = baseline.summary['pss_kib']['p95']
        delta = candidate.summary['pss_kib']['p95'] - pss
        cpu = candidate.cpu - baseline.cpu
        exceeded = []
        if delta * 100 > pss * 5 or delta > 10 * 1024:
            exceeded.append('pss')
        if cpu > Fraction(1, 5):
            exceeded.append('cpu')
        batches.append({'baseline': baseline.summary, 'candidate': candidate.summary,
                        'pss_delta_kib': delta, 'pss_delta_pct': delta * 100 / pss,
                        'cpu_delta_points': float(cpu), 'exceeded': exceeded})
    failed = sum(bool(batch['exceeded']) for batch in batches)
    return {'scenario': first.header['scenario'], 'baseline_build': first.header['build'],
            'candidate_build': second.header['build'], 'batches': batches,
            'idle_only': ('within_limits', 'retest', 'blocked')[failed]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('windows', type=Path, nargs=4)
    args = parser.parse_args()
    try:
        report = compare(args.windows)
    except (OSError, ValueError, RecursionError):
        print(json.dumps({'idle_only': 'invalid'}))
        return 2
    print(json.dumps(report))
    return {'within_limits': 0, 'retest': 2, 'blocked': 1}[report['idle_only']]


if __name__ == '__main__':
    raise SystemExit(main())
