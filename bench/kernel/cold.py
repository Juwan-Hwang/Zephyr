"""Measure launch to first correct response on an isolated Linux GUI runner."""
import argparse
import json
from pathlib import Path
import socket
import subprocess
import time

from baseline import cold_start
from idle_tree import executable_digest, identity, sample, tree
from loopback import HOST, receiver
from traffic import listener


def measure(command, proxy, node, scenario):
    # Never send a readiness probe to a previous run. No SO_REUSEADDR for
    # this check: even a listener winding down makes the trial inconclusive.
    with socket.socket() as check:
        check.bind((HOST, proxy))
    with receiver(b'D') as direct, receiver(b'A', direct.port, port=node) as source:
        start = time.monotonic_ns()
        with subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL) as process:
            try:
                first, attempts = cold_start(process, proxy, direct.port, start)
                root = Path('/proc') / str(process.pid)
                members = tree(root)
                owner, inode = listener(members, proxy)
                usage = sample(root, members)
                header = identity(root, scenario)
                kernel = executable_digest(owner)
                if (process.poll() is not None or tree(root) != members
                        or listener(members, proxy) != (owner, inode)
                        or direct.connections or source.rejected or source.connections != 1):
                    raise ValueError('invalid ownership or path')
                return {**header, 'kernel': kernel, 'start_ns': start, 'first_ns': first['end'],
                        'attempts': attempts, 'usage': usage}
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
                        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--proxy', type=int, required=True)
    parser.add_argument('--node', type=int, required=True)
    parser.add_argument('--scenario', type=Path, required=True)
    parser.add_argument('--rounds', type=int, default=30)
    parser.add_argument('command', nargs='+')
    args = parser.parse_args()
    if (not 1 <= args.rounds <= 1000 or args.proxy == args.node
            or not all(0 < port < 65536 for port in (args.proxy, args.node))):
        parser.error('invalid rounds or ports')
    for index in range(args.rounds):
        try:
            row = measure(args.command, args.proxy, args.node, args.scenario)
        except (OSError, ValueError, IndexError, KeyError, EOFError, subprocess.SubprocessError) as error:
            print(json.dumps({'round': index + 1, 'failed': type(error).__name__}), flush=True)
            return 1
        print(json.dumps({'round': index + 1, 'rounds': args.rounds, **row}), flush=True)
    return 0 if args.rounds >= 30 else 2


if __name__ == '__main__':
    raise SystemExit(main())
