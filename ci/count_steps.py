#!/usr/bin/env python3
"""Count what memslab-uring takes for each step of an echo, in instructions.

Usage: ci/count_steps.py [--toolchain 1.100.1] [--echoes 2000]

It builds `memslab-uring/benches/count.rs`, and runs it under callgrind. That counts
the instructions of the program, and none of the kernel's, so the numbers do not
depend on the machine. With a toolchain that is pinned they depend on the source
alone.

`BUDGET` says what a step may take. A step above its budget fails the run. One that
has none is only printed.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent

# In whole instructions for each call. The first reading sets them, and after that
# they only fall.
BUDGET: dict[str, int] = {}

# A line of `callgrind_annotate --inclusive=yes`: ` 1,234,567 (12.34%)  file:function`.
LINE = re.compile(r"^\s*([\d,]+)\s+(?:\([^)]*\)\s+)?\S*?:.*?\b(step_\w+)\b")


def output(*command: str) -> str:
    return subprocess.run(command, cwd=REPO, check=True, stdout=subprocess.PIPE, text=True).stdout


def program(toolchain: str) -> str:
    """Builds the bench, and returns where it is."""
    messages = output(
        "cargo", f"+{toolchain}", "bench", "-p", "memslab-uring", "--bench", "count",
        "--no-run", "--message-format=json",
    )
    for line in messages.splitlines():
        message = json.loads(line)
        if message["reason"] == "compiler-artifact" and message["target"]["name"] == "count":
            if message["executable"]:
                return message["executable"]
    sys.exit("::error::cargo has built no program for the steps")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--toolchain", default="1.100.1")
    parser.add_argument("--echoes", type=int, default=2000)
    arguments = parser.parse_args()

    executable = program(arguments.toolchain)
    with tempfile.TemporaryDirectory() as scratch:
        counts = f"{scratch}/callgrind.out"
        printed = output(
            "valgrind", "--tool=callgrind", f"--callgrind-out-file={counts}",
            executable, str(arguments.echoes),
        )
        annotated = output(
            "callgrind_annotate", "--inclusive=yes", "--auto=no", "--threshold=100", counts
        )
    calls = {}
    for line in printed.splitlines():
        step, times = line.split()
        calls[step] = int(times)
    totals: dict[str, int] = {}
    for line in annotated.splitlines():
        if match := LINE.match(line):
            total = int(match[1].replace(",", ""))
            totals[match[2]] = max(total, totals.get(match[2], 0))

    failed = False
    for step, times in calls.items():
        if step not in totals:
            print(f"::error::callgrind has no line for {step}")
            failed = True
            continue
        each = totals[step] / times
        budget = BUDGET.get(step)
        print(f"{step:24} {each:9.1f} instructions, budget {budget or 'not set yet'}")
        if budget is not None and each > budget:
            print(f"::error::{step} takes {each:.1f} instructions, more than {budget}")
            failed = True
    if not calls:
        sys.exit("::error::the program has printed no step")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
