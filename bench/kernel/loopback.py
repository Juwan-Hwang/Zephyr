"""Loopback-only traffic oracle. The SOCKS fixtures never open an outbound socket."""
import contextlib
import socket
import socketserver
import struct
import threading

HOST = '127.0.0.1'
TIMEOUT = 2
REQUEST = b'GET /test HTTP/1.1\r\nHost: localhost\r\n\r\n'
RESPONSE = b'HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n'


def address(port):
    return b'\x01' + socket.inet_aton(HOST) + struct.pack('!H', port)


def receive(stream, count):
    data = bytearray()
    while len(data) < count:
        piece = stream.recv(count - len(data))
        if not piece:
            raise EOFError
        data.extend(piece)
    return bytes(data)


class Receiver(socketserver.BaseRequestHandler):
    def handle(self):
        stream = self.request
        stream.settimeout(self.server.idle_timeout)
        stream.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        with self.server.lock:
            self.server.connections += 1
        try:
            if self.server.destination is not None:
                version, size = receive(stream, 2)
                if version != 5 or 0 not in receive(stream, size):
                    raise ValueError
                stream.sendall(b'\x05\x00')
                # Only accept the exact expected CONNECT request. Never resolve
                # or forward anything, even on a misconfigured test run.
                if receive(stream, 10) != b'\x05\x01\x00' + address(self.server.destination):
                    raise ValueError
                stream.sendall(b'\x05\x00\x00' + address(self.server.port))
            self.respond(stream)
        except (OSError, EOFError):
            pass
        except ValueError:
            with self.server.lock:
                self.server.rejected += 1

    def respond(self, stream):
        while receive(stream, len(REQUEST)) == REQUEST:
            stream.sendall(RESPONSE + self.server.label)


class Server(socketserver.ThreadingTCPServer):
    daemon_threads = True
    request_queue_size = 128

    def __init__(self, label, destination, idle_timeout=TIMEOUT, *, port=0, handler=Receiver):
        # Repeated GUI trials use the same node port after an active close.
        self.allow_reuse_address = bool(port)
        super().__init__((HOST, port), handler)
        self.idle_timeout = idle_timeout
        self.port = self.server_address[1]
        self.lock = threading.Lock()
        self.label = label
        self.destination = destination
        self.connections = 0
        self.rejected = 0


@contextlib.contextmanager
def receiver(label, destination=None, *, idle_timeout=TIMEOUT, port=0, handler=Receiver):
    with Server(label, destination, idle_timeout, port=port, handler=handler) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


@contextlib.contextmanager
def tunnel(proxy, destination):
    with socket.create_connection((HOST, proxy), timeout=TIMEOUT) as stream:
        stream.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        stream.sendall(b'\x05\x01\x00')
        if receive(stream, 2) != b'\x05\x00':
            raise ValueError
        stream.sendall(b'\x05\x01\x00' + address(destination))
        if receive(stream, 3) != b'\x05\x00\x00':
            raise ValueError
        atyp = receive(stream, 1)
        receive(stream, {b'\x01': 4, b'\x04': 16}[atyp] + 2)
        yield stream


def request(stream):
    stream.sendall(REQUEST)
    if receive(stream, len(RESPONSE)) != RESPONSE:
        raise ValueError
    return receive(stream, 1).decode('ascii')
