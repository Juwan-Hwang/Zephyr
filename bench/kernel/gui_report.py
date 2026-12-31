"""Compare one matched Linux task across GUIs, independently of release gates."""
import argparse
import json
from pathlib import Path
import re

import cold_compare
import handoff_report
import idle_compare
from single_report import digest
import traffic_compare


APPS = ('zephyr', 'clash-verge-rev', 'mihomo-party', 'v2rayn', 'gui-for-cores', 'hiddify')
TASKS = ('idle', 'warm', 'cold', 'handoff')


def read(task, path):
    if task == 'idle':
        window = idle_compare.read_window(path)
        return window.header, (window.start, window.end), window.summary
    if task == 'cold':
        window = cold_compare.read_window(path)
        return window.identity, (window.start, window.end), window.summary
    if task == 'warm':
        header, rows, summary = traffic_compare.read(path)
        return header, (rows[0]['before']['at_ns'], rows[-1]['after']['at_ns']), summary
    if task != 'handoff':
        raise ValueError('invalid task')
    rows = [json.loads(file.read_bytes()) for file in sorted(path.glob('*.json'))]
    summary = handoff_report.report(rows)
    header = {key: summary[key] for key in ('build', 'session', 'hz', 'scenario', 'rounds', 'new_kernel')}
    header['kernel'] = summary['old_kernel']
    return header, (rows[0]['before']['usage']['at_ns'], rows[-1]['after']['usage']['at_ns']), summary


def metrics(task, data):
    if task == 'idle':
        return {'pss_p95_kib': data['pss_kib']['p95'], 'cpu_one_core_pct': data['cpu_one_core_pct']}
    if task == 'warm':
        return {'request_p95_ms': data['request_ms']['p95'], 'median_mib_s': data['mib_s']['p50'],
                'cpu_seconds': data['cpu_seconds'], 'sampled_pss_peak_kib': data['sampled_pss_peak_kib']}
    if task == 'cold':
        return {key: data[key] for key in ('p95_ns', 'cpu_seconds', 'sampled_pss_kib')}
    return {key + '_p95': data['all'][key]['p95'] for key in ('reload_ms', 'gap_ms')}


def comparison(task, apps):
    values = {name: metrics(task, app['summary']) for name, app in apps.items()}
    zephyr = values.pop('zephyr')
    result = {}
    for key, measured in zephyr.items():
        best = (max if key == 'median_mib_s' else min)(row[key] for row in values.values())
        result[key] = {'best_peers': [name for name, row in values.items() if row[key] == best],
                       'peer_value': best, 'zephyr_minus_peer': measured - best}
    return result


def report(task, scenario, kernel, apps, new_kernel=None):
    if (task == 'handoff') != (new_kernel is not None):
        raise ValueError('handoff requires both kernels')
    expected = {'scenario': digest(scenario), 'kernel': digest(kernel)}
    if new_kernel is not None:
        expected['new_kernel'] = digest(new_kernel)
    builds = {expected['kernel'], expected.get('new_kernel')}
    windows = []
    measured = {}
    for name, version, binary, path in apps:
        if (name not in APPS or name in measured
                or not re.fullmatch(r'v?[0-9]{1,8}(?:\.[0-9]{1,8}){1,3}', version)):
            raise ValueError('invalid GUI descriptor')
        header, interval, summary = read(task, Path(path))
        build = digest(Path(binary))
        if build in builds or header.pop('build') != build:
            raise ValueError('bare, duplicate or mismatched build')
        # Same workload, kernel(s), boot session, clock and sample count.
        if not measured:
            if any(header[key] != value for key, value in expected.items()):
                raise ValueError('mismatched scenario or kernel')
            expected = header
        elif header != expected:
            raise ValueError('unmatched measurements')
        builds.add(build)
        windows.append(interval)
        measured[name] = dict(version=version, build=build, window_ns=interval, summary=summary)
    windows.sort()
    if 'zephyr' not in measured or any(a[1] >= b[0] for a, b in zip(windows, windows[1:])):
        raise ValueError('missing Zephyr or overlapping windows')
    failed = [name for name, app in measured.items() if app['summary'].get('failed_rounds')]
    status = 'failed' if failed else 'matched' if len(measured) > 1 else 'no_peer'
    return dict(task=task, status=status, identity=expected, measured=measured, failed=failed,
                unmeasured=[name for name in APPS if name not in measured],
                comparison=comparison(task, measured) if status == 'matched' else None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('task', choices=TASKS)
    parser.add_argument('--scenario', type=Path, required=True)
    parser.add_argument('--kernel', type=Path, required=True)
    parser.add_argument('--new-kernel', type=Path)
    parser.add_argument('--app', dest='apps', action='append', nargs=4, required=True,
                        metavar=('NAME', 'VERSION', 'BINARY', 'SAMPLES'))
    args = parser.parse_args()
    try:
        result = report(**vars(args))
    except (OSError, ValueError, TypeError, KeyError, IndexError, RecursionError):
        print(json.dumps({'task': args.task, 'status': 'invalid', 'comparison': None}))
        return 2
    print(json.dumps(result))
    return {'matched': 0, 'failed': 1, 'no_peer': 2}[result['status']]


if __name__ == '__main__':
    raise SystemExit(main())
