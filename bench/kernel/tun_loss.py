"""Packet-level Linux policy-routing fixture. Invoked only by tun_loss.sh."""
from concurrent.futures import ThreadPoolExecutor
import errno
import fcntl
import json
import os
import select
import socket
import struct
import subprocess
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


def send_batch(seq, sockets, allow_block):
    pending = set()
    blocked = 0
    for address, clients in sockets:
        for port, payload in requests(seq):
            client = clients[port]
            try:
                client.send(payload)
            except OSError as error:
                if not allow_block or error.errno != errno.EACCES:
                    raise
                blocked += 1
            else:
                pending.add((address, client.getsockname()[1], port, payload))
    if len(pending) + blocked != 8:
        raise RuntimeError('incomplete batch')
    return pending, blocked


def probe(stage, seq, sockets, tun, wan):
    started = time.monotonic_ns()
    pending, blocked = send_batch(seq, sockets, False)
    receiver = wan if stage in ('misrouted', 'released') else tun
    count = len(pending)
    delivered = None
    deadline = time.monotonic() + 1
    while True:
        ready, _, _ = select.select([tun, wan], [], [], 0.05 if not pending else 0.5)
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


def answer_dns(fd, event, name, kind, address):
    server, port, service, data = event
    question = bytes([len(name)]) + name.encode('ascii') + b'\x07invalid\0' + struct.pack('!HH', kind, 1)
    if (server != socket.inet_aton('192.0.2.53') or service != 53 or len(data) < 12
            or data[2:6] != b'\x01\x00\x00\x01' or not data[12:].startswith(question)):
        raise RuntimeError('unexpected system DNS query')
    # Return just this fixture answer through the receiving TUN queue. IPv4
    # permits an absent UDP checksum, but the IP header checksum is required.
    dns = (data[:2] + struct.pack('!5H', 0x8180, 1, 1, 0, 0) + question
           + struct.pack('!HHHIH', 0xc00c, kind, 1, 0, len(address)) + address)
    udp = struct.pack('!4H', 53, port, len(dns) + 8, 0) + dns
    header = struct.pack('!BBHHHBBH4s4s', 0x45, 0, len(udp) + 20, 0, 0, 64, 17, 0,
                         server, socket.inet_aton('10.47.0.1'))
    total = sum(struct.unpack('!10H', header))
    while total >> 16:
        total = (total & 0xffff) + (total >> 16)
    packet = header[:10] + struct.pack('!H', 0xffff - total) + header[12:] + udp
    if os.write(fd, packet) != len(packet):
        raise RuntimeError('short DNS response write')


def system_dns(stage, tun, wan):
    name = f'dns-{stage}'
    receiver = wan if stage in ('dns', 'released') else tun
    with ThreadPoolExecutor(max_workers=1) as worker:
        for family, kind, address in [(socket.AF_INET, 1, '192.0.2.17'),
                                      (socket.AF_INET6, 28, '2001:db8::17')]:
            lookup = worker.submit(socket.getaddrinfo, name + '.invalid.', 80,
                                   family, socket.SOCK_DGRAM)
            deadline = time.monotonic() + 1
            answered = False
            while not answered:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(f'{stage}: missing system DNS request {kind}')
                for fd in select.select([tun, wan], [], [], remaining)[0]:
                    event = receive(fd)
                    if event is None:
                        continue
                    if fd != receiver or answered:
                        raise RuntimeError(f'{stage}: unexpected system DNS route')
                    answer_dns(fd, event, name, kind, socket.inet_pton(family, address))
                    answered = True
            if [row[4][0] for row in lookup.result(timeout=1)] != [address]:
                raise RuntimeError(f'{stage}: incorrect system DNS response')
    print(json.dumps(dict(system_dns=stage, tun=2 if receiver == tun else 0,
                          wan=2 if receiver == wan else 0)), file=sys.stderr, flush=True)


def transition(sockets, tun, wan):
    """Send on the original sockets while the other process replaces the route."""
    pending = set()
    sent = blocked = arrived = 0
    first_block = first_recovery = None
    next_task = 'lost'
    limit = time.monotonic_ns() + 8_000_000_000
    previous = None
    max_interval = 0
    while True:
        now = time.monotonic_ns()
        if now > limit:
            raise TimeoutError(next_task)
        if previous is not None:
            max_interval = max(max_interval, now - previous)
        previous = now
        batch, denied = send_batch(100 + sent, sockets, True)
        pending.update(batch)
        sent += 8
        blocked += denied
        if denied and first_block is None:
            first_block = now
        if next_task == 'down' and denied != 8:
            raise RuntimeError('missing block after device removal')
        if next_task == 'up' and denied:
            raise RuntimeError('still blocked after route restoration')

        # Keep reading the bypass device even when the tunnel no longer exists.
        until = now + 20_000_000
        while (remaining := until - time.monotonic_ns()) > 0:
            readers = [wan] if tun is None else [tun, wan]
            ready, _, _ = select.select(readers, [], [], remaining / 1e9)
            for fd in ready:
                try:
                    event = receive(fd)
                except OSError as error:
                    if (fd != tun or next_task != 'lost'
                            or error.errno not in (errno.EBADFD, errno.EIO, errno.ENODEV)):
                        raise
                    os.close(tun)
                    tun = None
                    continue
                if event is None:
                    continue
                if fd == wan or event not in pending:
                    raise RuntimeError('unexpected transition arrival')
                pending.remove(event)
                arrived += 1
                if (next_task in ('recovered', 'up') and first_recovery is None
                        and not denied and event in batch and not batch & pending):
                    first_recovery = time.monotonic_ns()

        if next_task == 'up':
            if (first_block is None or first_recovery is None or batch & pending
                    or sent != blocked + arrived + len(pending)):
                raise RuntimeError('incomplete transition evidence')
            print(json.dumps(dict(stage='transition', sent=sent, blocked=blocked,
                                  tun=arrived, wan=0, unobserved=len(pending),
                                  recovery_ns=first_recovery - first_block,
                                  max_interval_ns=max_interval)), file=sys.stderr, flush=True)
            return tun
        if next_task == 'down':
            print(json.dumps(dict(stage='lost', blocked=denied, tun=0, wan=0, burst_ns=None)),
                  file=sys.stderr, flush=True)
            print('ok', flush=True)
            next_task = 'attach'
        if not select.select([sys.stdin], [], [], 0)[0]:
            continue
        if input() != next_task:
            raise RuntimeError('unexpected transition stage')
        if next_task == 'lost':
            if tun is not None:
                os.close(tun)
                tun = None
            next_task = 'down'
        elif next_task == 'attach':
            tun = 5
            attach(tun, b'z-tun')
            print('ok', flush=True)
            next_task = 'recovered'
        else:
            next_task = 'up'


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


def wake(binary, tun, stage):
    # Only the selected queue belongs to the sampler, never the WAN collector.
    result = subprocess.run(
        [binary, '--ignored', '--exact', '--color', 'never',
         'kernel::supervisor::linux::tun::tests::isolated_route_sample'],
        env={**os.environ, 'ZEPHYR_TUN_STAGE': stage}, pass_fds=(tun,),
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True, timeout=12)
    if result.returncode or 'test result: ok. 1 passed; 0 failed; 0 ignored' not in result.stdout:
        raise RuntimeError(f'{stage}: sampler failed: {result.stdout}')
    print(json.dumps(dict(wake=stage, verified=True)), file=sys.stderr, flush=True)


def main():
    if os.geteuid() == 0:
        raise PermissionError('traffic must run unprivileged')
    if input() != 'attach':
        raise RuntimeError('expected initial devices')
    tun, wan = 3, 4
    attach(wan, b'z-wan')
    attach(tun, b'z-tun')
    print('ok', flush=True)
    if input() != 'active':
        raise RuntimeError('expected active routes')
    sockets = connect_clients()
    probe('active', 1, sockets, tun, wan)
    system_dns('active', tun, wan)
    binary = sys.argv[1]
    if binary:
        wake(binary, tun, 'active')
        retired = os.dup(tun)
    print('ok', flush=True)
    tun = transition(sockets, tun, wan)
    probe('recovered', 3, sockets, tun, wan)
    system_dns('recovered', tun, wan)
    if binary:
        wake(binary, retired, 'retired')
        os.close(retired)
        wake(binary, tun, 'recovered')
    print('ok', flush=True)
    for stage in (('dns', 'ipv6') if binary else ('dns',)):
        if input() != stage:
            raise RuntimeError('unexpected route stage')
        system_dns(stage, tun, wan)
        if binary:
            wake(binary, tun, stage)
        print('ok', flush=True)
    for seq, stage in enumerate(('misrouted', 'repaired', 'released'), 4):
        if input() != stage:
            raise RuntimeError('unexpected stage')
        probe(stage, seq, sockets, tun, wan)
        system_dns(stage, tun, wan)
        if binary:
            wake(binary, tun, stage)
        print('ok', flush=True)


if __name__ == '__main__':
    main()
