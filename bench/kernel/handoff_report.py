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
    invalid = window(rows, begin, ready, sent, ack, stop)
    if (invalid or ack > result['deadline']) and not row.get('sampling_error'):
        raise ValueError('unreported sampling error')
    issue = receiver_error(row)
    if issue == 'MissingReceiver' or (issue and not failed(row)):
        raise ValueError('missing receiver evidence')
    identity = {k: before[k] for k in ('session', 'scenario', 'hz', 'build')}
    return dict(identity, old_kernel=before['kernel'], new_kernel=after['kernel']), start, end


def report(rows, *, linux_unprivileged=False):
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
    # Requests still in flight at apply cannot be attributed to preparation alone.
    preparation = dict(started=0, rounds_without_starts=0, pending_at_apply=0, pending_failed=0)
    for row in rows:
        starts = [r for r in row['requests'] if row['begin'] <= r['start'] < row['prepared']]
        pending = [r for r in starts if r['end'] >= row['sent']]
        preparation['started'] += len(starts)
        preparation['rounds_without_starts'] += not starts
        preparation['pending_at_apply'] += len(pending)
        preparation['pending_failed'] += sum(not r['ok'] for r in pending)
    # A replacement process has independent CPU counters. Only memory is
    # comparable between these endpoint snapshots, not a CPU time difference.
    usage = [row[stage]['usage'] for row in rows for stage in ('before', 'after')]
    result = dict(counts, **identity, preparation=preparation, rounds=len(rows), failed_rounds=len(rows) - len(good),
                  lost_flows=len(rows) - counts['survived'],
                  requests=sum(len(row['requests']) for row in rows),
                  sampling_errors=sum(bool(row.get('sampling_error')) for row in rows),
                  reload_timeouts=sum(row.get('error') == 'ReloadTimeout' for row in rows),
                  late_responses=sum('late_reload_ms' in row for row in rows),
                  late_acks=sum(row['acknowledged'] > row['deadline'] for row in rows),
                  endpoint_rss_max_kib=max(u['rss_kib'] for u in usage),
                  endpoint_pss_max_kib=max(u['pss_kib'] for u in usage),
                  all=stats(rows), success=stats(good))
    if linux_unprivileged:
        if identity['build'] in (identity['old_kernel'], identity['new_kernel']):
            raise ValueError('bare kernels are reference measurements only')
        # A working old core can mask a slow commit in gap_ms alone. Include
        # both clocks, and never infer a pass from the successful subset.
        timings = ('reload_ms', 'gap_ms')
        incomplete = any(key not in row for row in rows for key in timings)
        exceeded = [key for key in timings if result['all'][key] and result['all'][key]['p95'] > 1000]
        result['linux_unprivileged'] = dict(limit_ms=1000, exceeded=exceeded,
                                            complete=not incomplete, passed=not (
                                                incomplete or exceeded or result['failed_rounds']))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--linux-unprivileged', action='store_true',
                        help='also require warm p95 <= 1 s on Linux without TUN or privileged services')
    parser.add_argument('trials', type=Path, nargs='+')
    args = parser.parse_args()
    try:
        result = report([json.loads(path.read_bytes()) for path in args.trials],
                        linux_unprivileged=args.linux_unprivileged)
    except (OSError, ValueError, KeyError, TypeError, RecursionError):
        print(json.dumps({'handoff': 'invalid'}))
        return 2
    print(json.dumps(result))
    if args.linux_unprivileged:
        return int(not result['linux_unprivileged']['passed'])
    return int(result['failed_rounds'] > 0)


if __name__ == '__main__':
    raise SystemExit(main())
