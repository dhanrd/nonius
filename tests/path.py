"""Exercise real Nonius sockets through an unprivileged, two-way UDP delay line."""
import asyncio
import collections
import struct
import sys
import tempfile


class Path(asyncio.DatagramProtocol):
    def __init__(self, server):
        self.server = server
        self.client = None
        self.replies = []
        self.probes = []
        self.bad_frames = 0

    def connection_made(self, transport):
        self.socket = transport

    def datagram_received(self, data, sender):
        reply = sender == self.server
        if len(data) != 48 or data[:8] != (b"PLX1PONG" if reply else b"PLX1PING"):
            self.bad_frames += 1
            return
        seq, = struct.unpack_from(">Q", data, 16)
        delay = 0
        if reply:
            destination = self.client
            if 30 <= seq <= 32 or 40 <= seq <= 42:
                delay = 0.065
            if seq == 41:
                delay += 0.150  # Reply 42 should arrive first.
        else:
            self.client = sender
            destination = self.server
            self.probes.append(seq)
            if 20 <= seq <= 22 or 40 <= seq <= 42:
                delay = 0.065
            if seq == 47:
                return
            if seq == 50:
                self.socket.sendto(data, destination)

        def forward():
            if reply:
                self.replies.append(seq)
            self.socket.sendto(data, destination)

        asyncio.get_running_loop().call_later(delay, forward)


async def command(*args):
    proc = await asyncio.create_subprocess_exec(*args, stdout=asyncio.subprocess.PIPE)
    try:
        stdout, _ = await asyncio.wait_for(proc.communicate(), timeout=20)
        if proc.returncode:
            raise RuntimeError(f"{args} failed with status {proc.returncode}")
        return stdout.decode().splitlines()
    finally:
        if proc.returncode is None:
            proc.kill()
            await proc.wait()


async def exercise(binary, directory):
    server = await asyncio.create_subprocess_exec(
        binary, "serve", "--bind", "127.0.0.1:0", stderr=asyncio.subprocess.PIPE
    )
    transport = None
    try:
        banner = await asyncio.wait_for(server.stderr.readline(), timeout=5)
        port = int(banner.split()[2].split(b":")[1])
        transport, path = await asyncio.get_running_loop().create_datagram_endpoint(
            lambda: Path(("127.0.0.1", port)), local_addr=("127.0.0.1", 0)
        )
        peer = "127.0.0.1:%d" % transport.get_extra_info("sockname")[1]
        cli = (binary, "--db", directory + "/incidents.sqlite")
        lines = await command(*cli, "monitor", peer, "--hz", "10", "--count", "55",
                              "--plain", "--threshold-ms", "20", "--timeout-ms", "400")
        table = await command(*cli, "incidents", "--since", "1h")
        rows = [dict(token.split("=", 1) for token in line.split() if "=" in token)
                for line in lines]
        print(collections.Counter(row["status"] for row in rows))
        for row, line in zip(rows, lines):
            if row["status"] not in ("normal", "warming-up"):
                print(line)
        print(*table, sep="\n")

        # Check direction per sequence. A detector that swapped the two legs
        # would pass a mere check for presence of the two labels.
        assert not path.bad_frames
        assert path.probes == list(range(1, 56))
        assert [int(r["seq"]) for r in rows] == path.probes
        assert rows[-1]["lost"] == "1" and rows[-1]["recv"] == "54"
        assert path.replies.index(42) < path.replies.index(41)
        assert path.replies.count(50) == 2
        for start, kind in [(20, "outbound"), (30, "inbound"), (40, "both"), (47, "timeout")]:
            for i in range(start, start + (1 if start == 47 else 3)):
                assert rows[i-1]["status"] == kind, (i, kind, rows[i-1])
            assert any(line.split()[2] == kind for line in table[1:]), kind
        print("PASS: 55 ordered samples; 65 ms bursts, extra 150 ms on reply 41, loss, duplicate, SQLite")
    finally:
        if transport:
            transport.close()
        if server.returncode is None:
            server.terminate()
            await server.wait()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        asyncio.run(exercise(sys.argv[1], tmp))
