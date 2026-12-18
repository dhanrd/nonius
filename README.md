# Nonius

Nonius monitors UDP latency between two Linux machines. When a round trip takes longer than usual, it helps you tell whether the request, the reply, or both slowed down. The clocks do not need to be synchronized.

Nonius runs in two modes. The **monitor** sends probes and records incidents. The **responder** timestamps each probe and sends a reply. You must run Nonius at both ends.

## Requirements

- **To build:** Rust 1.90 or later, Cargo, and a C toolchain. On Debian or Ubuntu, `sudo apt install build-essential` installs the C toolchain. Cargo downloads the Rust dependencies on the first build and compiles the bundled SQLite library.
- **To run:** Linux and a free UDP port on the responder (default: `4590`). The monitor needs write access to its history directory, normally `~/.local/state/nonius/`. Neither process needs root access with the default port.
- **For the local demo only:** Python 3. The demo uses the standard library.

## Build

Run this command in the directory that contains `Cargo.toml`:

```sh
cargo build --release --locked
```

The build creates `target/release/nonius`. Run the commands below from the same directory as `Cargo.toml`.

## Run locally

Start the responder in the first terminal. By default, it accepts probes only from this machine. Leave it running.

```sh
./target/release/nonius serve
```

Open a second terminal in the same directory and start the monitor:

```sh
./target/release/nonius monitor 127.0.0.1
```

The monitor sends five probes per second. The first eight valid replies establish the baseline. On a quiet local connection, the status usually changes from `warming-up` to `normal`.

Press `q` to close the dashboard or Ctrl-C to stop the monitor. In the first terminal, press Ctrl-C to stop the responder.

To see how Nonius handles delays in each direction, run the local demo. It starts its own responder and monitor.

```sh
python3 tests/path.py target/release/nonius
```

## Run on two machines

Build Nonius on both machines, or copy the executable to a compatible Linux machine. The commands below assume the executable is at `./target/release/nonius` on each machine.

Use a trusted network. Nonius does not authenticate peers. Configure the responder's firewall to accept UDP traffic on port `4590` only from the monitor. Replace `192.168.1.20` in both commands with the responder's private IP address.

On the responder, bind to that address and leave the process running:

```sh
./target/release/nonius serve --bind 192.168.1.20:4590
```

On the monitoring machine, start sending probes:

```sh
./target/release/nonius monitor 192.168.1.20
```

## Review incidents and settings

On the monitoring machine, list completed incidents from the last 24 hours:

```sh
./target/release/nonius incidents --since 24h
```

To see how to change the probe rate, timeout, or alert thresholds, run:

```sh
./target/release/nonius monitor --help
```
