#!/usr/bin/env bash
# Borrowed from al8n/memspan, `ci/require_tests.sh` at `e793502` (main; the file
# is byte-identical at `8e9275f`). memslab changed nothing but this header.
#
# Fails a `cargo test` log in which some test binary ran no test.
#
# Usage: ci/require_tests.sh <log>
#
# Each test binary prints one `test result:` line. A binary that a filter or a
# cfg left with no test prints `ok. 0 passed` and exits 0, so a suite can pass
# over nothing. This rejects that line, and a log with no passing result line
# at all.
set -euo pipefail

if [ "$#" -ne 1 ]; then
  echo "usage: $0 <log>" >&2
  exit 2
fi

log="$1"

if grep -Eq '^test result: ok\. 0 passed' "$log"; then
  echo "::error::a test binary ran no test, which passes over nothing"
  grep -E '^test result:' "$log"
  exit 1
fi

if ! grep -Eq '^test result: ok\. [1-9][0-9]* passed' "$log"; then
  echo "::error::the log holds no passing test result"
  exit 1
fi

echo "$(grep -Ec '^test result: ok\. [1-9][0-9]* passed' "$log") test binaries ran and passed"
