"""Simulate independent clock origins, invalid frames and a responder restart."""
import socket
import struct
import subprocess
import sys
import tempfile
import time


def check(binary, server, directory):
    server.settimeout(3)
    server.bind(("127.0.0.1", 0))
    peer = f"127.0.0.1:{server.getsockname()[1]}"
    cli = [binary, "--db", directory + "/db"]
    proc = subprocess.Popen(cli + ["monitor", peer, "--count", "24", "--hz", "20",
                                   "--plain"], stdout=subprocess.PIPE, text=True)
    start = time.monotonic_ns()
    try:
        for index in range(24):
            packet, address = server.recvfrom(49)
            epoch = 1 if index < 12 else 2
            stamp = time.monotonic_ns() - start + epoch * 10**15
            prefix = b"PLX1PONG" + packet[8:24]
            msg = prefix + struct.pack(">QQQ", epoch, stamp, stamp)
            bogus = prefix + struct.pack(">QQQ", 99, 1, 0)
            for frame in (bogus + b"_", bogus[:20], bogus[:8] + bytes(8) + bogus[16:], msg):
                server.sendto(frame, address)
        lines = proc.communicate(timeout=4)[0].splitlines()
        assert proc.returncode == 0 and len(lines) == 24
        assert "status=peer-restart" in lines[12]
        assert "lost=0" in lines[-1] and "status=normal" in lines[-1]
        assert not any("invalid-timing" in line or "clock-conflict" in line for line in lines)
        history = subprocess.check_output(cli + ["incidents"], text=True)
        assert history.count("peer-restart") == 1
        print("PASS: malformed length, wrong session, epoch reset and baseline recovery")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()


if __name__ == "__main__":
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock, tempfile.TemporaryDirectory() as tmp:
        check(sys.argv[1], sock, tmp)
