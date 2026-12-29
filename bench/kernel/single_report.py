"""Replay two complete idle, warm and cold batches for a single Linux GUI kernel."""
import argparse
import hashlib
import json
from pathlib import Path

import cold_compare
import idle_compare
import traffic_compare


def digest(path):
    with path.open('rb') as stream:
        if not stream.read(1):
            raise ValueError('empty input')
        stream.seek(0)
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def report(directory, baseline, candidate, kernel, scenario):
    expected = {'baseline_build': digest(baseline), 'candidate_build': digest(candidate),
                'kernel': digest(kernel), 'scenario': digest(scenario)}
    if expected['kernel'] in (expected['baseline_build'], expected['candidate_build']):
        raise ValueError('bare kernel')

    def paths(suffix):
        return [directory / f'{name}{suffix}.jsonl' for name in ('base1', 'new1', 'base2', 'new2')]

    tasks = {'idle': idle_compare.compare(paths('')), 'warm': traffic_compare.compare(paths('-load')),
             'cold': cold_compare.compare(paths('-cold'))}
    expected.update(session=tasks['idle']['session'], hz=tasks['idle']['hz'])
    if any(task[key] != value for task in tasks.values() for key, value in expected.items()):
        raise ValueError('different runs or builds')

    # Do not mix tasks measured concurrently, or pair unrelated retests across batches.
    intervals = sorted((i // 2, start, end) for task in tasks.values()
                       for i, (start, end) in enumerate(task['windows_ns']))
    if any(a[2] >= b[1] for a, b in zip(intervals, intervals[1:])):
        raise ValueError('overlapping or interleaved batches')
    exceeded = [[name for name, task in tasks.items() if task['batches'][index]['exceeded']]
                for index in range(2)]
    failures = sum(bool(batch) for batch in exceeded)
    return {**expected, 'tasks': tasks, 'exceeded': exceeded,
            'single_kernel': ('within_limits', 'retest', 'blocked')[failures]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    for key in ('baseline', 'candidate', 'kernel', 'scenario'):
        parser.add_argument('--' + key, required=True, type=Path)
    args = parser.parse_args()
    try:
        result = report(**vars(args))
    except (OSError, ValueError, RecursionError):
        print(json.dumps({'single_kernel': 'invalid'}))
        return 2
    print(json.dumps(result))
    return {'within_limits': 0, 'retest': 2, 'blocked': 1}[result['single_kernel']]


if __name__ == '__main__':
    raise SystemExit(main())
