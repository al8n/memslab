//! The canary carriers: tests that pass in every build, and that reach the
//! defect a canary cfg plants in the heap capsule (`src/heap.rs`).
//!
//! - `full_window_checksum` folds every byte of a full window. Under
//!   `--cfg memslab_canary_overread`, `data()` also hands it the byte past
//!   the buffer.
//! - `committed_bytes_branch` branches on the fold of 8 committed bytes. Under
//!   `--cfg memslab_canary_uninit`, `commit` records a ninth that nothing
//!   wrote, and the branch depends on it.
//!
//! Each fold passes every byte through `black_box`, so each read is one byte
//! wide whatever the vectorizer does. CI runs each carrier under its cfg, and
//! `ci/must_fail.sh` requires the tool to fail with its own report.
#![cfg(any(feature = "std", feature = "alloc"))]

use std::hint::black_box;

use memslab::HeapBufPool;

#[test]
fn full_window_checksum() {
  let mut lease = HeapBufPool::new().checkout(256).unwrap();
  lease.extend_from_slice(&[0xA5; 256]).unwrap();
  // The window is full, which is where the over-read canary reads past it.
  assert_eq!(lease.spare_len(), 0);
  let checksum = lease
    .data()
    .iter()
    .fold(0_u8, |acc, &byte| acc ^ black_box(byte));
  // 256 copies of `0xA5` cancel out.
  assert_eq!(checksum, 0x00);
}

#[test]
fn committed_bytes_branch() {
  let mut lease = HeapBufPool::new().checkout(64).unwrap();
  lease.spare_mut()[..8].write_copy_of_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
  // SAFETY: the line above initialized the first 8 bytes of the spare.
  unsafe { lease.commit(8) }.unwrap();
  let checksum = lease
    .data()
    .iter()
    .fold(0_u8, |acc, &byte| acc ^ black_box(byte));
  // A conditional jump to a call: release code keeps it a branch, not a
  // `cmov`, so memcheck reports the jump.
  if checksum == 0x5A {
    mark();
  }
  assert_eq!(lease.data().len(), 8);
}

/// What the branch above calls. It is never inlined, so the branch stays a
/// jump around a call.
#[inline(never)]
fn mark() {
  black_box(1_u8);
}
