"""Drive one isolated Linux desktop backend activation under Xvfb."""
import argparse
import json
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess
import tempfile

from baseline import pinned
from handoff import ACK_LIMIT, APPLY_OBSERVATION, failed, measure
from handoff_report import check
from loopback import receive

CASE = 'kernel::prepared::switch::live::bundled_cases::measured_activation'


def drive(pipe, root, scenario):
    pipe.settimeout(90)
    ports = struct.unpack('!HHH', receive(pipe, 6))
    if not all(ports) or len(set(ports)) != 3:
        raise ValueError('invalid test endpoints')

    def action(stage):
        command = {'prepare': b'P', 'apply': b'A'}[stage]
        # Keep sampling a slow debug build after the 10 s acceptance deadline.
        # handoff.observe still marks a late acknowledgement as a failure.
        pipe.settimeout(APPLY_OBSERVATION if stage == 'apply' else ACK_LIMIT)
        pipe.sendall(command)
        if receive(pipe, 1) != command:
            raise ValueError('unexpected activation stage')

    row = measure(root, *ports, scenario, action)
    if 'failed' not in row:
        try:
            pipe.sendall(b'F')
        except OSError:
            row['driver_error'] = 'Disconnected'
    return row


def run(binary, source, scenario):
    pinned(Path(os.environ['ZEPHYR_RELEASE_DIR']))
    with tempfile.TemporaryDirectory() as tmp:
        env = dict(os.environ, ZEPHYR_HANDOFF_SOURCE=source)
        for key in ('XDG_DATA_HOME', 'XDG_CONFIG_HOME', 'XDG_CACHE_HOME'):
            path = Path(tmp) / key
            path.mkdir(mode=0o700)
            env[key] = str(path)
        pipe, child = socket.socketpair()
        with pipe, child, subprocess.Popen(
            [binary, '--exact', CASE, '--ignored', '--test-threads=1'], stdin=child,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env, start_new_session=True,
        ) as process:
            child.close()
            try:
                row = drive(pipe, Path('/proc') / str(process.pid), scenario)
                pipe.close()
                try:
                    if process.wait(timeout=15) != 0:
                        row.setdefault('driver_error', 'TestFailed')
                except subprocess.TimeoutExpired:
                    row['driver_error'] = 'ExitTimeout'
                return row
            finally:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGKILL)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--source', choices=['sing-box', 'xray'], required=True)
    parser.add_argument('--scenario', type=Path, required=True)
    args = parser.parse_args()
    row = None
    try:
        row = run(args.binary.resolve(strict=True), args.source, args.scenario)
        check(row)
    except (OSError, ValueError, EOFError, KeyError, IndexError, subprocess.SubprocessError) as error:
        print(json.dumps(row or {'failed': type(error).__name__}))
        return 2
    print(json.dumps(row))
    return int(failed(row))


if __name__ == '__main__':
    raise SystemExit(main())
