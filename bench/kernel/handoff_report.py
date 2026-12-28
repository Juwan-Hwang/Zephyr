"""Recompute closed-network handoff results from chronological raw trials."""
import argparse
import json
from pathlib import Path
import re

from baseline import handoff
from handoff import ACK_LIMIT, failed, receiver_error, window
from idle_tree import validate_readings

TIMINGS = ('prepare_ms', 'ack_ms', 'reload_ms', 'gap_ms', 'late_reload_ms', 'late_gap_ms')


def uint(value):
    if type(value) is not int or not 0 <= value < 2**63:
        raise ValueError('invalid counter')
    return value


def check(row):
    if 'driver_error' in row or 'failed' in row:
        raise ValueError('incomplete driver run')
    before, after = row['before'], row['after']
    for snap in (before, after):
        validate_readings([snap['usage']])
        if not uint(snap['hz']) or any(not re.fullmatch('[0-9a-f]{64}', snap[key])
                                       for key in ('scenario', 'session', 'build', 'kernel')):
            raise ValueError('invalid build identity')
    if any(before[k] != after[k] for k in ('scenario', 'session', 'build', 'hz')):
        raise ValueError('GUI changed')
    start, end = before['usage']['at_ns'], after['usage']['at_ns']
    begin, ready, sent, ack, stop = (uint(row[key]) for key in (
        'begin', 'prepared', 'sent', 'acknowledged', 'stopped'))
    if not start < begin <= ready <= sent <= ack <= stop <= end or type(row['survived']) is not bool:
        raise ValueError('invalid interval')
    for key in ('old_connections', 'new_connections', 'failures', 'bypass', 'rejected',
                'preparation_failures', 'timeouts'):
        uint(row[key])
    rows = row['requests']
    if not isinstance(rows, list) or not rows:
        raise ValueError('missing requests')
    for r in rows:
        if (not start <= uint(r['due']) <= uint(r['start']) <= uint(r['end']) <= end
                or r['route'] not in ('A', 'B', 'D', 'failed')
                or (r['route'] == 'failed') != (r['failure'] is not None)):
            raise ValueError('invalid request')
    result = handoff([dict(r) for r in rows], sent, ack, sent + ACK_LIMIT * 1_000_000_000)
    result.update(prepare_ms=(ready - begin) / 1e6, ack_ms=(ack - sent) / 1e6,
                  preparation_failures=sum(begin <= r['end'] < sent and r['route'] != 'A' for r in rows),
                  timeouts=sum(r['failure'] == 'TimeoutError' for r in rows))
    if any(row.get(k) != result.get(k) or (k in row) != (k in result)
           for k in (*result, 'error', *TIMINGS)):
        raise ValueError('contradictory timings')
    invalid = window(rows, begin, sent, ack, stop)
    if (invalid or ack > result['deadline']) and not row.get('sampling_error'):
        raise ValueError('unreported sampling error')
    issue = receiver_error(row)
    if issue == 'MissingReceiver' or (issue and not failed(row)):
        raise ValueError('missing receiver evidence')
    identity = {k: before[k] for k in ('session', 'scenario', 'hz', 'build')}
    return dict(identity, old_kernel=before['kernel'], new_kernel=after['kernel']), start, end


def report(rows):
    identity = None
    previous = 0
    for row in rows:
        current, start, previous_end = check(row)
        if start <= previous or (identity is not None and current != identity):
            raise ValueError('replayed or unmatched trial')
        identity, previous = current, previous_end
    if len(rows) < 30:
        raise ValueError('incomplete batch')

    def stats(group):
        output = {}
        for key in TIMINGS:
            values = sorted(row[key] for row in group if key in row)
            output[key] = {f'p{q}': values[(len(values) * q + 99) // 100 - 1] for q in (50, 95)} if values else None
        return output

    good = [row for row in rows if not failed(row)]
    counts = {k: sum(row[k] for row in rows) for k in ('failures', 'timeouts', 'preparation_failures',
                                                      'survived', 'bypass', 'rejected')}
    return dict(counts, **identity, rounds=len(rows), failed_rounds=len(rows) - len(good),
                reload_timeouts=sum(row.get('error') == 'ReloadTimeout' for row in rows),
                late_responses=sum('late_reload_ms' in row for row in rows),
                late_acks=sum(row['acknowledged'] > row['deadline'] for row in rows),
                all=stats(rows), success=stats(good))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('trials', type=Path, nargs='+')
    args = parser.parse_args()
    try:
        result = report([json.loads(path.read_bytes()) for path in args.trials])
    except (OSError, ValueError, KeyError, TypeError, RecursionError):
        print(json.dumps({'handoff': 'invalid'}))
        return 2
    print(json.dumps(result))
    return int(result['failed_rounds'] > 0)


if __name__ == '__main__':
    raise SystemExit(main())
