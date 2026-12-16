"""POSIX terminal and local socket fixtures for the CLI integration tests."""

import fcntl
import os
import pty
import select
import socket
import struct
import subprocess
import termios
import threading
import time
from contextlib import contextmanager


@contextmanager
def child(
    argv,
    env,
    *,
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    start_new_session=False,
):
    with subprocess.Popen(
        argv,
        env=env,
        stdin=stdin,
        stdout=stdout,
        stderr=stderr,
        start_new_session=start_new_session,
    ) as proc:
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.kill()


@contextmanager
def terminal(
    argv,
    env,
    *,
    rows=24,
    cols=100,
    capture_stdout=False,
    interactive=True,
    start_new_session=False,
):
    master, slave = pty.openpty()
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        with child(
            argv,
            env,
            stdin=slave if interactive else subprocess.DEVNULL,
            stdout=subprocess.PIPE if capture_stdout else slave,
            stderr=slave,
            start_new_session=start_new_session,
        ) as proc:
            os.close(slave)
            slave = None
            yield proc, master
    finally:
        os.close(master)
        if slave is not None:
            os.close(slave)


def read_output(fd, proc, timeout, until=None):
    """Drain until the marker, EOF, or timeout, tolerating PTY hangup on Linux."""
    buf = bytearray()
    deadline = time.monotonic() + timeout
    while (remaining := deadline - time.monotonic()) > 0:
        if not select.select([fd], [], [], min(remaining, 0.1))[0]:
            if proc.poll() is not None:
                break
            continue
        try:
            chunk = os.read(fd, 65536)
        except OSError:
            break
        if not chunk:
            break
        buf.extend(chunk)
        if until is not None and until.lower() in buf.lower():
            break
    if until is not None:
        assert until.lower() in buf.lower(), f"missing {until!r} in {buf!r}"
    return bytes(buf)


def assert_termios_restored(fd, check_opost=False):
    _, oflag, _, lflag = termios.tcgetattr(fd)[:4]
    required = termios.ICANON | termios.ECHO | termios.ISIG
    assert lflag & required == required, f"termios lflag not restored: {lflag:#x}"
    if check_opost:
        assert oflag & termios.OPOST, f"termios oflag missing OPOST: {oflag:#x}"


@contextmanager
def stalled_endpoint():
    """Accept loopback connections without replying, then release every socket."""
    with socket.create_server(("127.0.0.1", 0), backlog=8) as server:
        server.settimeout(0.1)
        accepted = threading.Event()
        stop = threading.Event()
        connections = []

        def accept_loop():
            while not stop.is_set():
                try:
                    conn, _ = server.accept()
                except TimeoutError:
                    continue
                connections.append(conn)
                accepted.set()

        thread = threading.Thread(target=accept_loop)
        thread.start()
        try:
            yield f"127.0.0.1:{server.getsockname()[1]}", accepted
        finally:
            stop.set()
            thread.join()
            for conn in connections:
                conn.close()
