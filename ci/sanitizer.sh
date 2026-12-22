#!/bin/bash
# Adapted from al8n/memspan, `ci/sanitizer.sh` at `e793502` (main; the file is
# byte-identical at `8e9275f`). memslab changed:
#
# - The ThreadSanitizer run is gone: memslab v1 has no threads.
# - Every run tees its log to `ci/require_tests.sh`, which fails a test binary
#   that ran no test.
# - The AddressSanitizer run keeps leak detection on, and sets only
#   `detect_odr_violation=0`. The separate LeakSanitizer run stays.
# - The AddressSanitizer runs set `--cfg memslab_asan_poison`, so free slab
#   slots are poisoned, and an access to one is reported (design §4, U12), and
#   so is the guard page behind a mapped arena. LeakSanitizer cannot take the
#   cfg: it lacks the ASan runtime.
# - AddressSanitizer runs twice: over mapped arenas, which the pool has on
#   Linux, and over heap arenas, which it has everywhere else.
# - LeakSanitizer runs over heap arenas. It knows only what `malloc` gave out,
#   so it would not see a mapped arena that stayed behind.
# - The MemorySanitizer run tracks origins, and sets `--cfg memslab_msan`, so
#   that a new mapped arena is uninitialized memory to it (U19).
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

echo "::group::AddressSanitizer, with leak detection, over heap arenas"
log="$(mktemp)"
ASAN_OPTIONS="detect_odr_violation=0" \
  RUSTFLAGS="-Dwarnings -Zsanitizer=address --cfg memslab_asan_poison --cfg memslab_heap_arenas" \
  cargo test --tests --target "$TARGET" --all-features 2>&1 | tee "$log"
bash ci/require_tests.sh "$log"
echo "::endgroup::"

echo "::group::LeakSanitizer, over heap arenas"
log="$(mktemp)"
RUSTFLAGS="-Dwarnings -Zsanitizer=leak --cfg memslab_heap_arenas" \
  cargo test --tests --target "$TARGET" --all-features 2>&1 | tee "$log"
bash ci/require_tests.sh "$log"
echo "::endgroup::"

echo "::group::MemorySanitizer, with origins"
log="$(mktemp)"
RUSTFLAGS="-Dwarnings -Zsanitizer=memory -Zsanitizer-memory-track-origins --cfg memslab_msan" \
  cargo -Zbuild-std test --tests --target "$TARGET" --all-features 2>&1 | tee "$log"
bash ci/require_tests.sh "$log"
echo "::endgroup::"
