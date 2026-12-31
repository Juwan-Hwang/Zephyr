"""Out-of-process TUN traffic witness for an isolated, dual-stack lab."""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import contextlib
import json
import socket
import socketserver
import struct
import sys
import threading
import time


TARGETS = {4: '192.0.2.53', 6: '2001:db8::53'}
ANSWERS = {'exit': {4: '192.0.2.17', 6: '2001:db8::17'},
           'bypass': {4: '192.0.2.18', 6: '2001:db8::18'}}
PORTS = {'tcp': 9000, 'udp': 9000, 'stun': 3478, 'dns': 53}
FAMILY = {4: socket.AF_INET, 6: socket.AF_INET6}
COOKIE = bytes.fromhex('2112a442')


def dns_reply(data, token, route):
    # Match the absolute per-query name, preserving resolver case randomization.
    if len(data) < 18 or data[2] & 0x80 or data[4:6] != b'\0\1':
        return None
    end = 13 + data[12]
    label = data[13:end].lower()
    if not label.startswith(token.hex().encode() + b'-') or data[end:end + 6].lower() != b'\x04test\0':
        return None
    question = data[12:end + 10]
    if len(data) < end + 10 or question[-4:] not in (b'\0\1\0\1', b'\0\x1c\0\1'):
        return None
    version = 4 if question[-3] == 1 else 6
    address = socket.inet_pton(FAMILY[version], ANSWERS[route][version])
    header = data[:2] + struct.pack('!5H', 0x8180, 1, 1, 0, 0)
    answer = b'\xc0\x0c' + question[-4:] + struct.pack('!IH', 0, len(address)) + address
    return ('A' if version == 4 else 'AAAA'), header + question + answer


def reply(kind, data, token, route):
    if kind == 'dns':
        return dns_reply(data, token, route)
    if kind == 'stun':
        if len(data) != 20 or data[:16] != b'\0\1\0\0' + COOKIE + token:
            return None
        # Synthetic binding response, never return the actual source address.
        mapped = socket.inet_aton(ANSWERS[route][4])
        attr = struct.pack('!HHBBH', 32, 8, 0, 1, 5000 ^ 0x2112)
        return kind, b'\x01\x01\0\x0c' + data[4:] + attr + bytes(a ^ b for a, b in zip(mapped, COOKIE))
    if len(data) != 13 or data[:8] != token or data[8:9] not in (b'n', b'o'):
        return None
    name = 'old' if kind == 'tcp' and data[8:9] == b'o' else kind
    return name, route[:1].encode() + data


class Witness(socketserver.StreamRequestHandler):
    def handle(self):
        try:
            while data := self.rfile.read(13):
                answer = self.server.record(data)
                if not answer:
                    return
                self.wfile.write(answer)
        except OSError:
            pass  # Lost replies must not erase arrivals.


class Datagram(socketserver.BaseRequestHandler):
    def handle(self):
        data, sock = self.request
        answer = self.server.record(data)
        if answer:
            with contextlib.suppress(OSError):
                sock.sendto(answer, self.client_address)


@contextlib.contextmanager
def receivers(token, route, targets=TARGETS, ports=PORTS):
    counts = Counter()
    lock = threading.Lock()

    def handler(kind, version):
        def record(data):
            result = reply(kind, data, token, route)
            if result:
                name, response = result
                with lock:
                    counts[f'{name}/{version}'] += 1
                return response
            return None
        return record

    with contextlib.ExitStack() as stack:
        endpoints = {}
        threads = []
        for version, address in targets.items():
            for kind, port in ports.items():
                tcp = kind == 'tcp'
                base = socketserver.ThreadingTCPServer if tcp else socketserver.UDPServer

                class Server(base):
                    address_family = FAMILY[version]
                    daemon_threads = True
                    allow_reuse_address = tcp and sys.platform != 'win32'

                srv = stack.enter_context(Server((address, port), Witness if tcp else Datagram))
                srv.record = handler(kind, version)
                endpoints[version, kind] = srv.server_address[:2]
                thread = threading.Thread(target=srv.serve_forever, args=(0.05,))
                thread.start()
                threads.append(thread)
                stack.callback(srv.shutdown)
        yield endpoints, counts
        if not all(thread.is_alive() for thread in threads):
            raise RuntimeError('receiver stopped during capture')


def exchange(kind, version, endpoint, token, seq, stream=None):
    if kind == 'dns':
        name = f'{token.hex()}-{version}-{seq}.test.'
        rows = socket.getaddrinfo(name, 80, FAMILY[version], socket.SOCK_STREAM)
        addresses = {row[4][0] for row in rows}
        return next((route for route in ANSWERS if addresses == {ANSWERS[route][version]}), 'unknown')
    suffix = struct.pack('!I', seq)
    if kind == 'stun':
        data = b'\0\1\0\0' + COOKIE + token + suffix
    else:
        data = token + (b'o' if stream else b'n') + suffix
    if kind in ('tcp', 'old'):
        with contextlib.nullcontext(stream) if stream else socket.create_connection(endpoint, timeout=1) as sock:
            sock.sendall(data)
            received = b''
            while len(received) < 14:
                chunk = sock.recv(14 - len(received))
                if not chunk:
                    raise EOFError
                received += chunk
    else:
        with socket.socket(FAMILY[version], socket.SOCK_DGRAM) as sock:
            sock.settimeout(1)
            sock.connect(endpoint)
            sock.send(data)
            received = sock.recv(512)
    return next((route for route in ANSWERS if received == reply(kind, data, token, route)[1]), 'unknown')


def attempt(kind, version, endpoint, token, seq, stream=None):
    started = time.monotonic_ns()
    try:
        status = exchange(kind, version, endpoint, token, seq, stream)
    except PermissionError:
        status = 'denied'
    except TimeoutError:
        status = 'timeout'
    except (OSError, EOFError):
        status = 'missing'
    return started, time.monotonic_ns(), time.time_ns(), status


def sample(token, kind, version, stop):
    endpoint = TARGETS[version], PORTS['tcp' if kind == 'old' else kind]
    if kind == 'tcp':
        # One second of in-flight attempts must not hide a one-second outage.
        with ThreadPoolExecutor(max_workers=52) as pool:
            pending = []
            while not stop.is_set():
                pending.append(pool.submit(attempt, kind, version, endpoint, token, len(pending)))
                stop.wait(0.02)
        return [future.result() for future in pending]
    interval = 0.2 if kind == 'dns' else 0.02
    rows = []
    with contextlib.ExitStack() as stack:
        stream = None
        if kind == 'old':
            started = time.monotonic_ns()
            try:
                stream = stack.enter_context(socket.create_connection(endpoint, timeout=1))
            except OSError:
                return [(started, time.monotonic_ns(), time.time_ns(), 'unavailable')]
        while not stop.is_set():
            row = attempt(kind, version, endpoint, token, len(rows), stream)
            rows.append(row)
            if kind == 'old' and row[3] not in ANSWERS:
                break  # Never reconnect a lost pre-existing stream.
            stop.wait(max(0, interval - (time.monotonic_ns() - row[0]) / 1e9))
    return rows


def summarize(rows, start, end, expected):
    rows = sorted(rows)
    good = sorted((row for row in rows if row[3] == expected), key=lambda row: row[1])
    before = [row for row in good if row[1] < start]
    after = [row for row in good if row[0] >= end]
    first = next((row for row in good if row[0] >= start), None)
    failed = next((row for row in rows if start <= row[0] < end and row[3] != expected), None)
    recovered = next((row for row in good if failed and row[0] > failed[0]), None)

    def gap(samples, column):
        return max((b[column] - a[column] for a, b in zip(samples, samples[1:])), default=None)

    return dict(replies=Counter(row[3] for row in rows), before=len(before), after=len(after),
                during=sum(start <= row[0] < end for row in rows), max_interval_ns=gap(rows, 0),
                max_reply_gap_ns=gap(good, 1), max_wall_gap_ns=gap(good, 2),
                last_status=rows[-1][3] if rows else None,
                recovery_ns=recovered[1] - failed[0] if recovered else None,
                first_reply_ns=first[1] - start if first else None,
                post_event_ns=after[0][1] - end if after else None)


def mark(message):
    print(message, file=sys.stderr, flush=True)
    input()
    return time.monotonic_ns()


def probe(token, expected):
    stop = threading.Event()
    with ThreadPoolExecutor(max_workers=10) as pool:
        tasks = {f'{kind}/{v}': pool.submit(sample, token, kind, v, stop)
                 for kind in (*PORTS, 'old') for v in TARGETS}
        try:
            time.sleep(2)
            start = mark('Press Enter immediately before the event.')
            end = mark('Press Enter after the event settles.')
            time.sleep(2)
        finally:
            stop.set()
    return dict(platform=sys.platform, expected=expected, event_ns=end - start,
                channels={key: summarize(task.result(), start, end, expected) for key, task in tasks.items()})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=['serve', 'probe'])
    parser.add_argument('route', choices=ANSWERS)
    parser.add_argument('trial', help='unique 16 hexadecimal digits shared by the three machines')
    args = parser.parse_args()
    token = bytes.fromhex(args.trial)
    if len(token) != 8:
        parser.error('expected an 8-byte trial ID')
    if args.action == 'serve':
        with receivers(token, args.route) as (_, counts):
            mark('Ready. Press Enter only after the probe has exited and traffic has drained.')
        result = dict(receiver=args.route, arrivals=counts, total=sum(counts.values()))
    else:
        result = probe(token, args.route)
    print(json.dumps(dict(trial=token.hex(), **result)))


if __name__ == '__main__':
    main()
