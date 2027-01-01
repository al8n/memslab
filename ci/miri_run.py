#!/usr/bin/env python3
"""Run `cargo miri test` targets in parallel across all available CPU cores.

Usage:
  python3 -B ci/miri_run.py --selftest
  python3 -B ci/miri_run.py --package memslab --target <triple> --require-each
  python3 -B ci/miri_run.py --package memslab-uring --lib-only --require-each

Pre-compiles the requested targets once with `--no-run`, lists every test in
each discovered binary via `-- --list --format terse`, executes batches in
parallel across `os.cpu_count()` workers with Longest Processing Time (LPT)
priority scheduling, and verifies that every listed test ran with zero failures.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import math
import os
import re
import subprocess
import sys
import time

ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
RUNNING_RE = re.compile(r"^running (\d+) tests?$", re.MULTILINE)
RESULT_RE = re.compile(
    r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;",
    re.MULTILINE,
)

# Heaviest test binaries first (Longest Processing Time scheduling).
DEFAULT_HEAVY_ORDER: tuple[str, ...] = (
    "slab_model",
    "vec_cache_oracle",
    "heap_model",
    "vec_cache_model",
    "scratch_model",
    "slab_oracle",
    "slab_memory",
    "slab_targeted",
    "alloc_oracle",
    "scratch_oracle",
    "config_model",
    "canary",
    "lib",
)

# Slowest individual tests per package, scheduled first across all binaries at
# size=1 so all runner cores saturate at t=0 without a serial straggler tail.
PRIORITY_TESTS_BY_PACKAGE: dict[str, tuple[tuple[str, str], ...]] = {
    "memslab": (
        ("slab_model", "slab_pool_matches_the_model"),
        ("vec_cache_oracle", "recycle_gate_two_in_flight"),
        ("slab_model", "slab_window_matches_the_window_model"),
        ("heap_model", "heap_lease_matches_the_model"),
        ("vec_cache_model", "vec_cache_matches_model"),
        ("scratch_model", "scratch_matches_model"),
        ("scratch_model", "scratch_with_wipe_on_from_start_always_opens_on_zeros"),
        (
            "lib",
            "slab::arena::tests::trim_takes_whole_pages_of_free_slots_and_nothing_else",
        ),
    ),
    "memslab-uring": (
        ("lib", "conformance::ring_many"),
        ("lib", "conformance::ring_send_long"),
        ("lib", "driver::tests::more_cancels_than_slots_wait_for_the_next_turn"),
        ("lib", "list::tests::a_list_is_a_queue_that_members_can_leave"),
        ("lib", "conformance::ring_send_waits"),
        ("lib", "conformance::shutdown_under_a_send"),
        ("lib", "driver::tests::a_ring_does_what_its_model_expects"),
        ("lib", "conformance::send_waits_for_room"),
        ("lib", "conformance::many_deferred_items"),
        ("lib", "conformance::ring_receive_cancelled"),
    ),
}

# Model and oracle binaries whose remaining tests stay at size=1.
SINGLE_BINARIES = frozenset(
    {
        "slab_model",
        "vec_cache_oracle",
        "heap_model",
        "vec_cache_model",
        "scratch_model",
        "config_model",
    }
)

# Prefixes in `lib` whose tests run at size=1 so slow conformance tests never
# pile onto one worker.
SINGLE_LIB_PREFIXES: tuple[str, ...] = ("conformance::",)


def parse_terse_list(stdout: str) -> list[str]:
    clean = ANSI_RE.sub("", stdout)
    tests: list[str] = []
    for line in clean.splitlines():
        if line.endswith(": test"):
            tests.append(line[: -len(": test")])
    tests.sort()
    if len(tests) != len(set(tests)):
        raise ValueError("duplicate test names in --list output")
    return tests


def parse_batch_output(stdout: str, expected_count: int) -> tuple[int, int]:
    """Return (passed, ignored) or raise ValueError on any count/status mismatch."""
    clean = ANSI_RE.sub("", stdout)
    running_matches = RUNNING_RE.findall(clean)
    if len(running_matches) != 1:
        raise ValueError(
            f"expected 1 'running N test(s)' line, found {len(running_matches)}"
        )
    running = int(running_matches[0])
    if running != expected_count:
        raise ValueError(f"expected running {expected_count} test(s), got {running}")

    result_matches = RESULT_RE.findall(clean)
    if len(result_matches) != 1:
        raise ValueError(
            f"expected 1 'test result:' line, found {len(result_matches)}"
        )
    status, passed_s, failed_s, ignored_s = result_matches[0]
    passed, failed, ignored = int(passed_s), int(failed_s), int(ignored_s)
    if status != "ok" or failed != 0:
        raise ValueError(f"test result reported status={status} failed={failed}")
    if passed + ignored != expected_count:
        raise ValueError(
            f"expected passed+ignored == {expected_count}, got {passed}+{ignored}"
        )
    return passed, ignored


def order_binaries(
    binaries: list[tuple[str, list[str]]], heavy_order: tuple[str, ...]
) -> list[tuple[str, list[str]]]:
    rank = {name: idx for idx, name in enumerate(heavy_order)}
    return sorted(
        binaries,
        key=lambda item: (0, rank[item[0]]) if item[0] in rank else (1, item[0]),
    )


def extract_binaries(
    meta: dict, package: str, lib_only: bool = False
) -> list[tuple[str, list[str]]]:
    """Extract testable lib/integration-test binaries matching Cargo `--lib --tests`."""
    pkgs = [p for p in meta["packages"] if p["name"] == package]
    if len(pkgs) != 1:
        raise RuntimeError(
            f"expected 1 package named '{package}', found {len(pkgs)}"
        )
    pkg = pkgs[0]
    binaries: list[tuple[str, list[str]]] = []
    for target in pkg["targets"]:
        if not target.get("test", True):
            continue
        kinds = set(target.get("kind", []))
        if "lib" in kinds:
            binaries.append(("lib", ["--lib"]))
        elif not lib_only and "test" in kinds:
            binaries.append((target["name"], ["--test", target["name"]]))
    if not binaries:
        raise RuntimeError(f"package '{package}' has no matching testable targets")
    return binaries


def discover_binaries(
    package: str, lib_only: bool = False
) -> list[tuple[str, list[str]]]:
    proc = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"cargo metadata failed:\n{proc.stdout}{proc.stderr}")
    return extract_binaries(json.loads(proc.stdout), package, lib_only=lib_only)


def chunk_remaining(name: str, tests: list[str], workers: int) -> list[list[str]]:
    """Split one binary's non-priority tests into balanced batches."""
    n = len(tests)
    if n == 0:
        return []
    if name in SINGLE_BINARIES:
        return [[t] for t in tests]
    if name == "lib":
        batches: list[list[str]] = []
        fast: list[str] = []
        for t in tests:
            if any(t.startswith(prefix) for prefix in SINGLE_LIB_PREFIXES):
                batches.append([t])
            else:
                fast.append(t)
        if fast:
            if len(fast) <= 4:
                size = 1
            else:
                size = max(2, min(6, math.ceil(len(fast) / (workers * 3))))
            for i in range(0, len(fast), size):
                batches.append(fast[i : i + size])
        return batches
    if n <= 4:
        size = 1
    else:
        size = max(2, min(4, math.ceil(n / (workers * 2))))
    return [tests[i : i + size] for i in range(0, n, size)]


def build_work_items(
    package: str,
    binaries: list[tuple[str, list[str]]],
    listed: dict[str, list[str]],
    workers: int,
) -> list[tuple[str, list[str], list[str]]]:
    """Schedule priority tests first globally across binaries, then LPT batches."""
    flags_by_name = dict(binaries)
    listed_sets = {name: set(listed[name]) for name, _ in binaries}
    scheduled: dict[str, set[str]] = {name: set() for name, _ in binaries}
    work_items: list[tuple[str, list[str], list[str]]] = []

    for prio_bin, prio_test in PRIORITY_TESTS_BY_PACKAGE.get(package, ()):
        if (
            prio_bin in flags_by_name
            and prio_test in listed_sets[prio_bin]
            and prio_test not in scheduled[prio_bin]
        ):
            scheduled[prio_bin].add(prio_test)
            work_items.append((prio_bin, flags_by_name[prio_bin], [prio_test]))

    for name, flags in binaries:
        remaining = [t for t in listed[name] if t not in scheduled[name]]
        for batch in chunk_remaining(name, remaining, workers):
            work_items.append((name, flags, batch))

    # Verify exact 1-to-1 coverage for every binary before launching Miri.
    assigned: dict[str, list[str]] = {name: [] for name, _ in binaries}
    for name, _, batch in work_items:
        assigned[name].extend(batch)
    for name, _ in binaries:
        expected = listed[name]
        actual = assigned[name]
        if len(actual) != len(expected) or set(actual) != set(expected):
            raise RuntimeError(f"internal scheduling mismatch for {name}")
    return work_items


def base_cmd(package: str, target: str | None, extra: list[str]) -> list[str]:
    cmd = ["cargo", "miri", "test", "-p", package]
    if target:
        cmd.extend(["--target", target])
    cmd.extend(extra)
    return cmd


def list_binary_tests(
    package: str,
    target: str | None,
    name: str,
    bin_flags: list[str],
    test_filter: str | None,
) -> tuple[str, list[str]]:
    list_args = ["--list", "--format", "terse"]
    if test_filter:
        list_args.append(test_filter)
    cmd = base_cmd(package, target, [*bin_flags, "--", *list_args])
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(
            f"listing tests for {name} failed (exit {proc.returncode}):\n"
            f"{proc.stdout}{proc.stderr}"
        )
    return name, parse_terse_list(proc.stdout)


def run_batch(
    package: str,
    target: str | None,
    name: str,
    bin_flags: list[str],
    batch: list[str],
) -> tuple[str, list[str], int, int, float, str | None]:
    t0 = time.monotonic()
    cmd = base_cmd(package, target, [*bin_flags, "--", "--exact", *batch])
    proc = subprocess.run(cmd, capture_output=True, text=True)
    elapsed = time.monotonic() - t0
    if proc.returncode != 0:
        return (
            name,
            batch,
            0,
            0,
            elapsed,
            f"exit {proc.returncode}\n{proc.stdout}{proc.stderr}",
        )
    try:
        passed, ignored = parse_batch_output(proc.stdout, len(batch))
    except ValueError as err:
        return (
            name,
            batch,
            0,
            0,
            elapsed,
            f"verification error: {err}\n{proc.stdout}{proc.stderr}",
        )
    return name, batch, passed, ignored, elapsed, None


def run_suite(args: argparse.Namespace) -> int:
    workers = args.workers if args.workers is not None else (os.cpu_count() or 1)
    workers = max(1, workers)

    binaries = order_binaries(
        discover_binaries(args.package, lib_only=args.lib_only),
        DEFAULT_HEAVY_ORDER,
    )

    pass_label = args.label or args.package
    target_desc = args.target or "host"
    t_start = time.monotonic()
    print(
        f"miri_run: [{pass_label}] package={args.package} target={target_desc} "
        f"binaries={len(binaries)} workers={workers}",
        flush=True,
    )

    # Pre-compile once before spawning parallel Miri workers.
    compile_targets = ["--lib"] if args.lib_only else ["--lib", "--tests"]
    compile_cmd = base_cmd(args.package, args.target, [*compile_targets, "--no-run"])
    proc = subprocess.run(compile_cmd)
    if proc.returncode != 0:
        print(
            f"::error::pre-compile failed (exit {proc.returncode}): {' '.join(compile_cmd)}",
            file=sys.stderr,
        )
        return 1

    # List tests in every binary in parallel.
    listed: dict[str, list[str]] = {}
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futs = [
            pool.submit(
                list_binary_tests,
                args.package,
                args.target,
                name,
                flags,
                args.filter,
            )
            for name, flags in binaries
        ]
        for fut in as_completed(futs):
            name, tests = fut.result()
            listed[name] = tests

    total_listed = sum(len(t) for t in listed.values())
    print(
        f"miri_run: [{pass_label}] discovered {total_listed} test(s) across "
        f"{len(binaries)} target(s)",
        flush=True,
    )
    if total_listed == 0:
        print(f"::error::miri_run [{pass_label}] discovered 0 tests", file=sys.stderr)
        return 1

    work_items = build_work_items(args.package, binaries, listed, workers)
    print(
        f"miri_run: [{pass_label}] scheduled {len(work_items)} batch(es) "
        f"across {workers} worker(s)",
        flush=True,
    )

    passed_by_bin: dict[str, int] = {name: 0 for name, _ in binaries}
    ignored_by_bin: dict[str, int] = {name: 0 for name, _ in binaries}
    failures: list[tuple[str, list[str], str]] = []

    with ThreadPoolExecutor(max_workers=workers) as pool:
        futs = [
            pool.submit(run_batch, args.package, args.target, name, flags, batch)
            for name, flags, batch in work_items
        ]
        for fut in as_completed(futs):
            name, batch, passed, ignored, elapsed, err = fut.result()
            if err is not None:
                failures.append((name, batch, err))
                print(
                    f"[FAIL] {name} ({len(batch)} test(s), {elapsed:.1f}s): {', '.join(batch)}",
                    flush=True,
                )
            else:
                passed_by_bin[name] += passed
                ignored_by_bin[name] += ignored
                if len(batch) == 1:
                    print(
                        f"[ok]   {name}::{batch[0]} ({passed} passed, {ignored} ignored, {elapsed:.1f}s)",
                        flush=True,
                    )
                elif elapsed >= 30.0:
                    print(
                        f"[ok]   {name} ({passed} passed, {ignored} ignored, {elapsed:.1f}s): {', '.join(batch)}",
                        flush=True,
                    )
                else:
                    print(
                        f"[ok]   {name} ({passed} passed, {ignored} ignored, {elapsed:.1f}s)",
                        flush=True,
                    )

    total_elapsed = time.monotonic() - t_start
    print(
        f"\n=== miri_run summary ({pass_label}, {target_desc}, {total_elapsed:.1f}s) ==="
    )
    verification_errors: list[str] = []
    total_passed = 0
    total_ignored = 0
    for name, _ in binaries:
        p = passed_by_bin[name]
        i = ignored_by_bin[name]
        exp = len(listed[name])
        total_passed += p
        total_ignored += i
        print(f"  {name}: {p} passed, {i} ignored (expected {exp})")
        if not failures and p + i != exp:
            verification_errors.append(f"{name}: ran {p + i} tests, expected {exp}")
        if args.require_each and not failures and p < 1:
            verification_errors.append(
                f"{name}: passed 0 tests (--require-each requires >= 1)"
            )

    if not failures and total_passed + total_ignored != total_listed:
        verification_errors.append(
            f"total ran {total_passed + total_ignored} tests, expected {total_listed}"
        )
    if not failures and total_passed < 1:
        verification_errors.append("total passed tests is 0")

    if failures:
        print(f"\n=== {len(failures)} failing batch(es) ===", file=sys.stderr)
        for name, batch, err in failures:
            print(f"\n--- FAIL {name}: {', '.join(batch)} ---\n{err}", file=sys.stderr)
        return 1

    if verification_errors:
        for msg in verification_errors:
            print(f"::error::miri_run verification failed: {msg}", file=sys.stderr)
        return 1

    print(
        f"miri_run: ok ({pass_label}: {total_passed} passed, {total_ignored} ignored, "
        f"expected {total_listed} in {total_elapsed:.1f}s)"
    )
    return 0


def selftest() -> int:
    # 1. Target extraction respects `test = false` (e.g. `forget`) and `--lib-only`.
    sample_meta = {
        "packages": [
            {
                "name": "memslab",
                "targets": [
                    {"name": "memslab", "kind": ["lib"], "test": True},
                    {"name": "slab_model", "kind": ["test"], "test": True},
                    {"name": "forget", "kind": ["test"], "test": False},
                    {"name": "canary", "kind": ["test"], "test": True},
                ],
            },
            {
                "name": "memslab-uring",
                "targets": [
                    {"name": "memslab-uring", "kind": ["lib"], "test": True},
                    {"name": "million", "kind": ["test"], "test": True},
                    {"name": "count", "kind": ["bench"], "test": False},
                ],
            },
        ]
    }
    extracted = extract_binaries(sample_meta, "memslab", lib_only=False)
    assert [name for name, _ in extracted] == ["lib", "slab_model", "canary"], extracted
    extracted_uring = extract_binaries(sample_meta, "memslab-uring", lib_only=True)
    assert extracted_uring == [("lib", ["--lib"])], extracted_uring

    # 2. Terse list parsing ignores benchmarks, sorts, and rejects duplicates.
    parsed = parse_terse_list("b::two: test\na::one: test\nc::bench: benchmark\n")
    assert parsed == ["a::one", "b::two"], parsed
    try:
        parse_terse_list("x: test\nx: test\n")
        raise AssertionError("expected ValueError on duplicate test name")
    except ValueError:
        pass

    # 3. Batch output verification catches status and count mismatches.
    assert parse_batch_output(
        "running 2 tests\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out;\n",
        2,
    ) == (2, 0)
    assert parse_batch_output(
        "running 1 test\ntest result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 5 filtered out;\n",
        1,
    ) == (0, 1)
    for bad in (
        "running 2 tests\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n",
        "running 2 tests\ntest result: FAILED. 1 passed; 1 failed; 0 ignored;\n",
        "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored;\n",
    ):
        try:
            parse_batch_output(bad, 2)
            raise AssertionError(f"expected ValueError for: {bad!r}")
        except ValueError:
            pass

    # 4. Global LPT scheduling for `memslab` launches top-4 slow model/oracle tests
    #    at t=0 on separate cores and preserves every test 1-to-1.
    memslab_bins = order_binaries(
        [
            ("lib", ["--lib"]),
            ("heap_model", ["--test", "heap_model"]),
            ("slab_model", ["--test", "slab_model"]),
            ("vec_cache_oracle", ["--test", "vec_cache_oracle"]),
            ("scratch_model", ["--test", "scratch_model"]),
            ("slab_oracle", ["--test", "slab_oracle"]),
        ],
        DEFAULT_HEAVY_ORDER,
    )
    memslab_listed = {
        "slab_model": sorted(
            [
                "slab_pool_matches_the_model",
                "slab_window_matches_the_window_model",
                "checkout_capacity_is_at_least_the_request",
            ]
        ),
        "vec_cache_oracle": sorted(
            ["recycle_gate_two_in_flight", *(f"vc_{i}" for i in range(10))]
        ),
        "heap_model": sorted(
            ["heap_lease_matches_the_model", "checkout_capacity_is_at_least_the_request"]
        ),
        "scratch_model": sorted(
            [
                "scratch_matches_model",
                "scratch_with_wipe_on_from_start_always_opens_on_zeros",
            ]
        ),
        "slab_oracle": [f"so_{i}" for i in range(17)],
        "lib": sorted(
            [
                "slab::arena::tests::trim_takes_whole_pages_of_free_slots_and_nothing_else",
                *(f"heap::tests::t_{i}" for i in range(25)),
            ]
        ),
    }
    memslab_work = build_work_items("memslab", memslab_bins, memslab_listed, workers=4)
    assert [(b, t) for b, _, t in memslab_work[:4]] == [
        ("slab_model", ["slab_pool_matches_the_model"]),
        ("vec_cache_oracle", ["recycle_gate_two_in_flight"]),
        ("slab_model", ["slab_window_matches_the_window_model"]),
        ("heap_model", ["heap_lease_matches_the_model"]),
    ]

    # 5. Global LPT scheduling for `memslab-uring` puts `conformance::ring_many`
    #    and `conformance::ring_send_long` first and keeps all `conformance::*` at size=1.
    uring_bins = [("lib", ["--lib"])]
    uring_listed = {
        "lib": sorted(
            [
                "conformance::ring_many",
                "conformance::ring_send_long",
                "conformance::ring_cancel",
                "driver::tests::more_cancels_than_slots_wait_for_the_next_turn",
                "list::tests::a_list_is_a_queue_that_members_can_leave",
                *(f"ops::tests::op_{i}" for i in range(20)),
            ]
        )
    }
    uring_work = build_work_items("memslab-uring", uring_bins, uring_listed, workers=4)
    assert [t for _, _, t in uring_work[:4]] == [
        ["conformance::ring_many"],
        ["conformance::ring_send_long"],
        ["driver::tests::more_cancels_than_slots_wait_for_the_next_turn"],
        ["list::tests::a_list_is_a_queue_that_members_can_leave"],
    ]
    assert ("lib", ["--lib"], ["conformance::ring_cancel"]) in uring_work

    # 6. Command building omits `--target` when not supplied.
    assert base_cmd("memslab", "s390x-unknown-linux-gnu", ["--lib"]) == [
        "cargo",
        "miri",
        "test",
        "-p",
        "memslab",
        "--target",
        "s390x-unknown-linux-gnu",
        "--lib",
    ]
    assert base_cmd("memslab-uring", None, ["--lib"]) == [
        "cargo",
        "miri",
        "test",
        "-p",
        "memslab-uring",
        "--lib",
    ]

    print("miri_run selftest: all checks passed")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--selftest", action="store_true")
    parser.add_argument("--package", default="memslab")
    parser.add_argument("--target")
    parser.add_argument("--lib-only", action="store_true")
    parser.add_argument("--filter")
    parser.add_argument("--label")
    parser.add_argument("--workers", type=int)
    parser.add_argument("--require-each", action="store_true")
    args = parser.parse_args()

    if args.selftest:
        return selftest()
    return run_suite(args)


if __name__ == "__main__":
    sys.exit(main())
