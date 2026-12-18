"""Check alert policy, sampled evidence and trend recovery over real UDP."""
import socket
import struct
import subprocess
import sys
import tempfile
import time


def exercise(binary, sock, directory, quiet):
    peer = f"127.0.0.1:{sock.getsockname()[1]}"
    cli = [binary, "--db", f"{directory}/{quiet}.sqlite"]
    total = 31 if quiet else 72
    args = ["monitor", peer, "--threshold-ms", "20", "--min-duration-ms", "300",
            "--skip-uncertain", "--timeout-ms", "500", "--count", str(total)]
    args += ["--quiet"] if quiet else ["--plain", "--trend-ms", "15"]
    # Do not let a full stdout pipe block probes while we serve replies.
    output = tempfile.TemporaryFile(mode="w+t")
    proc = subprocess.Popen(cli + args, stdout=output)
    try:
        for seq in range(1, total + 1):
            packet, client = sock.recvfrom(49)
            assert struct.unpack_from(">Q", packet, 16)[0] == seq
            if seq == 29:
                continue
            if seq == 12 or 22 <= seq <= 25 or 35 <= seq <= 65:
                time.sleep(.065)
            # A +30 ms apparent outbound change accompanied by -30 ms
            # inbound. Both observations remain physically feasible.
            stamp = time.monotonic_ns() + (30_000_000 if 15 <= seq <= 18 else 0)
            time.sleep(.045)
            reply = b"PLX1PONG" + packet[8:24] + struct.pack(">QQQ", 1, stamp, stamp)
            sock.sendto(reply, client)
        assert proc.wait(timeout=3) == 0
        output.seek(0)
        lines = output.read().splitlines()
        history = subprocess.check_output(cli + ["incidents"], text=True).splitlines()
        kinds = [row.split()[2] for row in history[1:]]
        if quiet:
            alerts = [line.split("alert=")[1] for line in lines if "alert=" in line]
            assert alerts == ["outbound", "timeout"], lines
            assert kinds == ["timeout", "outbound"], history
        else:
            assert len(lines) == total
            assert "status=outbound" in lines[11]
            assert all("status=uncertain" in line for line in lines[14:18])
            assert all("status=outbound" in line for line in lines[21:25])
            assert "status=normal" in lines[64] and "trend=out" in lines[64]
            assert "trend=none" in lines[-1]
            assert kinds == ["trend-out", "outbound", "timeout", "outbound"], history
            span = int(history[1].split()[3].removesuffix("ms"))
            assert 5900 <= span <= 6500, history
            print(*history, sep="\n")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        output.close()


if __name__ == "__main__":
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server, tempfile.TemporaryDirectory() as tmp:
        server.bind(("127.0.0.1", 0))
        server.settimeout(3)
        for quiet in (False, True):
            exercise(sys.argv[1], server, tmp, quiet)
        print("PASS: isolated and uncertain spikes filtered; burst, loss and trend recovery recorded")
