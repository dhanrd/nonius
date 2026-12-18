"""Exercise the Linux dashboard with a controlling pseudo-terminal."""
import fcntl
import os
import pty
import select
import signal
import socket
import subprocess
import sys
import tempfile
import termios
from pathlib import Path


def session():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    os.umask(0)


def check(binary, peer, folder, key):
    master, slave = pty.openpty()
    original = termios.tcgetattr(slave)
    args = [binary, "--db", str(folder / "state/history.sqlite"), "monitor",
            peer, "--timeout-ms", "100"]
    proc = subprocess.Popen(args, stdin=slave, stdout=slave, preexec_fn=session,
                            env=dict(os.environ, TERM="xterm"))
    try:
        assert select.select([master], [], [], 5)[0]
        assert b"nonius" in os.read(master, 8192)
        assert not termios.tcgetattr(slave)[3] & termios.ECHO
        for path in (folder / "state").glob("*"):
            assert path.stat().st_mode & 0o077 == 0, path
        assert (folder / "state").stat().st_mode & 0o077 == 0
        if key == b"q":
            os.write(master, b"\x1a")
            state = os.waitid(os.P_PID, proc.pid, os.WSTOPPED | os.WEXITED | os.WNOWAIT)
            assert state.si_code == os.CLD_STOPPED
            assert termios.tcgetattr(slave) == original
            proc.send_signal(signal.SIGCONT)
            assert select.select([master], [], [], 5)[0]
        os.write(master, b"discard this\n" + key)
        assert proc.wait(timeout=5) == 0
        assert termios.tcgetattr(slave) == original
        assert not select.select([slave], [], [], 0)[0]
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(master)
        os.close(slave)


with tempfile.TemporaryDirectory() as tmp, socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
    sock.bind(("127.0.0.1", 0))
    for key in (b"q", b"\x03"):
        check(sys.argv[1], f"127.0.0.1:{sock.getsockname()[1]}", Path(tmp), key)
    print("PASS: keyboard, suspend/resume, terminal restoration, private history")
