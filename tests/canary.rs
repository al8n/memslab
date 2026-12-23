//! The canary carriers: tests that pass in every build, and that reach the
//! defect a canary cfg plants in a capsule: the heap's (`src/heap.rs`), or the
//! slab's (`src/slab/lease.rs`, `src/slab/arena.rs`).
//!
//! - `full_window_checksum` folds every byte of a full window. Under
//!   `--cfg memslab_canary_overread`, `data()` also hands it the byte past
//!   the buffer.
//! - `committed_bytes_branch` branches on the fold of 8 committed bytes. Under
//!   `--cfg memslab_canary_uninit`, `commit` records a ninth that nothing
//!   wrote, and the branch depends on it.
//! - `slab_full_window_checksum` and `slab_committed_bytes_branch` are the same
//!   two over a slab lease, of a pool of one 4096-byte slot, so the byte past
//!   the window is past its arena: past a block of the allocator, or, where the
//!   pool maps its arenas, in the guard page.
//! - `slab_neighbour_checksum` folds a full slab lease whose neighbour slot is
//!   live. Under `--cfg memslab_canary_cross_slot`, the extra byte is the
//!   neighbour's first.
//! - `slab_double_lease_writes` writes through two leases of one class. Under
//!   `--cfg memslab_canary_alias`, both lease the same slot.
//! - `slab_read_after_return` returns a slot and checks it out again. Under
//!   `--cfg memslab_canary_reuse`, the return reads the slot after its push.
//! - `slab_shared_read` reads through one of two shares after the other is gone.
//!   Under `--cfg memslab_canary_share`, that one has given the slot back.
//!
//! Each fold passes every byte through `black_box`, so each read is one byte
//! wide whatever the vectorizer does. CI runs each carrier under its cfg, and
//! `ci/must_fail.sh` requires the tool to fail with its own report.
#![cfg(any(feature = "std", feature = "alloc"))]

use std::hint::black_box;

use memslab::{ClassSpec, HeapBufPool, LocalSlabPool, PoolConfig};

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

/// A slab pool of `classes`.
fn slab(classes: &[ClassSpec]) -> LocalSlabPool {
  LocalSlabPool::new(PoolConfig::new().with_classes(classes)).unwrap()
}

#[test]
fn slab_full_window_checksum() {
  // One slot: slot 0 is its arena's last, so on a page of 4 KiB the byte past
  // the full window is past the arena.
  let pool = slab(&[ClassSpec::new(4096, 1)]);
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(&[0xA5; 4096]).unwrap();
  assert_eq!(lease.spare_len(), 0);
  let checksum = lease
    .data()
    .iter()
    .fold(0_u8, |acc, &byte| acc ^ black_box(byte));
  // 4096 copies of `0xA5` cancel out.
  assert_eq!(checksum, 0x00);
}

#[test]
fn slab_neighbour_checksum() {
  let pool = slab(&[ClassSpec::new(4096, 2)]);
  let mut a = pool.checkout(0).unwrap();
  let mut b = pool.checkout(0).unwrap();
  // `b` is slot 1, the slot right after `a`'s, live and written.
  b.extend_from_slice(&[0x11; 16]).unwrap();
  a.extend_from_slice(&[0xA5; 4096]).unwrap();
  let checksum = a
    .data()
    .iter()
    .fold(0_u8, |acc, &byte| acc ^ black_box(byte));
  assert_eq!(checksum, 0x00);
  assert_eq!(b.data(), &[0x11; 16]);
}

#[test]
fn slab_committed_bytes_branch() {
  let pool = slab(&[ClassSpec::new(4096, 1)]);
  let mut lease = pool.checkout(0).unwrap();
  lease.spare_mut()[..8].write_copy_of_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
  // SAFETY: the line above initialized the first 8 bytes of the spare.
  unsafe { lease.commit(8) }.unwrap();
  let checksum = lease
    .data()
    .iter()
    .fold(0_u8, |acc, &byte| acc ^ black_box(byte));
  if checksum == 0x5A {
    mark();
  }
  assert_eq!(lease.data().len(), 8);
}

#[test]
fn slab_double_lease_writes() {
  let pool = slab(&[ClassSpec::new(4096, 2)]);
  let class = pool.class_for(0).unwrap();
  let mut a = pool.checkout_class(class).unwrap();
  let mut b = pool.checkout_class(class).unwrap();
  a.extend_from_slice(&[1; 8]).unwrap();
  b.extend_from_slice(&[2; 8]).unwrap();
  a.extend_from_slice(&[3; 8]).unwrap();
  assert_ne!(a.slot(), b.slot(), "two leases of one slot");
}

#[test]
fn slab_read_after_return() {
  let pool = slab(&[ClassSpec::new(4096, 1)]);
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"x").unwrap();
  drop(lease);
  let again = pool.checkout(0).unwrap();
  assert_eq!(again.slot().map(|(_, id)| id.get()), Some(0));
}

#[test]
fn slab_shared_read() {
  let pool = slab(&[ClassSpec::new(4096, 1)]);
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(&[7; 8]).unwrap();
  let first = lease.into_shared().unwrap();
  let last = first.clone();
  drop(first);
  let checksum = last
    .data()
    .iter()
    .fold(0_u8, |acc, &byte| acc.wrapping_add(black_box(byte)));
  assert_eq!(checksum, 56);
  // The slot is out, so this one is of the heap.
  let mut next = pool.checkout(0).unwrap();
  next.extend_from_slice(&[9; 8]).unwrap();
  assert_eq!(last.data(), [7; 8]);
}

/// What the branch above calls. It is never inlined, so the branch stays a
/// jump around a call.
#[inline(never)]
fn mark() {
  black_box(1_u8);
}
