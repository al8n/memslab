#!/usr/bin/env python3
"""Hold the echo servers against each other.

    bench/run.py --server-core 2 --client-cores 3,4,5 \\
        c=target/echo-c memslab=target/release/echo-memslab monoio=...

The first server is the measure for all others. Each combination of connections and
size of message is measured in some rounds. In every round each server runs once, on
the same core, and every second round goes through them backwards, so that a machine
that gets warm or slow does not favour any of them. What counts is the median.

It prints a table in Markdown.
"""

from __future__ import annotations

import argparse
import socket
import statistics
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent


def numbers(text: str) -> list[int]:
    return [int(number) for number in text.split(",")]


def free_port() -> int:
    with socket.create_server(("127.0.0.1", 0)) as server:
        return server.getsockname()[1]


def measure(server: str, port: int, options: argparse.Namespace, connections: int,
            size: int) -> list[float]:
    """Messages in a second, and the times of the median, 99 and 99.9 per cent."""
    process = subprocess.Popen([server, str(port), str(options.server_core)])
    try:
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", port)).close()
                break
            except OSError:
                time.sleep(0.05)
        # The client refuses a thread without a connection of its own.
        load = [options.load, port, connections, size, options.seconds,
                *numbers(options.client_cores)[:connections]]
        printed = subprocess.run([str(word) for word in load], check=True,
                                 stdout=subprocess.PIPE, text=True).stdout
        if process.poll() is not None:
            sys.exit(f"::error::{server} has ended by itself")
        return [float(number) for number in printed.split()]
    finally:
        process.kill()
        process.wait()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--load", default=str(HERE / "target" / "release" / "load"))
    parser.add_argument("--server-core", type=int, required=True)
    parser.add_argument("--client-cores", required=True)
    parser.add_argument("--connections", default="1,32,512")
    parser.add_argument("--sizes", default="16,1024")
    parser.add_argument("--seconds", type=int, default=5)
    parser.add_argument("--rounds", type=int, default=4)
    parser.add_argument("servers", nargs="+", metavar="name=program")
    options = parser.parse_args()
    servers = dict(server.split("=", 1) for server in options.servers)
    batch_bin = HERE / "target" / "release" / "echo-memslab-batch"
    if batch_bin.exists() and "memslab-batch" not in servers:
        updated: dict[str, str] = {}
        for k, v in servers.items():
            updated[k] = v
            if k == "memslab":
                updated["memslab-batch"] = str(batch_bin)
        servers = updated
    names = list(servers)

    print(f"| Connections | Bytes | Server | Messages/s | Against {names[0]} "
          "| Median, us | 99 %, us | 99.9 %, us | Spread |")
    print("|---|---|---|---|---|---|---|---|---|")
    for size in numbers(options.sizes):
        for connections in numbers(options.connections):
            found: dict[str, list[list[float]]] = {name: [] for name in names}
            for turn in range(options.rounds):
                for name in names if turn % 2 == 0 else reversed(names):
                    found[name].append(
                        measure(servers[name], free_port(), options, connections, size))
            middle = {name: [statistics.median(column) for column in zip(*rounds)]
                      for name, rounds in found.items()}
            for name in names:
                rate, half, most, tail = middle[name]
                rates = [measured[0] for measured in found[name]]
                spread = (max(rates) - min(rates)) / rate
                against = rate / middle[names[0]][0]
                print(f"| {connections} | {size} | {name} | {rate:,.0f} | {against:.3f} "
                      f"| {half:.1f} | {most:.1f} | {tail:.1f} | {spread:.1%} |", flush=True)


if __name__ == "__main__":
    main()
