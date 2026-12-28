"""Linux warm single-kernel load, independent of the GUI and its controller."""
import argparse
import json
import math
import os
from pathlib import Path
import time

from idle_tree import executable_digest, identity, sample, tree, validate_readings
from loopback import Receiver, REQUEST, RESPONSE, receive, receiver, request, tunnel

CHUNK = bytes(range(256)) * 256
CHUNKS = 2048
BURST = 30
LOAD = REQUEST.replace(b'/test', b'/bulk')
clock = time.monotonic_ns


class Source(Receiver):
    def respond(self, stream):
        command = receive(stream, len(REQUEST))
        if command == LOAD:
            for _ in range(CHUNKS):
                stream.sendall(CHUNK)
        elif command == REQUEST:
            stream.sendall(RESPONSE + self.server.label)
        else:
            raise ValueError('invalid request')


def listener(members, port):
    # Do not attribute an external service or another application's traffic
    # to a GUI tree. Only an exclusive IPv4 loopback listener is comparable.
    lines = Path('/proc/net/tcp').read_bytes().splitlines()[1:]
    address = f'0100007F:{port:04X}'.encode()
    sockets = [row[9] for row in map(bytes.split, lines) if row[1] == address and row[3] == b'0A']
    if len(sockets) != 1:
        raise ValueError('no unique loopback listener')
    for proc in members:
        for fd in (proc / 'fd').iterdir():
            try:
                target = os.readlink(bytes(fd))
            except FileNotFoundError:
                continue
            if target == b'socket:[' + sockets[0] + b']':
                return proc, sockets[0]
    raise ValueError('unowned listener')


def load(proxy, destination):
    latency = []
    for _ in range(BURST):
        start = clock()
        with tunnel(proxy, destination) as stream:
            if request(stream) != 'A':
                raise ValueError('wrong route')
            latency.append(clock() - start)
    with tunnel(proxy, destination) as stream:
        start = clock()
        stream.sendall(LOAD)
        for _ in range(CHUNKS):
            if receive(stream, len(CHUNK)) != CHUNK:
                raise ValueError('wrong payload')
        elapsed = clock() - start
        if stream.recv(1):
            raise ValueError('extra payload')
    return {'latency_ns': latency, 'bulk_ns': elapsed}


def summarize(rows, hz):
    def stats(values):
        ordered = sorted(values)
        return {f'p{p}': ordered[math.ceil(len(ordered) * p / 100) - 1] for p in (50, 95)}

    for index, row in enumerate(rows, 1):
        if (not isinstance(row, dict) or row.keys() != {'round', 'before', 'after', 'bulk_ns', 'latency_ns'}
                or type(row['round']) is not int or row['round'] != index
                or not isinstance(row['latency_ns'], list) or len(row['latency_ns']) != BURST
                or any(type(ns) is not int or not 0 < ns < 2**63
                       for ns in [row['bulk_ns'], *row['latency_ns']])):
            raise ValueError('invalid round')
    usage = [row[k] for row in rows for k in ('before', 'after')]
    validate_readings(usage)
    for row in rows:
        if sum(row['latency_ns']) + row['bulk_ns'] > row['after']['at_ns'] - row['before']['at_ns']:
            raise ValueError('impossible timings')
    before, after = usage[0], usage[-1]
    return {'rounds': len(rows), 'request_ms': stats(ns / 1e6 for r in rows for ns in r['latency_ns']),
            'mib_s': stats(CHUNKS * len(CHUNK) * 1e9 / (r['bulk_ns'] * 2**20) for r in rows),
            'cpu_seconds': (after['cpu_ticks'] - before['cpu_ticks']) / hz,
            'sampled_rss_peak_kib': max(r['rss_kib'] for r in usage),
            'sampled_pss_peak_kib': max(r['pss_kib'] for r in usage)}


def measure(root, proxy, node, scenario, rounds):
    members = tree(root)
    if root.parent / str(os.getpid()) in members:
        raise ValueError('sampler inside measured tree')
    owner, inode = listener(members, proxy)
    header = identity(root, scenario)
    kernel = executable_digest(owner)
    yield {**header, 'kernel': kernel, 'rounds': rounds, 'bytes': len(CHUNK) * CHUNKS, 'burst': BURST}
    rows = []
    with receiver(b'D') as direct, receiver(b'A', direct.port, port=node, handler=Source) as source:
        for index in range(rounds):
            before = sample(root, members)
            data = load(proxy, direct.port)
            after = sample(root, members)
            if (direct.connections or source.rejected or source.connections != (index + 1) * (BURST + 1)
                    or listener(members, proxy) != (owner, inode)):
                raise ValueError('unexpected traffic or change of owner')
            rows.append({'round': index + 1, 'before': before, 'after': after, **data})
            yield rows[-1]
    if identity(root, scenario) != header or executable_digest(owner) != kernel or tree(root) != members:
        raise ValueError('identity changed')
    yield {'summary': summarize(rows, header['hz'])}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('pid', type=int)
    parser.add_argument('--proxy', type=int, required=True)
    parser.add_argument('--node', type=int, required=True)
    parser.add_argument('--scenario', type=Path, required=True)
    parser.add_argument('--rounds', type=int, default=30)
    args = parser.parse_args()
    if (not 1 <= args.rounds <= 1000 or args.proxy == args.node
            or not all(0 < port < 65536 for port in (args.proxy, args.node))):
        parser.error('invalid rounds or ports')
    try:
        for item in measure(Path('/proc') / str(args.pid), args.proxy, args.node, args.scenario, args.rounds):
            print(json.dumps(item), flush=True)
    except (OSError, EOFError, IndexError, KeyError, ValueError) as error:
        print(json.dumps({'failed': type(error).__name__}))
        return 1
    return 0 if args.rounds >= 30 else 2


if __name__ == '__main__':
    raise SystemExit(main())
