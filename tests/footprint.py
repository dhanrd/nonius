"""Linux only. Measure a quiet monitor in isolation; the responder runs separately."""
import argparse
import os
import platform
import subprocess
import tempfile
import time


def run(binary, count, directory, trend_ms):
    server = subprocess.Popen(
        [binary, "serve", "--bind", "127.0.0.1:0"],
        stderr=subprocess.PIPE, text=True,
    )
    try:
        peer = server.stderr.readline().split()[2]
        # Do not inherit the Python launcher's peak RSS in our reported high
        # water mark. Sample the new image's /proc entry while it is alive.
        extra = [] if trend_ms is None else ["--trend-ms", str(trend_ms)]
        start = time.monotonic()
        with subprocess.Popen(
            [binary, "--db", directory + "/history.sqlite", "monitor",
             peer, "--count", str(count), "--quiet", *extra],
        ) as monitor:
            peak = 0
            while True:
                pid, status, usage = os.wait4(monitor.pid, os.WNOHANG)
                if pid:
                    monitor.returncode = os.waitstatus_to_exitcode(status)
                    break
                try:
                    with open(f"/proc/{monitor.pid}/status") as stats:
                        for line in stats:
                            if line.startswith("VmHWM:"):
                                peak = max(peak, int(line.split()[1]))
                except FileNotFoundError:
                    pass
                time.sleep(0.05)
            elapsed = time.monotonic() - start
            if monitor.returncode != 0 or server.poll() is not None:
                raise RuntimeError("monitor or responder exited unexpectedly")
            cpu = usage.ru_utime + usage.ru_stime
            print(platform.system(), platform.release(), platform.machine())
            if extra:
                print(*extra)
            print(f"{count} probes at 5 Hz, quiet loopback, {elapsed:.3f} s elapsed")
            print(f"client CPU {cpu:.6f} s ({100 * cpu/elapsed:.4f}% of one core)")
            print(f"client sampled VmHWM {peak} KiB")
    finally:
        server.terminate()
        server.wait(timeout=3)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--count", type=int, default=301)
    parser.add_argument("--trend-ms", type=int)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.binary, args.count, tmp, args.trend_ms)
