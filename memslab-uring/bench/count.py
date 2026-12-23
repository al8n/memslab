#!/usr/bin/env python3
"""Count what each echo server takes for a message, in instructions and system calls.

    bench/count.py c=target/echo-c memslab=target/release/echo-memslab monoio=...

These numbers do not depend on how busy the machine is, so they mean something where
the times of `run.py` do not. callgrind counts the instructions of the server itself,
and none of the kernel's. strace counts its calls of `io_uring_enter`.

Every number is the difference between a long run and a short one, for each message.
So the start of a server is not in it, but whatever it does while it waits is.

It needs valgrind and strace, and prints a table in Markdown.
"""

from __future__ import annotations

import argparse
import os
import re
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# What callgrind prints at the end, and the line of a call in strace's summary.
INSTRUCTIONS = re.compile(r"Collected\s*:\s*(\d+)")
CALLS = re.compile(r"^\s*[\d.]+\s+[\d.]+\s+\d+\s+(\d+)\s+(?:\d+\s+)?io_uring_enter\s*$", re.M)


def free_port() -> int:
    with socket.create_server(("127.0.0.1", 0)) as server:
        return server.getsockname()[1]


def connect(port: int, count: int) -> list[socket.socket]:
    """Connects as soon as the server listens, for a minute at the most."""
    end = time.monotonic() + 60
    while True:
        try:
            streams = [socket.create_connection(("127.0.0.1", port), 30) for _ in range(count)]
            break
        except OSError:
            if time.monotonic() > end:
                raise
            time.sleep(0.1)
    for stream in streams:
        stream.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    return streams


def talk(port: int, connections: int, rounds: int, size: int) -> None:
    """In each round every connection sends a message, and all of them come back."""
    message = b"x" * size
    streams = connect(port, connections)
    for _ in range(rounds):
        for stream in streams:
            stream.sendall(message)
        for stream in streams:
            left = size
            while left:
                left -= len(stream.recv(left)) or sys.exit("::error::a server has closed")
    for stream in streams:
        stream.close()


def under(tool: list[str], server: str, core: int, connections: int, rounds: int, size: int,
          traced: bool) -> str:
    """Runs a server under a tool through a talk, ends it, and returns what the tool says."""
    port = free_port()
    process = subprocess.Popen([*tool, server, str(port), str(core)], text=True,
                               stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    try:
        talk(port, connections, rounds, size)
        target = process.pid
        if traced:
            # strace stays until its child has gone, and then prints its summary.
            children = subprocess.run(["pgrep", "-P", str(process.pid)], check=True,
                                      stdout=subprocess.PIPE, text=True).stdout.split()
            target = int(children[0])
        os.kill(target, signal.SIGTERM)
        return process.communicate(timeout=60)[1]
    finally:
        process.kill()
        process.wait()


def instructions(server: str, *load: int) -> int:
    tool = ["valgrind", "--tool=callgrind", "--callgrind-out-file=/dev/null"]
    said = under(tool, server, *load, traced=False)
    match = INSTRUCTIONS.search(said)
    return int(match[1]) if match else sys.exit(f"::error::no count for {server}:\n{said}")


def calls(server: str, *load: int) -> int:
    with tempfile.TemporaryDirectory() as scratch:
        summary = Path(scratch) / "summary"
        tool = ["strace", "-f", "-c", "-e", "trace=io_uring_enter", "-o", str(summary)]
        said = under(tool, server, *load, traced=True)
        match = CALLS.search(summary.read_text())
        return int(match[1]) if match else sys.exit(f"::error::no calls of {server}:\n{said}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--core", type=int, default=0)
    parser.add_argument("--connections", default="1,32")
    parser.add_argument("--size", type=int, default=16)
    parser.add_argument("--rounds", type=int, default=1000)
    parser.add_argument("servers", nargs="+", metavar="name=program")
    options = parser.parse_args()
    servers = dict(server.split("=", 1) for server in options.servers)

    print(f"| Connections | Server | Instructions for a message of {options.size} bytes "
          "| Calls for a message |")
    print("|---|---|---|---|")
    for connections in (int(count) for count in options.connections.split(",")):
        for name, server in servers.items():
            each = []
            for count in (instructions, calls):
                short, long = (
                    count(server, options.core, connections, rounds, options.size)
                    for rounds in (options.rounds // 4, options.rounds)
                )
                messages = (options.rounds - options.rounds // 4) * connections
                each.append((long - short) / messages)
            print(f"| {connections} | {name} | {each[0]:,.0f} | {each[1]:.2f} |", flush=True)


if __name__ == "__main__":
    main()
