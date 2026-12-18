#!/bin/bash
# Adapted from al8n/memspan, `ci/sanitizer.sh` at `e793502` (main; the file is
# byte-identical at `8e9275f`). memslab changed:
#
# - The ThreadSanitizer run is gone: memslab v1 has no threads.
# - Every run tees its log to `ci/require_tests.sh`, which fails a test binary
#   that ran no test.
# - The AddressSanitizer run keeps leak detection on, and sets only
#   `detect_odr_violation=0`. The separate LeakSanitizer run stays.
# - The AddressSanitizer run sets `--cfg memslab_asan_poison`, so free slab
#   slots are poisoned, and an access to one is reported (design §4, U12).
#   LeakSanitizer cannot take the cfg: it lacks the ASan runtime.
# - The MemorySanitizer run tracks origins.
# - Every `RUSTFLAGS` starts with `-Dwarnings`.
# - `set -euo pipefail` replaces `set -ex`, so a run that fails inside its
#   pipe into `tee` fails the script.
#
# `--target` keeps RUSTFLAGS off build scripts and proc macros, which must not
# be built with a sanitizer. MSan needs `-Zbuild-std`, and so the `rust-src`
# component: rustc refuses to link an MSan crate to an uninstrumented std.
set -euo pipefail

TARGET="x86_64-unknown-linux-gnu"

echo "::group::AddressSanitizer, with leak detection"
log="$(mktemp)"
ASAN_OPTIONS="detect_odr_violation=0" \
  RUSTFLAGS="-Dwarnings -Zsanitizer=address --cfg memslab_asan_poison" \
  cargo test --tests --target "$TARGET" --all-features 2>&1 | tee "$log"
bash ci/require_tests.sh "$log"
echo "::endgroup::"

echo "::group::LeakSanitizer"
log="$(mktemp)"
RUSTFLAGS="-Dwarnings -Zsanitizer=leak" \
  cargo test --tests --target "$TARGET" --all-features 2>&1 | tee "$log"
bash ci/require_tests.sh "$log"
echo "::endgroup::"

echo "::group::MemorySanitizer, with origins"
log="$(mktemp)"
RUSTFLAGS="-Dwarnings -Zsanitizer=memory -Zsanitizer-memory-track-origins" \
  cargo -Zbuild-std test --tests --target "$TARGET" --all-features 2>&1 | tee "$log"
bash ci/require_tests.sh "$log"
echo "::endgroup::"
