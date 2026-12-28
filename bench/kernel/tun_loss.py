"""Packet-level Linux policy-routing fixture. Invoked only by tun_loss.sh."""
import errno
import fcntl
import json
import os
import select
import socket
import struct
import sys
import time


def attach(fd, name):
    # TUNSETIFF, IFF_TUN | IFF_NO_PI: read IP packets without Ethernet frames.
    fcntl.ioctl(fd, 0x400454ca, struct.pack('16sH22x', name, 0x1001))
    os.set_blocking(fd, False)


def requests(seq):
    yield 9000, b'zephyr' + struct.pack('!H', seq)
    for kind in (1, 28):
        header = struct.pack('!6H', seq, 0x100, 1, 0, 0, 0)
        yield 53, header + b'\x03tun\x07invalid\0' + struct.pack('!HH', kind, 1)
    yield 3478, struct.pack('!HHI', 1, 0, 0x2112a442) + seq.to_bytes(12, 'big')


def receive(fd):
    packet = os.read(fd, 65535)
    if packet[0] >> 4 == 4:
        dst, protocol, offset = packet[16:20], packet[9], (packet[0] & 15) * 4
    else:
        dst, protocol, offset = packet[24:40], packet[6], 40
    if protocol != socket.IPPROTO_UDP:
        return None  # e.g. IPv6 interface notifications
    src_port, dst_port, length, _ = struct.unpack_from('!4H', packet, offset)
    if offset + length != len(packet):
        raise ValueError('bad UDP length')
    return dst, src_port, dst_port, packet[offset + 8:]


def probe(stage, seq, sockets, tun, wan):
    started = time.monotonic_ns()
    pending = set()
    blocked = 0
    for address, clients in sockets:
        for port, payload in requests(seq):
            client = clients[port]
            try:
                client.send(payload)
            except OSError as error:
                if stage != 'lost' or error.errno != errno.EACCES:
                    raise
                blocked += 1
            else:
                pending.add((address, client.getsockname()[1], port, payload))
    receiver = wan if stage in ('misrouted', 'released') else tun
    if (blocked, len(pending)) != ((8, 0) if stage == 'lost' else (0, 8)):
        raise RuntimeError(f'{stage}: missing delivery or explicit block')
    count = len(pending)
    delivered = None
    deadline = time.monotonic() + 1
    while True:
        ready, _, _ = select.select([wan] if tun is None else [tun, wan], [], [],
                                    0.05 if not pending else 0.5)
        if not ready and not pending:
            break
        if time.monotonic() > deadline:
            raise TimeoutError(stage, [(len(dst), port) for dst, _, port, _ in pending])
        for fd in ready:
            event = receive(fd)
            if event is None:
                continue
            if fd != receiver or event not in pending:
                raise RuntimeError(f'{stage}: unexpected arrival on fd {fd}')
            pending.remove(event)
            if not pending:
                delivered = time.monotonic_ns() - started
    print(json.dumps(dict(stage=stage, blocked=blocked, tun=count if receiver == tun else 0,
                          wan=count if receiver == wan else 0, burst_ns=delivered)),
          file=sys.stderr, flush=True)


def connect_clients():
    sockets = []
    for family, host in [(socket.AF_INET, '192.0.2.99'), (socket.AF_INET6, '2001:db8::99')]:
        clients = {}
        for port in (9000, 53, 3478):
            client = socket.socket(family, socket.SOCK_DGRAM)
            client.connect((host, port))
            clients[port] = client
        sockets.append((socket.inet_pton(family, host), clients))
    return sockets


def main():
    if os.geteuid() == 0:
        raise PermissionError('traffic must run unprivileged')
    if input() != 'attach':
        raise RuntimeError('expected initial devices')
    tun, wan = 3, 4
    attach(wan, b'z-wan')
    attach(tun, b'z-tun')
    print('ok', flush=True)
    stages = ('active', 'lost', 'recovered', 'misrouted', 'repaired', 'released')
    for seq, stage in enumerate(stages, 1):
        if input() != stage:
            raise RuntimeError('unexpected stage')
        if stage == 'active':
            sockets = connect_clients()
        elif stage == 'lost':
            os.close(tun)
            tun = None
        probe(stage, seq, sockets, tun, wan)
        print('ok', flush=True)
        if stage == 'lost':
            if input() != 'attach':
                raise RuntimeError('expected replacement device')
            tun = 5
            attach(tun, b'z-tun')
            print('ok', flush=True)


if __name__ == '__main__':
    main()
