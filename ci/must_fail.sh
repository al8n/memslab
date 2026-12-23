#!/usr/bin/env bash
# Borrowed from al8n/memspan, `ci/must_fail.sh` at `e793502` (main; the file
# is byte-identical at `8e9275f`). memslab changed this header, and gave the
# command a time limit.
#
# Runs a command that must fail, and must fail with the given report text.
#
# Usage: ci/must_fail.sh <what> <signature>... -- <command...>
#
# A must-fail step proves that a gate can see a defect it was handed. If the
# command succeeds, the tool did not report the defect. If it fails and its
# output lacks any one signature, it failed for some other reason, a typo or a
# broken build, and proves nothing. Either way the step fails. Only the first
# `--` ends the signatures, so the command may carry one of its own.
#
# A defect can also make its program hang. That is no report either, so the step
# fails after five minutes, or after `MUST_FAIL_LIMIT` seconds.
set -uo pipefail

usage() {
  echo "usage: $0 <what> <signature>... -- <command...>" >&2
  exit 2
}

[ "$#" -ge 1 ] || usage
what="$1"
shift

signatures=()
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do
  signatures+=("$1")
  shift
done
[ "$#" -ge 2 ] && [ "${#signatures[@]}" -ge 1 ] || usage
shift

log="$(mktemp)"
limit="${MUST_FAIL_LIMIT:-300}"
timeout --kill-after=10 "$limit" "$@" >"$log" 2>&1
case $? in
  0)
    echo "::error::$what ran clean: the tool did not report the defect it exists to catch"
    cat "$log"
    exit 1
    ;;
  124 | 137)
    echo "::error::$what did not end within $limit seconds: the defect makes it hang, and nothing reports that"
    cat "$log"
    exit 1
    ;;
esac

for signature in "${signatures[@]}"; do
  if ! grep -qF -- "$signature" "$log"; then
    echo "::error::$what failed, but its output does not carry: $signature"
    cat "$log"
    exit 1
  fi
done

echo "$what failed, as it must, with:"
for signature in "${signatures[@]}"; do
  grep -F -m 1 -- "$signature" "$log"
done
