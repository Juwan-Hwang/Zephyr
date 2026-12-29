"""Observe one Linux GUI transition with independent loopback traffic."""
import argparse
from collections import Counter
import json
from pathlib import Path
import subprocess
import threading
import time

from baseline import PERIOD, clock, confirmed, coverage, handoff, tick
from idle_tree import executable_digest, identity, listener, sample, tree
from loopback import TIMEOUT, receiver, request, tunnel

ACK_LIMIT = 10
APPLY_OBSERVATION = 45


def snapshot(root, proxy, scenario):
    members = tree(root)
    owner, inode = listener(members, proxy)
    info = identity(root, scenario)
    kernel = executable_digest(owner)
    usage = sample(root, members)
    if listener(members, proxy) != (owner, inode):
        raise ValueError('unstable proxy')
    return {**info, 'kernel': kernel, 'usage': usage}, members[root]


def window(rows, begin, prepared, sent, ack, stop):
    if not any(r['end'] <= begin and r['route'] == 'A' for r in rows):
        return 'MissingBeforePreparation'
    # A tick due during preparation may only start once the driver returns.
    if prepared - begin >= PERIOD and not any(begin <= r['start'] < prepared for r in rows):
        return 'MissingPreparationSample'
    return coverage(rows, sent, ack, stop)


def receiver_error(row):
    # The original persistent A tunnel is not a tick. A timed-out request
    # may have reached its receiver even without a reply at the client.
    routes = Counter(r['route'] for r in row['requests'])
    expected = (1 + routes['A'], routes['B'], routes['D'])
    actual = (row['old_connections'], row['new_connections'], row['bypass'])
    if any(count < minimum for count, minimum in zip(actual, expected)):
        return 'MissingReceiver'
    if not row['failures'] and actual != expected:
        return 'UnexpectedTraffic'
    return None


def observe(proxy, dest, action):
    pending = []
    stop = threading.Event()
    failure = None
    begin = prepared = sent = None
    survived = False
    with tunnel(proxy, dest) as old:
        if request(old) != 'A':
            raise ValueError('wrong initial route')
        worker = threading.Thread(target=tick, args=(proxy, dest, pending, stop))
        worker.start()
        try:
            stage = 'warmup'
            until = time.monotonic() + TIMEOUT
            while not any(f.done() and f.result()['route'] == 'A' for f in tuple(pending)):
                if time.monotonic() >= until:
                    raise TimeoutError
                time.sleep(0.005)
            time.sleep(0.12)
            begin = clock()
            stage = 'prepare'
            action(stage)
            prepared = clock()
            # The established flow must still reach A before committing.
            stage = 'old_flow'
            if request(old) != 'A':
                raise ValueError('lost during preparation')
            stage = 'apply'
            sent = clock()
            deadline = sent + ACK_LIMIT * 1_000_000_000
            action(stage)
            ack = clock()
            while clock() < deadline:
                if any(f.done() and confirmed(f.result(), ack, deadline) for f in tuple(pending)):
                    break
                time.sleep(0.005)
            time.sleep(0.12)
        except (OSError, ValueError, EOFError, subprocess.SubprocessError) as error:
            failure = {'stage': stage, 'failed': type(error).__name__}
        finally:
            try:
                survived = request(old) == 'A'
            except (OSError, ValueError, EOFError):
                pass
            stopped = clock()
            stop.set()
            worker.join()
    rows = [future.result() for future in pending]
    if failure:
        return dict(failure, begin=begin, prepared=prepared, sent=sent, stopped=stopped,
                    survived=survived, requests=rows, failures=sum(r['route'] != 'A' for r in rows))
    result = handoff(rows, sent, ack, deadline)
    result.update(begin=begin, prepared=prepared, stopped=stopped, survived=survived,
                  prepare_ms=(prepared - begin) / 1e6, ack_ms=(ack - sent) / 1e6,
                  preparation_failures=sum(begin <= r['end'] < sent and r['route'] != 'A'
                                           for r in rows),
                  timeouts=sum(r['failure'] == 'TimeoutError' for r in rows))
    invalid = window(rows, begin, prepared, sent, ack, stopped)
    if invalid or ack > deadline:
        result['sampling_error'] = invalid or 'LateAck'
    return result


def measure(root, proxy, old_port, new_port, scenario, action):
    before, start = snapshot(root, proxy, scenario)
    # The last old-flow request precedes apply. Keep the receiver alive even
    # through a late acknowledgement and the final survival check.
    idle = APPLY_OBSERVATION + ACK_LIMIT + TIMEOUT
    with receiver(b'D') as direct, receiver(b'A', direct.port, port=old_port, idle_timeout=idle) as a, \
            receiver(b'B', direct.port, port=new_port) as b:
        row = observe(proxy, direct.port, action)
        try:
            after, current = snapshot(root, proxy, scenario)
            if start != current or any(before[k] != after[k] for k in ('scenario', 'session', 'build', 'hz')):
                raise ValueError('GUI replaced')
            row['after'] = after
        except (ValueError, OSError, IndexError, KeyError) as error:
            row['ownership_error'] = type(error).__name__
        row.update(before=before, bypass=direct.connections, rejected=a.rejected + b.rejected,
                   old_connections=a.connections, new_connections=b.connections)
        if invalid := receiver_error(row):
            row.setdefault('sampling_error', invalid)
        return row


def failed(row):
    return not row['survived'] or any(row.get(k) for k in (
        'failed', 'error', 'sampling_error', 'ownership_error', 'failures', 'preparation_failures',
        'bypass', 'rejected', 'driver_error'))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('pid', type=int)
    parser.add_argument('--proxy', type=int, required=True)
    parser.add_argument('--old', type=int, required=True)
    parser.add_argument('--new', type=int, required=True)
    parser.add_argument('--scenario', type=Path, required=True)
    parser.add_argument('--driver', type=Path, required=True)
    args = parser.parse_args()
    ports = {args.proxy, args.old, args.new}
    if len(ports) != 3 or not all(0 < p < 65536 for p in ports) or not args.driver.is_absolute():
        parser.error('expected three distinct ports and an absolute driver path')

    def action(stage):
        subprocess.run([args.driver, stage], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=ACK_LIMIT, check=True)

    try:
        row = measure(Path('/proc') / str(args.pid), args.proxy, args.old, args.new, args.scenario, action)
    except (OSError, EOFError, KeyError, IndexError, ValueError, subprocess.SubprocessError) as error:
        print(json.dumps({'failed': type(error).__name__}))
        return 1
    print(json.dumps(row))
    return int(failed(row))


if __name__ == '__main__':
    raise SystemExit(main())
